//! Running VMs: each one is a `guestwright run --vm <folder>` child process.
//!
//! The manager owns the child's stdin/stdout (the guest's serial console)
//! and stderr (the VMM's log). Closing the manager stops its VMs; detached
//! VMs with a control socket come later.

use std::io::{BufRead, BufReader, Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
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

pub struct VmProcess {
    child: Child,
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
    std::fs::OpenOptions::new().create(true).append(true).open(path).ok()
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
        console: Arc<Mutex<vt100::Parser>>,
        log: Arc<Mutex<Vec<String>>>,
        on_output: impl Fn() + Send + Sync + Clone + 'static,
    ) -> std::io::Result<Self> {
        let (shm, sock) = runtime_paths(id);
        let log_file = open_log_file(&vm_dir.join(LOG_FILE));
        let mut p = Self::spawn_logged(
            Command::new(binary)
                .arg("run")
                .arg("--vm")
                .arg(vm_dir)
                .env("GUESTWRIGHT_DISPLAY", &shm)
                .env("GUESTWRIGHT_CONTROL", &sock),
            console,
            log,
            log_file,
            on_output,
        )?;
        p.runtime_files = vec![shm, sock];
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
            child,
            log,
            started: Instant::now(),
            state: RunState::Running,
            cpu_sample: None,
            cpu_percent: 0.0,
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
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
            // SAFETY: plain kill(2) on our own child's pid.
            unsafe {
                libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
            }
            self.state = RunState::ShuttingDown { since: Instant::now() };
        }
    }

    /// Pull the plug.
    pub fn turn_off(&mut self) {
        push_log(&self.log, "turned off".into());
        self.state = RunState::TurningOff;
        let _ = self.child.kill();
    }

    /// Has it exited? Reaps the child if so.
    pub fn poll_exit(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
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
        // Never leave an orphaned VM behind.
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        for f in &self.runtime_files {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// Where a VM's shared display file and control socket live while it runs.
pub fn runtime_paths(id: &str) -> (PathBuf, PathBuf) {
    let dir = gw_core::display::runtime_dir();
    (dir.join(format!("guestwright-{id}.fb")), dir.join(format!("guestwright-{id}.sock")))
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
}
