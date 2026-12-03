//! Running VMs: each one is a `guestwright run --vm <folder>` process.
//!
//! VMs with a screen run detached: in a session of their own, their console
//! and log going to files, so they carry on when the Manager closes (and
//! the background service can start them at login). Whoever wants to see
//! them attaches, finding them by their PID file. Serial-only VMs are still
//! the Manager's children, with their console on a pipe.

use std::io::{BufRead, BufReader, Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const CONSOLE_ROWS: u16 = 30;
pub const CONSOLE_COLS: u16 = 110;
const SCROLLBACK: usize = 5000;
const LOG_LINES: usize = 2000;
/// Exit status the CLI uses for "the guest rebooted".
pub const EXIT_GUEST_RESET: i32 = 3;

#[derive(Debug, Clone, PartialEq)]
pub enum RunState {
    Running,
    ShuttingDown { since: Instant },
    /// The user pulled the plug; exiting is expected.
    TurningOff,
}

enum Proc {
    /// Ours, on pipes; it dies with us.
    Child(Child),
    /// Detached: runs on without us. `child` if we started it (to reap it).
    Detached { pid: u32, child: Option<Child>, stop: Arc<AtomicBool> },
}

pub struct VmProcess {
    proc: Proc,
    runtime_files: Vec<PathBuf>,
    stdin: Option<ChildStdin>,
    pub log: Arc<Mutex<Vec<String>>>,
    pub started: Instant,
    pub state: RunState,
    cpu_sample: Option<(Instant, u64)>,
    pub cpu_percent: f32,
}

/// Where the `guestwright` CLI lives: `$GUESTWRIGHT_VMM` if set (for
/// development), next to this binary if it's executable, the installed copy
/// in ~/.local/bin, else whatever is on PATH.
pub fn vmm_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("GUESTWRIGHT_VMM") {
        return PathBuf::from(p);
    }
    let mut candidates = vec![];
    if let Some(dir) = std::env::current_exe().ok().and_then(|me| me.parent().map(|d| d.to_path_buf())) {
        candidates.push(dir.join("guestwright"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".local/bin/guestwright"));
    }
    candidates.into_iter().find(|p| is_executable(p)).unwrap_or_else(|| PathBuf::from("guestwright"))
}

pub fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

pub fn new_console() -> vt100::Parser {
    vt100::Parser::new(
        NonZeroU16::new(CONSOLE_ROWS).unwrap(),
        NonZeroU16::new(CONSOLE_COLS).unwrap(),
        SCROLLBACK,
    )
}

/// Each VM's log is also kept in its folder, so it can be shared.
pub const LOG_FILE: &str = "vm.log";

/// Open the VM's log file for appending, starting afresh past 5 MB (the
/// previous one is kept as vm.log.1).
fn open_log_file(path: &Path) -> Option<std::fs::File> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > 5 << 20) {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path).ok()
}

fn push_log(log: &Mutex<Vec<String>>, line: String) {
    let mut l = log.lock().unwrap();
    l.push(line);
    let excess = l.len().saturating_sub(LOG_LINES);
    l.drain(..excess);
}

impl VmProcess {
    /// Start a VM. `on_output` is called from reader threads whenever there
    /// is something new to show (used to wake the UI).
    pub fn spawn(
        binary: &Path,
        vm_dir: &Path,
        id: &str,
        screen: Option<(u32, u32)>,
        console: Arc<Mutex<vt100::Parser>>,
        log: Arc<Mutex<Vec<String>>>,
        on_output: impl Fn() + Send + Sync + Clone + 'static,
    ) -> std::io::Result<Self> {
        let (shm, sock) = runtime_paths(id);
        let log_file = open_log_file(&vm_dir.join(LOG_FILE));
        let mut cmd = Command::new(binary);
        cmd.arg("run").arg("--vm").arg(vm_dir).env("GUESTWRIGHT_DISPLAY", &shm).env("GUESTWRIGHT_CONTROL", &sock);
        // The guest boots at the size of the screen we're on.
        if let Some((w, h)) = screen {
            cmd.env("GUESTWRIGHT_SCREEN", format!("{w}x{h}"));
        }
        let mut p = Self::spawn_logged(
            &mut cmd,
            console,
            log,
            log_file,
            on_output,
        )?;
        p.runtime_files = vec![shm.with_extension("shm"), shm, sock];
        Ok(p)
    }

    #[cfg(test)]
    pub fn spawn_command(
        cmd: &mut Command,
        console: Arc<Mutex<vt100::Parser>>,
        log: Arc<Mutex<Vec<String>>>,
        on_output: impl Fn() + Send + Sync + Clone + 'static,
    ) -> std::io::Result<Self> {
        Self::spawn_logged(cmd, console, log, None, on_output)
    }

    /// As `spawn_command`, also appending the log to `log_file`.
    fn spawn_logged(
        cmd: &mut Command,
        console: Arc<Mutex<vt100::Parser>>,
        log: Arc<Mutex<Vec<String>>>,
        mut log_file: Option<std::fs::File>,
        on_output: impl Fn() + Send + Sync + Clone + 'static,
    ) -> std::io::Result<Self> {
        let mut child = cmd
            .env("RUST_LOG", std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let started = format!("started (pid {})", child.id());
        if let Some(f) = log_file.as_mut() {
            let _ = writeln!(f, "---- {started} ----");
        }
        push_log(&log, started);

        let mut stdout = child.stdout.take().expect("piped");
        let con = console.clone();
        let wake = on_output.clone();
        std::thread::Builder::new().name("vm-console".into()).spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 {
                    break;
                }
                con.lock().unwrap().process(&buf[..n]);
                wake();
            }
        })?;

        let stderr = child.stderr.take().expect("piped");
        let lg = log.clone();
        std::thread::Builder::new().name("vm-log".into()).spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let line = line.trim_matches(['\r', '\n']).to_string();
                if !line.is_empty() {
                    if let Some(f) = log_file.as_mut() {
                        let _ = writeln!(f, "{line}");
                    }
                    push_log(&lg, line);
                    on_output();
                }
            }
        })?;

        Ok(Self {
            stdin: child.stdin.take(),
            runtime_files: vec![],
            proc: Proc::Child(child),
            log,
            started: Instant::now(),
            state: RunState::Running,
            cpu_sample: None,
            cpu_percent: 0.0,
        })
    }

    pub fn pid(&self) -> u32 {
        match &self.proc {
            Proc::Child(c) => c.id(),
            Proc::Detached { pid, .. } => *pid,
        }
    }

    /// Runs on when we close.
    pub fn detached(&self) -> bool {
        matches!(self.proc, Proc::Detached { .. })
    }

    /// Start a VM detached (see the module notes), with its log and
    /// console followed into `log` and `console`.
    pub fn spawn_detached(
        binary: &Path,
        vm_dir: &Path,
        id: &str,
        screen: Option<(u32, u32)>,
        console: Arc<Mutex<vt100::Parser>>,
        log: Arc<Mutex<Vec<String>>>,
        on_output: impl Fn() + Send + Sync + Clone + 'static,
    ) -> std::io::Result<Self> {
        let log_path = vm_dir.join(LOG_FILE);
        let from = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        let child = start_detached(binary, vm_dir, id, screen)?;
        // The log may have been rotated as it started.
        let from = if std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0) < from { 0 } else { from };
        let pid = child.id();
        push_log(&log, format!("started (pid {pid})"));
        Ok(Self::follow(pid, Some(child), vm_dir, id, from, 0, Instant::now(), console, log, on_output))
    }

    /// A detached VM that's already running (started by the background
    /// service, or an earlier Manager), if it is.
    pub fn attach(
        vm_dir: &Path,
        id: &str,
        console: Arc<Mutex<vt100::Parser>>,
        log: Arc<Mutex<Vec<String>>>,
        on_output: impl Fn() + Send + Sync + Clone + 'static,
    ) -> Option<Self> {
        let pid = running_pid(id)?;
        let log_len = std::fs::metadata(vm_dir.join(LOG_FILE)).map(|m| m.len()).unwrap_or(0);
        let con_len = std::fs::metadata(console_path(id)).map(|m| m.len()).unwrap_or(0);
        // When it started: when its PID file was written.
        let age = std::fs::metadata(pid_path(id))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .unwrap_or_default();
        let started = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
        push_log(&log, format!("---- attached to the running VM (pid {pid}) ----"));
        Some(Self::follow(pid, None, vm_dir, id, log_len.saturating_sub(64 << 10), con_len.saturating_sub(256 << 10), started, console, log, on_output))
    }

    #[allow(clippy::too_many_arguments)]
    fn follow(
        pid: u32,
        child: Option<Child>,
        vm_dir: &Path,
        id: &str,
        log_from: u64,
        console_from: u64,
        started: Instant,
        console: Arc<Mutex<vt100::Parser>>,
        log: Arc<Mutex<Vec<String>>>,
        on_output: impl Fn() + Send + Sync + Clone + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let lg = log.clone();
        let wake = on_output.clone();
        // Starting part-way into the log: skip to a whole line.
        let mut partial = log_from > 0;
        tail(vm_dir.join(LOG_FILE), log_from, stop.clone(), move |bytes: &[u8], line_buf: &mut Vec<u8>| {
            line_buf.extend_from_slice(bytes);
            while let Some(n) = line_buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = line_buf.drain(..=n).collect();
                if std::mem::take(&mut partial) {
                    continue;
                }
                let line = String::from_utf8_lossy(&line).trim_matches(['\r', '\n']).to_string();
                if !line.is_empty() {
                    push_log(&lg, line);
                }
            }
            wake();
        });
        tail(console_path(id), console_from, stop.clone(), move |bytes: &[u8], _: &mut Vec<u8>| {
            console.lock().unwrap().process(bytes);
            on_output();
        });
        let (shm, sock) = runtime_paths(id);
        Self {
            proc: Proc::Detached { pid, child, stop },
            runtime_files: vec![shm.with_extension("shm"), shm, sock, pid_path(id), console_path(id)],
            stdin: None,
            log,
            started,
            state: RunState::Running,
            cpu_sample: None,
            cpu_percent: 0.0,
        }
    }

    /// Type into the guest's serial console.
    pub fn send(&mut self, bytes: &[u8]) {
        if let Some(stdin) = &mut self.stdin {
            if stdin.write_all(bytes).and_then(|_| stdin.flush()).is_err() {
                self.stdin = None;
            }
        }
    }

    /// Ask the guest to shut down cleanly: the VMM presses the virtual ACPI
    /// power button when it gets SIGTERM.
    pub fn shut_down(&mut self) {
        if matches!(self.state, RunState::Running) {
            push_log(&self.log, "shut down requested (ACPI power button)".into());
            // SAFETY: plain kill(2) on the VM's pid.
            unsafe {
                libc::kill(self.pid() as libc::pid_t, libc::SIGTERM);
            }
            self.state = RunState::ShuttingDown { since: Instant::now() };
        }
    }

    /// Pull the plug.
    pub fn turn_off(&mut self) {
        push_log(&self.log, "turned off".into());
        self.state = RunState::TurningOff;
        match &mut self.proc {
            Proc::Child(c) => {
                let _ = c.kill();
            }
            // SAFETY: plain kill(2) on the VM's pid.
            Proc::Detached { pid, .. } => unsafe {
                libc::kill(*pid as libc::pid_t, libc::SIGKILL);
            },
        }
    }

    /// Has it exited? Reaps the child if so. (For a VM we only attached to,
    /// how it ended isn't known: it reads as a clean exit.)
    pub fn poll_exit(&mut self) -> Option<ExitStatus> {
        use std::os::unix::process::ExitStatusExt;
        let status = match &mut self.proc {
            Proc::Child(c) => c.try_wait().ok().flatten(),
            Proc::Detached { child: Some(c), .. } => c.try_wait().ok().flatten(),
            Proc::Detached { pid, child: None, .. } => (!pid_alive(*pid)).then(|| ExitStatus::from_raw(0)),
        };
        if status.is_some() {
            if let Proc::Detached { stop, .. } = &self.proc {
                stop.store(true, Ordering::Relaxed);
            }
            for f in &self.runtime_files {
                let _ = std::fs::remove_file(f);
            }
        }
        status
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// Refresh CPU usage from /proc, as a percentage of the whole host.
    pub fn sample_cpu(&mut self) {
        let Some(ticks) = proc_cpu_ticks(self.pid()) else { return };
        let now = Instant::now();
        if let Some((t0, ticks0)) = self.cpu_sample {
            let dt = now.duration_since(t0).as_secs_f32();
            if dt < 0.5 {
                return;
            }
            self.cpu_percent = cpu_percent(ticks.saturating_sub(ticks0), dt, clock_ticks(), host_cpus());
        }
        self.cpu_sample = Some((now, ticks));
    }
}

impl Drop for VmProcess {
    fn drop(&mut self) {
        match &mut self.proc {
            // Never leave an orphaned VM behind.
            Proc::Child(c) => {
                if c.try_wait().ok().flatten().is_none() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                for f in &self.runtime_files {
                    let _ = std::fs::remove_file(f);
                }
            }
            // Detached ones run on; we just stop following them.
            Proc::Detached { stop, .. } => stop.store(true, Ordering::Relaxed),
        }
    }
}

/// Where a VM's shared display file and control socket live while it runs.
pub fn runtime_paths(id: &str) -> (PathBuf, PathBuf) {
    let dir = gw_core::display::runtime_dir();
    (dir.join(format!("guestwright-{id}.fb")), dir.join(format!("guestwright-{id}.sock")))
}

pub fn pid_path(id: &str) -> PathBuf {
    gw_core::display::runtime_dir().join(format!("guestwright-{id}.pid"))
}

fn console_path(id: &str) -> PathBuf {
    gw_core::display::runtime_dir().join(format!("guestwright-{id}.console"))
}

/// Remove what a VM leaves in the runtime folder, once it's gone.
pub fn cleanup_runtime(id: &str) {
    let (shm, sock) = runtime_paths(id);
    for f in [shm.with_extension("shm"), shm, sock, pid_path(id), console_path(id)] {
        let _ = std::fs::remove_file(f);
    }
}

fn desktop_marker(id: &str) -> PathBuf {
    gw_core::display::runtime_dir().join(format!("guestwright-{id}.desktop-open"))
}

/// Say whether this process shows VM `id`'s own screen (its Windows
/// desktop), so the background service keeps its apps out of the way.
pub fn set_desktop_open(id: &str, open: bool) {
    if open {
        let _ = std::fs::write(desktop_marker(id), format!("{}\n", std::process::id()));
    } else {
        let _ = std::fs::remove_file(desktop_marker(id));
    }
}

/// Is someone showing VM `id`'s own screen?
pub fn desktop_open(id: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(desktop_marker(id)) else { return false };
    match text.trim().parse::<u32>() {
        Ok(pid) if pid_alive(pid) => true,
        _ => {
            let _ = std::fs::remove_file(desktop_marker(id));
            false
        }
    }
}

/// Alive, and not a zombie.
pub fn pid_alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat.rfind(')').and_then(|i| stat[i + 1..].split_whitespace().next()).is_some_and(|st| st != "Z" && st != "X"),
        Err(_) => false,
    }
}

/// The pid of VM `id`'s detached VMM, if it's running.
pub fn running_pid(id: &str) -> Option<u32> {
    let path = pid_path(id);
    let pid: u32 = std::fs::read_to_string(&path).ok()?.trim().parse().ok()?;
    // Still ours: alive, and a guestwright process (pids get reused).
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let ours = String::from_utf8_lossy(&cmdline).contains("guestwright");
    if pid_alive(pid) && ours {
        Some(pid)
    } else {
        let _ = std::fs::remove_file(path);
        None
    }
}

/// Start VM `id` detached: its own session, no terminal, console to a
/// file, log appended to vm.log, restarting itself when the guest reboots.
/// The caller should reap the child (try_wait) while it lives.
pub fn start_detached(binary: &Path, vm_dir: &Path, id: &str, screen: Option<(u32, u32)>) -> std::io::Result<Child> {
    use std::os::unix::process::CommandExt;
    if running_pid(id).is_some() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "the VM is already running"));
    }
    let (shm, sock) = runtime_paths(id);
    let mut log_file = open_log_file(&vm_dir.join(LOG_FILE)).ok_or_else(|| std::io::Error::other("can't open the VM's log"))?;
    let _ = writeln!(log_file, "---- starting ----");
    let console = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(console_path(id))?
    };
    let mut cmd = Command::new(binary);
    cmd.arg("run")
        .arg("--vm")
        .arg(vm_dir)
        .env("GUESTWRIGHT_DISPLAY", &shm)
        .env("GUESTWRIGHT_CONTROL", &sock)
        .env("GUESTWRIGHT_RESTART_ON_RESET", "1")
        .env("RUST_LOG", std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .stdin(Stdio::null())
        .stdout(console)
        .stderr(log_file);
    if let Some((w, h)) = screen {
        cmd.env("GUESTWRIGHT_SCREEN", format!("{w}x{h}"));
    }
    // SAFETY: setsid is async-signal-safe; nothing else runs in pre_exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    std::fs::write(pid_path(id), format!("{}\n", child.id()))?;
    Ok(child)
}

/// Follow a file as it grows (from `from`), handing new bytes to `feed`
/// until `stop` is set. Starts again from the top if it's truncated or
/// replaced (log rotation).
fn tail(
    path: PathBuf,
    from: u64,
    stop: Arc<AtomicBool>,
    mut feed: impl FnMut(&[u8], &mut Vec<u8>) + Send + 'static,
) {
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let _ = std::thread::Builder::new().name("vm-tail".into()).spawn(move || {
        let mut pos = from;
        let mut file: Option<(std::fs::File, u64)> = None;
        let mut carry = vec![];
        let mut buf = vec![0u8; 64 << 10];
        while !stop.load(Ordering::Relaxed) {
            let meta = std::fs::metadata(&path).ok();
            if let (Some((_, ino)), Some(m)) = (&file, &meta) {
                if *ino != m.ino() || m.len() < pos {
                    file = None;
                    pos = 0;
                }
            }
            if file.is_none() {
                file = std::fs::File::open(&path).ok().and_then(|f| {
                    let ino = f.metadata().ok()?.ino();
                    Some((f, ino))
                });
            }
            let mut got = false;
            if let Some((f, _)) = &mut file {
                if f.seek(SeekFrom::Start(pos)).is_ok() {
                    while let Ok(n) = f.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        pos += n as u64;
                        got = true;
                        feed(&buf[..n], &mut carry);
                    }
                }
            }
            if !got {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    });
}

pub fn proc_cpu_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_ticks(&stat)
}

/// utime + stime from /proc/<pid>/stat. The command name can contain
/// spaces and parentheses, so parse from the last ')'.
pub fn parse_stat_ticks(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // After ')': state is field 3, so utime (14) and stime (15) are at 11 and 12.
    Some(f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?)
}

pub fn cpu_percent(ticks: u64, secs: f32, ticks_per_sec: u64, cpus: usize) -> f32 {
    if secs <= 0.0 || ticks_per_sec == 0 || cpus == 0 {
        return 0.0;
    }
    (ticks as f32 / ticks_per_sec as f32 / secs / cpus as f32 * 100.0).clamp(0.0, 100.0)
}

fn clock_ticks() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let t = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if t > 0 { t as u64 } else { 100 }
}

fn host_cpus() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

pub fn format_uptime(d: Duration) -> String {
    let s = d.as_secs();
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h >= 24 {
        format!("{}.{:02}:{:02}:{:02}", h / 24, h % 24, m, s)
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_parsing_survives_odd_names() {
        let stat = "1234 (guest (wright) x) S 1 1234 1234 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 3 0";
        assert_eq!(parse_stat_ticks(stat), Some(300));
        assert_eq!(parse_stat_ticks("garbage"), None);
    }

    #[test]
    fn cpu_maths() {
        // 200 ticks in 1 s at 100 Hz on 4 CPUs = 2 CPUs busy = 50 %.
        assert_eq!(cpu_percent(200, 1.0, 100, 4), 50.0);
        assert_eq!(cpu_percent(0, 0.0, 100, 4), 0.0);
        assert_eq!(cpu_percent(10_000, 1.0, 100, 1), 100.0);
    }

    #[test]
    fn executable_check() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("guestwright");
        std::fs::write(&f, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable(&f));
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable(&f));
        assert!(!is_executable(d.path()));
    }

    #[test]
    fn uptime_format() {
        assert_eq!(format_uptime(Duration::from_secs(3725)), "01:02:05");
        assert_eq!(format_uptime(Duration::from_secs(90061)), "1.01:01:01");
    }

    #[test]
    fn console_and_log_capture_with_a_stand_in_process() {
        // `sh` plays the VMM: echoes to stdout (console) and stderr (log),
        // then waits for input and echoes it back.
        let console = Arc::new(Mutex::new(new_console()));
        let log = Arc::new(Mutex::new(vec![]));
        let mut p = VmProcess::spawn_command(
            Command::new("sh").arg("-c").arg("printf 'Booting\\r\\n'; echo vmm-log >&2; read x; printf \"got:$x\"; exit 3"),
            console.clone(),
            log.clone(),
            || {},
        )
        .unwrap();
        p.send(b"hello\n");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(s) = p.poll_exit() {
                break s;
            }
            assert!(Instant::now() < deadline, "child did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(EXIT_GUEST_RESET));
        std::thread::sleep(Duration::from_millis(100));
        let text = console.lock().unwrap().screen().contents();
        assert!(text.contains("Booting"), "{text}");
        assert!(text.contains("got:hello"), "{text}");
        assert!(log.lock().unwrap().iter().any(|l| l == "vmm-log"));
    }

    #[test]
    fn shut_down_sends_sigterm() {
        let log = Arc::new(Mutex::new(vec![]));
        let mut p = VmProcess::spawn_command(
            Command::new("sh").arg("-c").arg("trap 'echo got-term >&2; exit 0' TERM; while :; do sleep 0.05; done"),
            Arc::new(Mutex::new(new_console())),
            log.clone(),
            || {},
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        p.shut_down();
        assert!(matches!(p.state, RunState::ShuttingDown { .. }));
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(s) = p.poll_exit() {
                break s;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success());
        std::thread::sleep(Duration::from_millis(100));
        assert!(log.lock().unwrap().iter().any(|l| l == "got-term"));
    }

    #[test]
    fn turn_off_kills() {
        let mut p = VmProcess::spawn_command(
            Command::new("sleep").arg("30"),
            Arc::new(Mutex::new(new_console())),
            Arc::new(Mutex::new(vec![])),
            || {},
        )
        .unwrap();
        assert!(p.poll_exit().is_none());
        p.turn_off();
        std::thread::sleep(Duration::from_millis(200));
        assert!(p.poll_exit().is_some());
    }

    #[test]
    fn detached_vms_run_on_and_can_be_found_again() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        // A stand-in VMM: says something on its console and in its log,
        // then waits to be stopped.
        let vmm = d.path().join("guestwright");
        std::fs::write(&vmm, "#!/bin/sh\nprintf 'Booting\\r\\n'\necho \"vmm says $GUESTWRIGHT_RESTART_ON_RESET\" >&2\nwhile :; do sleep 0.1; done\n").unwrap();
        std::fs::set_permissions(&vmm, std::fs::Permissions::from_mode(0o755)).unwrap();
        let id = format!("test-{}", std::process::id());
        let (console, log) = (Arc::new(Mutex::new(new_console())), Arc::new(Mutex::new(vec![])));
        let p = VmProcess::spawn_detached(&vmm, d.path(), &id, None, console.clone(), log.clone(), || {}).unwrap();
        assert!(p.detached());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !log.lock().unwrap().iter().any(|l| l == "vmm says 1") || !console.lock().unwrap().screen().contents().contains("Booting") {
            assert!(Instant::now() < deadline, "not followed: {:?}", log.lock().unwrap());
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(running_pid(&id), Some(p.pid()));
        assert!(matches!(start_detached(&vmm, d.path(), &id, None), Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists));

        // Someone else finds it.
        let log2 = Arc::new(Mutex::new(vec![]));
        let mut q = VmProcess::attach(d.path(), &id, Arc::new(Mutex::new(new_console())), log2.clone(), || {}).unwrap();
        assert_eq!(q.pid(), p.pid());
        assert!(q.poll_exit().is_none());

        // Letting go of it leaves it running…
        let pid = p.pid();
        let mut child_handle = p;
        assert!(child_handle.poll_exit().is_none());
        // …and turning it off ends it for everyone.
        child_handle.turn_off();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child_handle.poll_exit().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid_alive(pid));
        assert!(q.poll_exit().is_some());
        assert_eq!(running_pid(&id), None);
        assert!(!pid_path(&id).exists());
    }
}