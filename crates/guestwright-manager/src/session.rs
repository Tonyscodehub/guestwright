//! The background service: `guestwright-manager --session`, started when
//! you log in (and by a launcher if it isn't running).
//!
//! It has no window of its own, just a tray icon. It starts the VMs set to
//! start at login, carries out launches from the app menu (starting the VM
//! if need be), keeps each Windows VM in seamless mode and gives every app
//! window a host window of its own (a `--window` process each, so there's
//! never a VM or Manager window in sight), and keeps launchers in step with
//! each VM's apps. The Manager is only opened when you ask for it, or when
//! Windows needs you to sign in.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

use gw_core::library::{Entry, Library};
use gw_core::vmdef::Boot;
use gw_seamless::protocol::{GuestWindow, Message, WindowKind, WindowState};

use crate::apps::{self, Request};
use crate::display::DisplayView;
use crate::process;
use crate::seamless::VmSeamless;

/// What the tray (or a socket) asks for.
enum Cmd {
    Req(Request),
    Start(String),
    ShutDown(String),
    TurnOff(String),
    ToggleAutostart(String),
    OpenManager,
}

/// A running VM we look after.
struct Vm {
    /// If we started it: to reap it when it exits.
    child: Option<Child>,
    pid: u32,
    /// For Windows VMs: the control connection (agent events, launches).
    disp: Option<DisplayView>,
    seamless: VmSeamless,
    /// Host window processes, by guest window: (process, started, restarts).
    windows: HashMap<u64, (Child, Instant, u32)>,
    /// We asked the Manager to show the screen for signing in.
    asked_sign_in: bool,
    /// The control connection we're following.
    connection: u64,
    /// The VM's folder (for notes in its vm.log).
    dir: PathBuf,
    /// "Starting…" on screen while a launched app waits for Windows.
    waiting: Option<Waiting>,
    /// Since when the Guest Tools have been there (on this connection).
    agent_up_at: Option<Instant>,
    /// When we asked it to shut down (to say if it doesn't).
    shutting_down: Option<Instant>,
}

/// A notification saying an app is waiting for its VM.
struct Waiting {
    note: Note,
    /// The app (the latest asked for).
    app: String,
    /// What it says now.
    stage: WaitStage,
    /// When the Guest Tools came up (it goes once the app's window shows,
    /// or soon after).
    ready_at: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq)]
enum WaitStage {
    Starting,
    Restarting,
    SignIn,
}

/// One VM as the tray shows it.
#[derive(Clone, PartialEq)]
struct TrayVm {
    id: String,
    name: String,
    running: bool,
    windows: bool,
    autostart: bool,
    /// Running, but nobody's signed in to Windows.
    needs_sign_in: bool,
}

struct Tray {
    vms: Vec<TrayVm>,
    tx: Sender<Cmd>,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "guestwright".into()
    }

    fn title(&self) -> String {
        "Guestwright".into()
    }

    fn icon_name(&self) -> String {
        "guestwright".into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let running = self.vms.iter().filter(|v| v.running).count();
        ksni::ToolTip {
            title: "Guestwright".into(),
            description: match running {
                0 => "No VMs running".into(),
                1 => "1 VM running".into(),
                n => format!("{n} VMs running"),
            },
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.send(Cmd::OpenManager);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};
        let mut items: Vec<ksni::MenuItem<Self>> = vec![StandardItem {
            label: "Open Guestwright Manager".into(),
            icon_name: "guestwright".into(),
            activate: Box::new(|t: &mut Self| {
                let _ = t.tx.send(Cmd::OpenManager);
            }),
            ..Default::default()
        }
        .into()];
        if !self.vms.is_empty() {
            items.push(ksni::MenuItem::Separator);
        }
        for v in &self.vms {
            let mut sub: Vec<ksni::MenuItem<Self>> = vec![];
            let id = v.id.clone();
            if v.running {
                if v.windows {
                    let id2 = id.clone();
                    sub.push(
                        StandardItem {
                            label: if v.needs_sign_in { "Sign in to Windows…".into() } else { "Show Windows desktop".into() },
                            activate: Box::new(move |t: &mut Self| {
                                let _ = t.tx.send(Cmd::Req(Request::Connect(id2.clone())));
                            }),
                            ..Default::default()
                        }
                        .into(),
                    );
                }
                let id2 = id.clone();
                sub.push(
                    StandardItem {
                        label: "Shut down".into(),
                        activate: Box::new(move |t: &mut Self| {
                            let _ = t.tx.send(Cmd::ShutDown(id2.clone()));
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
                let id2 = id.clone();
                sub.push(
                    StandardItem {
                        label: "Turn off (pull the plug)".into(),
                        activate: Box::new(move |t: &mut Self| {
                            let _ = t.tx.send(Cmd::TurnOff(id2.clone()));
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            } else {
                let id2 = id.clone();
                sub.push(
                    StandardItem {
                        label: "Start".into(),
                        activate: Box::new(move |t: &mut Self| {
                            let _ = t.tx.send(Cmd::Start(id2.clone()));
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            }
            sub.push(ksni::MenuItem::Separator);
            let id2 = id.clone();
            sub.push(
                CheckmarkItem {
                    label: "Start when I log in".into(),
                    checked: v.autostart,
                    activate: Box::new(move |t: &mut Self| {
                        let _ = t.tx.send(Cmd::ToggleAutostart(id2.clone()));
                    }),
                    ..Default::default()
                }
                .into(),
            );
            let state = match (v.running, v.needs_sign_in) {
                (true, true) => " – waiting for sign-in",
                (true, false) => " – running",
                _ => "",
            };
            items.push(SubMenu { label: format!("{}{state}", v.name), submenu: sub, ..Default::default() }.into());
        }
        items.push(ksni::MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Quit Guestwright".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|t: &mut Self| {
                    let _ = t.tx.send(Cmd::Req(Request::Quit));
                }),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

struct Session {
    lib: Library,
    vms: Vec<Entry>,
    listed: Option<Instant>,
    running: HashMap<String, Vm>,
    /// Launches waiting for their VM's control socket: (VM, app id, files, asked).
    pending: Vec<(String, String, Vec<String>, Instant)>,
    tray: Option<ksni::blocking::Handle<Tray>>,
    tray_state: Vec<TrayVm>,
    /// Each VM's app list as last seen (modified time), for launchers.
    apps_seen: HashMap<String, Option<SystemTime>>,
    host_ok: bool,
}

static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// A line in the service's log (its stderr, which goes to session.log).
macro_rules! slog {
    ($($t:tt)*) => {{
        let t = START.get_or_init(Instant::now).elapsed().as_secs_f32();
        eprintln!("[{t:9.1}] {}", format!($($t)*));
    }};
}

/// A line in the service's log and in VM `dir`'s own vm.log.
macro_rules! vlog {
    ($dir:expr, $($t:tt)*) => {{
        let line = format!($($t)*);
        slog!("{line}");
        note($dir, &line);
    }};
}

/// Add a line to a VM's vm.log, beside the VMM's own.
fn note(dir: &std::path::Path, line: &str) {
    use std::io::Write;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(dir.join("vm.log")) {
        let _ = writeln!(f, "[session {}] {line}", utc(now));
    }
}

/// "2026-12-02T08:21:11Z", as the VMM writes its times.
fn utc(secs: u64) -> String {
    let (days, rem) = (secs / 86400, secs % 86400);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

/// Where the service (and its windows) log: session.log in the VM library,
/// beside the VMs' folders.
pub fn log_path(root: &std::path::Path) -> PathBuf {
    root.join("session.log")
}

/// Send our stderr (and so our children's) to the log file, unless it's a
/// terminal (run by hand).
fn log_to_file(root: &std::path::Path) {
    use std::io::IsTerminal;
    use std::os::fd::AsRawFd;
    if std::io::stderr().is_terminal() {
        return;
    }
    let path = log_path(root);
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 2 << 20) {
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
    }
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        // SAFETY: dup2 onto stderr; `f` stays open until then.
        unsafe {
            libc::dup2(f.as_raw_fd(), 2);
        }
    }
}

/// Run the background service until asked to quit. Exit code.
pub fn main(root: PathBuf) -> i32 {
    log_to_file(&root);
    START.get_or_init(Instant::now);
    let now = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    eprintln!("---- {} Guestwright {} background service (pid {}) ----", utc(now), env!("CARGO_PKG_VERSION"), std::process::id());
    let lib = match Library::open(&root) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("guestwright-manager: can't open VM library {}: {e}", root.display());
            return 1;
        }
    };
    let (tx, rx) = mpsc::channel::<Cmd>();
    let sock_tx = tx.clone();
    if !apps::serve(apps::session_socket(), move |r| {
        let _ = sock_tx.send(Cmd::Req(r));
    }) {
        // Already running.
        return 0;
    }
    let host = gw_core::hostcheck::run();
    let host_ok = gw_core::hostcheck::can_run_vms(&host) || std::env::var_os("GUESTWRIGHT_ASSUME_KVM").is_some();
    let mut s = Session {
        lib,
        vms: vec![],
        listed: None,
        running: HashMap::new(),
        pending: vec![],
        tray: None,
        tray_state: vec![],
        apps_seen: HashMap::new(),
        host_ok,
    };
    s.relist();
    s.find_running();
    // Launchers written by older versions pick up any changes.
    apps::refresh_launchers(&s.vms);
    s.autostart();
    s.tray = {
        use ksni::blocking::TrayMethods;
        match (Tray { vms: vec![], tx: tx.clone() }).spawn() {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("guestwright-manager: no tray icon ({e}); carrying on without one");
                None
            }
        }
    };
    s.run(rx);
    0
}

impl Session {
    fn run(&mut self, rx: Receiver<Cmd>) {
        loop {
            let busy = self.running.values().any(|v| !v.windows.is_empty()) || !self.pending.is_empty();
            match rx.recv_timeout(Duration::from_millis(if busy { 100 } else { 250 })) {
                Ok(cmd) => {
                    if !self.handle(cmd) {
                        self.quit();
                        return;
                    }
                    // Take everything that's waiting before looking around.
                    while let Ok(cmd) = rx.try_recv() {
                        if !self.handle(cmd) {
                            self.quit();
                            return;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick();
        }
    }

    /// False: quit.
    fn handle(&mut self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::Req(Request::Quit) => {
                slog!("asked to quit");
                return false;
            }
            Cmd::Req(Request::Launch(r)) => self.launch(r),
            Cmd::Req(Request::Connect(id)) => open_manager(Some(("connect", &id))),
            Cmd::Req(Request::SignIn(id)) => open_manager(Some(("signin", &id))),
            Cmd::Req(Request::Show) | Cmd::OpenManager => open_manager(None),
            Cmd::Req(Request::Refresh) => {
                self.listed = None;
                self.relist();
                self.find_running();
            }
            Cmd::Start(id) => {
                slog!("tray: start {id}");
                self.start(&id);
            }
            Cmd::ShutDown(id) => {
                let name = self.entry(&id).map(|e| e.def.name.clone()).unwrap_or_else(|| id.clone());
                match self.running.get_mut(&id) {
                    Some(v) => {
                        vlog!(&v.dir.clone(), "tray: shut down {id} (pid {}): pressing its power button", v.pid);
                        // SAFETY: plain kill(2): the VMM presses the ACPI power button.
                        let r = unsafe { libc::kill(v.pid as libc::pid_t, libc::SIGTERM) };
                        if r != 0 {
                            slog!("tray: couldn't signal pid {}: {}", v.pid, std::io::Error::last_os_error());
                        }
                        v.shutting_down = Some(Instant::now());
                        notify(&format!("Shutting down {name}…"), "Windows is closing its apps and shutting down.");
                    }
                    None => slog!("tray: shut down {id}, but it isn't running"),
                }
            }
            Cmd::TurnOff(id) => {
                if let Some(v) = self.running.get(&id) {
                    vlog!(&v.dir.clone(), "tray: turn off {id} (pid {})", v.pid);
                    // SAFETY: plain kill(2): SIGINT stops the VM outright.
                    unsafe {
                        libc::kill(v.pid as libc::pid_t, libc::SIGINT);
                    }
                }
            }
            Cmd::ToggleAutostart(id) => {
                if let Some(e) = self.vms.iter_mut().find(|e| e.def.id == id) {
                    if let Ok(mut def) = gw_core::vmdef::VmDef::load(&e.dir) {
                        def.start_with_desktop = !def.start_with_desktop;
                        if def.save(&e.dir).is_ok() {
                            e.def = def;
                        }
                    }
                }
            }
        }
        true
    }

    fn entry(&self, id: &str) -> Option<&Entry> {
        self.vms.iter().find(|e| e.def.id == id)
    }

    fn relist(&mut self) {
        if self.listed.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
            return;
        }
        self.listed = Some(Instant::now());
        self.vms = self.lib.list().0;
    }

    /// Follow VMs that are running without us (the Manager started them).
    fn find_running(&mut self) {
        for e in &self.vms {
            if self.running.contains_key(&e.def.id) {
                continue;
            }
            if let Some(pid) = process::running_pid(&e.def.id) {
                slog!("found {} running (pid {pid})", e.def.id);
                self.running.insert(e.def.id.clone(), Vm::new(None, pid, e));
            }
        }
    }

    fn autostart(&mut self) {
        let ids: Vec<String> = self.vms.iter().filter(|e| e.def.start_with_desktop).map(|e| e.def.id.clone()).collect();
        for id in ids {
            if !self.running.contains_key(&id) {
                self.start(&id);
            }
        }
    }

    fn start(&mut self, id: &str) {
        if self.running.contains_key(id) {
            return;
        }
        let Some(e) = self.entry(id).cloned() else { return };
        if !self.host_ok {
            notify(&format!("{} can't start", e.def.name), "This computer can't run VMs yet – open Guestwright Manager ▸ Help ▸ Host Compatibility.");
            return;
        }
        if let Some(why) = e.def.start_blocker() {
            notify(&format!("{} can't start", e.def.name), &why);
            return;
        }
        // The guest's screen: the size of the user's (as a window last saw it).
        let screen = host_screen();
        match process::start_detached(&process::vmm_binary(), &e.dir, id, screen) {
            Ok(child) => {
                let pid = child.id();
                vlog!(&e.dir, "started {id} (pid {pid}, screen {screen:?})");
                self.running.insert(id.to_string(), Vm::new(Some(child), pid, &e));
                let _ = apps::send_to(&apps::manager_socket(), "refresh\n");
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => self.find_running(),
            Err(err) => {
                slog!("couldn't start {id}: {err}");
                notify(&format!("Couldn't start {}", e.def.name), &err.to_string());
            }
        }
    }

    /// A launcher asked for an app: start its VM if need be, and pass it on.
    fn launch(&mut self, r: apps::LaunchRequest) {
        slog!("launch: VM {} app {} ({} file(s))", r.vm, r.app_key, r.files.len());
        self.listed = None;
        self.relist();
        let Some(e) = self.entry(&r.vm).cloned() else {
            notify("Guestwright", "A launcher asked for a VM that no longer exists.");
            return;
        };
        let found = if r.app_key == apps::OPEN_KEY {
            // "Open in Windows": whatever Windows uses for the file type.
            Some(gw_core::apps::GuestApp { id: String::new(), name: "Windows".into(), icon: None })
        } else {
            gw_core::apps::load_reported(&e.dir).into_iter().find(|a| gw_core::apps::app_key(&a.id) == r.app_key)
        };
        let Some(app) = found else {
            vlog!(&e.dir, "launch: {} has no app with key {}", r.vm, r.app_key);
            notify(&e.def.name, "That app isn't in the VM any more.");
            return;
        };
        // Files go over as their paths on the shared drive.
        let share = gw_core::fileshare::load();
        let mut files = vec![];
        let mut unreachable = vec![];
        for f in &r.files {
            match share.as_ref().and_then(|s| gw_core::fileshare::to_guest_path(f, s)) {
                Some(g) => files.push(g),
                None => unreachable.push(f.file_name().unwrap_or_default().to_string_lossy().into_owned()),
            }
        }
        if !unreachable.is_empty() {
            let why = match &share {
                None => "Windows can't see your Linux files until you turn on File ▸ Share Files with VMs in Guestwright Manager.".to_string(),
                Some(s) if s.files_share.is_none() => format!(
                    "Windows can only see files in {} so far. In Guestwright Manager, File ▸ Share Files with VMs ▸ Share Other Drives Too fixes that.",
                    s.home.display()
                ),
                Some(_) => "Windows can't reach that file.".to_string(),
            };
            notify(&format!("Couldn't open {} in {}", unreachable.join(", "), app.name), &why);
            if files.is_empty() && !r.files.is_empty() {
                return;
            }
        }
        vlog!(&e.dir, "launch: {} ({}) asked for", app.name, app.id);
        let cold = !self.running.contains_key(&r.vm);
        if cold {
            self.start(&r.vm);
        }
        let Some(v) = self.running.get_mut(&r.vm) else {
            slog!("launch: {} isn't running, so the launch is dropped", r.vm);
            return;
        };
        if !v.seamless.agent_up {
            // Say so: it can be a minute or two.
            let vm_name = e.def.name.clone();
            match &mut v.waiting {
                Some(w) => {
                    w.app = app.name.clone();
                    let stage = w.stage;
                    w.note.show(&wait_summary(stage, &vm_name), &wait_body(stage, &w.app));
                }
                None => {
                    let mut note = Note::default();
                    note.show(&wait_summary(WaitStage::Starting, &vm_name), &wait_body(WaitStage::Starting, &app.name));
                    v.waiting = Some(Waiting { note, app: app.name.clone(), stage: WaitStage::Starting, ready_at: None });
                }
            }
            // Waiting for Windows: if nobody signs in, show the screen so
            // they can.
            v.seamless.wanted = true;
            // Booting from cold takes a while: only ask after a minute and
            // a half (25 seconds if it was already running).
            v.seamless.since = if cold || v.seamless.since.elapsed() < Duration::from_secs(60) {
                Instant::now() + Duration::from_secs(65)
            } else {
                Instant::now()
            };
        }
        if v.disp.is_none() {
            // Not a Windows VM: open its window, where the app will appear.
            open_manager(Some(("connect", &r.vm)));
        }
        self.pending.push((r.vm, app.id, files, Instant::now()));
    }

    fn tick(&mut self) {
        self.relist();
        if self.listed.is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
            self.find_running();
            self.sync_launchers();
            self.restart_if_replaced();
        }

        // VMs that have stopped.
        let gone: Vec<String> = self
            .running
            .iter_mut()
            .filter_map(|(id, v)| {
                let exited = match &mut v.child {
                    Some(c) => c.try_wait().ok().flatten().is_some(),
                    None => !process::pid_alive(v.pid),
                };
                exited.then(|| id.clone())
            })
            .collect();
        for id in gone {
            if let Some(mut v) = self.running.remove(&id) {
                vlog!(&v.dir, "{id} has stopped");
                v.close_windows();
                if let Some(mut w) = v.waiting.take() {
                    w.note.close();
                }
            }
            process::cleanup_runtime(&id);
            let _ = apps::send_to(&apps::manager_socket(), "refresh\n");
        }

        // Launches, once the VM's control socket answers (the VMM holds
        // them until the Guest Tools are there).
        let running = &mut self.running;
        self.pending.retain(|(vm, app, files, since)| {
            if since.elapsed() > Duration::from_secs(600) {
                slog!("launch: gave up on {app} in {vm} (Windows wasn't ready after 10 minutes)");
                return false;
            }
            let Some(v) = running.get_mut(vm) else { return since.elapsed() < Duration::from_secs(5) };
            // Windows VMs: only once the Guest Tools have been there a few
            // seconds (sign-in settling), so a boot that restarts can't
            // lose it in the VM's queue.
            if v.disp.is_some() && !v.agent_up_at.is_some_and(|t| t.elapsed() > Duration::from_secs(3)) {
                return true;
            }
            let msg = gw_core::display::control::launch_app(app, files);
            let sent = match &mut v.disp {
                Some(d) => d.try_send(&msg),
                None => {
                    let mut d = DisplayView::new(process::runtime_paths(vm).0, process::runtime_paths(vm).1);
                    d.try_send(&msg)
                }
            };
            if sent {
                vlog!(&v.dir, "launch: handed {app} to {vm}'s Guest Tools");
            }
            !sent
        });

        // Seamless.
        let names: HashMap<String, String> = self.vms.iter().map(|e| (e.def.id.clone(), e.def.name.clone())).collect();
        for (id, v) in self.running.iter_mut() {
            v.tick(id, names.get(id).map(String::as_str).unwrap_or(id));
        }

        self.update_tray();
    }

    /// Rewrite a VM's launchers when the Guest Tools report a new app list.
    fn sync_launchers(&mut self) {
        for e in &self.vms {
            let path = e.dir.join("apps").join("apps.toml");
            let now = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            let before = self.apps_seen.insert(e.def.id.clone(), now);
            if before.is_some_and(|b| b != now) {
                let published = !gw_core::apps::load_published(&e.dir).is_empty();
                if published || !gw_core::filetypes::load(&e.dir).is_empty() {
                    let _ = apps::sync_launchers(&e.dir, &e.def.id, &e.def.name);
                }
            }
        }
    }

    fn update_tray(&mut self) {
        let state: Vec<TrayVm> = self
            .vms
            .iter()
            .map(|e| {
                let v = self.running.get(&e.def.id);
                TrayVm {
                    id: e.def.id.clone(),
                    name: e.def.name.clone(),
                    running: v.is_some(),
                    windows: v.is_some_and(|v| v.disp.is_some()),
                    autostart: e.def.start_with_desktop,
                    needs_sign_in: v.is_some_and(|v| {
                        v.disp.is_some() && !v.seamless.agent_up && v.seamless.since.elapsed() > Duration::from_secs(60)
                    }),
                }
            })
            .collect();
        if state != self.tray_state {
            self.tray_state = state.clone();
            if let Some(t) = &self.tray {
                t.update(|t| t.vms = state);
            }
        }
    }

    /// A new version was installed over us: hand over to it.
    fn restart_if_replaced(&mut self) {
        let Ok(exe) = std::fs::read_link("/proc/self/exe") else { return };
        let exe = exe.to_string_lossy().into_owned();
        let Some(path) = exe.strip_suffix(" (deleted)") else { return };
        if !std::path::Path::new(path).exists() {
            return;
        }
        slog!("a new version was installed: restarting");
        // Its windows come back from the new one (the VMs carry on).
        for v in self.running.values_mut() {
            v.close_windows();
        }
        let _ = std::fs::remove_file(apps::session_socket());
        use std::os::unix::process::CommandExt;
        let err = Command::new(path).args(std::env::args_os().skip(1)).exec();
        slog!("couldn't restart: {err}");
    }

    fn quit(&mut self) {
        // The Manager goes too (the VMs carry on).
        let _ = apps::send_to(&apps::manager_socket(), "quit\n");
        for v in self.running.values_mut() {
            v.close_windows();
            if let Some(mut w) = v.waiting.take() {
                w.note.close();
            }
            if let Some(d) = &mut v.disp {
                d.send_agent(&Message::SeamlessMode(false));
            }
        }
        let _ = std::fs::remove_file(apps::session_socket());
    }
}

impl Vm {
    fn new(child: Option<Child>, pid: u32, e: &Entry) -> Self {
        let windows_vm = e.def.guest_os.is_windows() && matches!(e.def.boot, Boot::Uefi { .. }) && seamless_enabled();
        let disp = windows_vm.then(|| {
            let (shm, sock) = process::runtime_paths(&e.def.id);
            let mut d = DisplayView::new(shm, sock);
            // Events only: pictures go to each window's own process.
            d.watch_only(0);
            d
        });
        let apps = gw_core::apps::load_reported(&e.dir)
            .iter()
            .map(|a| (a.id.clone(), apps::launcher_name(&e.def.id, a)))
            .collect();
        let mut seamless = VmSeamless::new(apps);
        // Nobody's asked for an app yet: no need to show the screen for
        // signing in.
        seamless.wanted = false;
        Self {
            child,
            pid,
            disp,
            seamless,
            windows: HashMap::new(),
            asked_sign_in: false,
            connection: 0,
            dir: e.dir.clone(),
            waiting: None,
            agent_up_at: None,
            shutting_down: None,
        }
    }

    fn tick(&mut self, id: &str, name: &str) {
        let dir = self.dir.clone();
        let dir = dir.as_path();
        if self.shutting_down.is_some_and(|t| t.elapsed() > Duration::from_secs(120)) {
            self.shutting_down = None;
            vlog!(dir, "{id}: still running two minutes after the power button");
            notify(
                &format!("{name} hasn't shut down"),
                "Windows may be installing updates, or waiting on an app with unsaved work. Show its desktop from the tray to see, or Turn off to force it.",
            );
        }
        let Some(d) = &mut self.disp else { return };
        if !d.ensure_connected() {
            return;
        }
        if d.connection() != self.connection {
            // A new connection: the VM (re)started. Start afresh.
            vlog!(dir, "{id}: connected to the VM");
            self.connection = d.connection();
            let apps = std::mem::take(&mut self.seamless.apps);
            let wanted = self.seamless.wanted;
            self.seamless = VmSeamless::new(apps);
            self.seamless.wanted = wanted;
            // It's booting (again): give Windows a minute and a half before
            // asking anyone to sign in.
            self.seamless.since = Instant::now() + Duration::from_secs(65);
            self.asked_sign_in = false;
            self.agent_up_at = None;
            self.close_windows();
            if let Some(w) = &mut self.waiting {
                if self.connection > 1 {
                    w.stage = WaitStage::Restarting;
                    w.note.show(&wait_summary(w.stage, name), &wait_body(w.stage, &w.app));
                }
            }
        }
        let Some(d) = &mut self.disp else { return };
        let s = &mut self.seamless;
        let was_up = s.agent_up;
        s.apply(d.take_agent_events());
        if s.agent_up != was_up {
            vlog!(dir, "{id}: Guest Tools {}", if s.agent_up { "connected" } else { "gone (signed out?)" });
        }
        self.agent_up_at = if s.agent_up { Some(self.agent_up_at.unwrap_or_else(Instant::now)) } else { None };
        let desktop = process::desktop_open(id);
        let want = !desktop;
        if s.agent_up && s.sent_mode != Some(want) && d.send_agent(&Message::SeamlessMode(want)) {
            vlog!(dir, "{id}: seamless mode {}{}", if want { "on" } else { "off" }, if desktop { " (its desktop is open)" } else { "" });
            s.sent_mode = Some(want);
        }
        if s.agent_up {
            self.asked_sign_in = false;
            s.wanted = false;
        } else if s.wanted && !desktop && !self.asked_sign_in && s.needs_sign_in() {
            // A launch is waiting on Windows, and nobody's signed in.
            self.asked_sign_in = true;
            vlog!(dir, "{id}: an app is waiting but the Guest Tools haven't started: opening the screen to sign in");
            open_manager(Some(("signin", id)));
            if let Some(w) = &mut self.waiting {
                w.stage = WaitStage::SignIn;
                w.note.show(&wait_summary(w.stage, name), &wait_body(w.stage, &w.app));
            }
        }
        // The app's here (a window opened), or Windows has been ready a
        // while: the notification has done its job.
        if let Some(w) = &mut self.waiting {
            if s.agent_up {
                let since = *w.ready_at.get_or_insert_with(Instant::now);
                if !self.windows.is_empty() || desktop || since.elapsed() > Duration::from_secs(20) {
                    w.note.close();
                    self.waiting = None;
                }
            }
        }

        // Host windows: one process per app window, while seamless is on.
        if s.sent_mode != Some(true) || desktop || !s.agent_up {
            self.close_windows();
            return;
        }
        let wanted: Vec<GuestWindow> = s
            .windows
            .iter()
            .filter(|w| matches!(w.kind, WindowKind::Normal | WindowKind::Dialog))
            .filter(|w| {
                // Minimised ones keep a window they have, but don't get one.
                self.windows.contains_key(&w.id)
                    || (w.state != WindowState::Minimised && w.client.width >= 40 && w.client.height >= 20)
            })
            .cloned()
            .collect();
        // Reap the ones that have finished.
        let mut restarts: HashMap<u64, u32> = HashMap::new();
        self.windows.retain(|wid, (c, started, n)| match c.try_wait() {
            Ok(None) => true,
            r => {
                vlog!(dir, "{id}: window {wid:x} closed after {:.1}s ({:?})", started.elapsed().as_secs_f32(), r.ok().flatten());
                // If its window's still there, it crashed: try again, but
                // only a few times.
                restarts.insert(*wid, *n + 1);
                false
            }
        });
        let live: std::collections::HashSet<u64> = s.windows.iter().map(|w| w.id).collect();
        for g in &wanted {
            if self.windows.contains_key(&g.id) {
                continue;
            }
            let n = match restarts.get(&g.id) {
                Some(n) if *n > 3 => continue,
                Some(n) => *n,
                None => 0,
            };
            vlog!(
                dir,
                "{id}: opening window {:x} '{}' {}x{} ({:?}, app id {})",
                g.id,
                s.title_for(g),
                g.client.width,
                g.client.height,
                g.kind,
                s.host_app_id(id, g)
            );
            if let Some(c) = spawn_window(id, g, &s.title_for(g), &s.host_app_id(id, g)) {
                self.windows.insert(g.id, (c, Instant::now(), n));
            }
        }
        // Windows the guest no longer has close themselves; make sure.
        for (wid, (c, started, _)) in self.windows.iter_mut() {
            if !live.contains(wid) && started.elapsed() > Duration::from_secs(5) {
                let _ = c.kill();
            }
        }
    }

    fn close_windows(&mut self) {
        for (_, (mut c, _, _)) in self.windows.drain() {
            // SAFETY: plain kill(2) on our own child.
            unsafe {
                libc::kill(c.id() as libc::pid_t, libc::SIGTERM);
            }
            let _ = c.try_wait();
            std::thread::spawn(move || {
                let _ = c.wait();
            });
        }
    }
}

/// A host window for guest window `g`: its own process.
fn spawn_window(vm: &str, g: &GuestWindow, title: &str, app_id: &str) -> Option<Child> {
    let me = std::env::current_exe().ok()?;
    Command::new(me)
        .arg("--window")
        .arg(vm)
        .arg(format!("{:x}", g.id))
        .arg("--title")
        .arg(title)
        .arg("--app-id")
        .arg(app_id)
        .arg("--size")
        .arg(format!("{}x{}", g.client.width, g.client.height))
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| eprintln!("guestwright-manager: can't open a window: {e}"))
        .ok()
}

/// Bring up the Manager (starting it if need be), optionally asking it to
/// open a VM's screen: `("connect", id)` or `("signin", id)`.
fn open_manager(what: Option<(&str, &str)>) {
    let line = match what {
        Some((verb, id)) => format!("{verb} {id}\n"),
        None => "show\n".to_string(),
    };
    if apps::send_to(&apps::manager_socket(), &line) {
        return;
    }
    let Ok(me) = std::env::current_exe() else { return };
    let mut cmd = Command::new(me);
    match what {
        Some(("signin", id)) => {
            cmd.arg("--sign-in").arg(id);
        }
        Some((_, id)) => {
            cmd.arg("--connect").arg(id);
        }
        None => {}
    }
    if let Ok(mut c) = cmd.stdin(Stdio::null()).spawn() {
        std::thread::spawn(move || {
            let _ = c.wait();
        });
    }
}

fn wait_summary(stage: WaitStage, vm: &str) -> String {
    match stage {
        WaitStage::Starting => format!("Starting {vm}…"),
        WaitStage::Restarting => format!("Restarting {vm}…"),
        WaitStage::SignIn => format!("Sign in to Windows in {vm}"),
    }
}

fn wait_body(stage: WaitStage, app: &str) -> String {
    match stage {
        WaitStage::Starting => format!("{app} will open when Windows is ready."),
        WaitStage::Restarting => format!("Windows is taking longer than usual to start. {app} will open when it's ready."),
        WaitStage::SignIn => format!("{app} will open once you've signed in."),
    }
}

/// A notification we can change and take away again (over D-Bus, with
/// gdbus; best effort).
#[derive(Default)]
struct Note {
    /// The server's id for it, once it's answered.
    id: std::sync::Arc<std::sync::Mutex<u32>>,
}

/// A string as GVariant text, for gdbus.
fn gv_str(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

impl Note {
    /// Show it, or change what it says.
    fn show(&mut self, summary: &str, body: &str) {
        let id = self.id.clone();
        let replaces = *id.lock().unwrap();
        let args = vec![
            gv_str("Guestwright"),
            replaces.to_string(),
            gv_str("guestwright"),
            gv_str(summary),
            gv_str(body),
            "[]".to_string(),
            "{'urgency': <byte 1>}".to_string(),
            // Stays until we take it away.
            "0".to_string(),
        ];
        std::thread::spawn(move || {
            let out = Command::new("gdbus")
                .args(["call", "--session", "--dest", "org.freedesktop.Notifications"])
                .args(["--object-path", "/org/freedesktop/Notifications"])
                .args(["--method", "org.freedesktop.Notifications.Notify"])
                .args(&args)
                .stderr(Stdio::null())
                .output();
            // "(uint32 42,)"
            let got = out.ok().and_then(|o| {
                let t = String::from_utf8_lossy(&o.stdout).into_owned();
                t.split(|c: char| !c.is_ascii_digit()).filter(|w| !w.is_empty()).last().and_then(|n| n.parse::<u32>().ok())
            });
            if let Some(n) = got {
                *id.lock().unwrap() = n;
            }
        });
    }

    fn close(&mut self) {
        let id = self.id.clone();
        std::thread::spawn(move || {
            // Give a show that's still on its way a moment to land.
            std::thread::sleep(Duration::from_millis(300));
            let n = *id.lock().unwrap();
            if n == 0 {
                return;
            }
            let _ = Command::new("gdbus")
                .args(["call", "--session", "--dest", "org.freedesktop.Notifications"])
                .args(["--object-path", "/org/freedesktop/Notifications"])
                .args(["--method", "org.freedesktop.Notifications.CloseNotification", &n.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    }
}

/// A desktop notification (best effort).
fn notify(summary: &str, body: &str) {
    eprintln!("guestwright-manager: {summary}: {body}");
    if let Ok(mut c) = Command::new("notify-send")
        .args(["-a", "Guestwright", "-i", "guestwright", summary, body])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = c.wait();
        });
    }
}

/// Seamless windows unless GUESTWRIGHT_SEAMLESS=0.
pub fn seamless_enabled() -> bool {
    std::env::var("GUESTWRIGHT_SEAMLESS").map_or(true, |v| v != "0")
}

// ---- the user's screen ------------------------------------------------------

fn screen_file() -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    config.join("guestwright").join("screen")
}

/// Remember the screen's size in pixels and its scale, for starting VMs
/// (and sizing windows) when there's no window to ask.
pub fn save_screen(w: u32, h: u32, ppp: f32) {
    let text = format!("{w} {h} {ppp}\n");
    if load_screen() != Some((w, h, ppp)) {
        let path = screen_file();
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(path, text);
    }
}

/// The size to give a VM's screen: the native resolution of the biggest
/// display plugged in (as the kernel knows it, which needs no window), or
/// else what a window last saw.
pub fn host_screen() -> Option<(u32, u32)> {
    native_screen(std::path::Path::new("/sys/class/drm")).or_else(|| load_screen().map(|(w, h, _)| (w, h)))
}

fn native_screen(drm: &std::path::Path) -> Option<(u32, u32)> {
    let mut best: Option<(u32, u32)> = None;
    for e in std::fs::read_dir(drm).ok()?.flatten() {
        let dir = e.path();
        if std::fs::read_to_string(dir.join("status")).map(|s| s.trim() != "connected").unwrap_or(true) {
            continue;
        }
        // The first mode listed is the display's preferred (native) one.
        let Some(mode) = std::fs::read_to_string(dir.join("modes")).ok().and_then(|m| m.lines().next().map(str::to_owned)) else {
            continue;
        };
        let Some((w, h)) = mode.trim().split_once('x') else { continue };
        let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.trim_end_matches(|c: char| !c.is_ascii_digit()).parse::<u32>()) else { continue };
        if w >= 640 && h >= 480 && best.is_none_or(|(bw, bh)| w * h > bw * bh) {
            best = Some((w, h));
        }
    }
    best
}

pub fn load_screen() -> Option<(u32, u32, f32)> {
    parse_screen(&std::fs::read_to_string(screen_file()).ok()?)
}

fn parse_screen(text: &str) -> Option<(u32, u32, f32)> {
    let mut it = text.split_whitespace();
    let w: u32 = it.next()?.parse().ok()?;
    let h: u32 = it.next()?.parse().ok()?;
    let ppp: f32 = it.next().and_then(|p| p.parse().ok()).filter(|p: &f32| *p > 0.2 && *p < 8.0).unwrap_or(1.0);
    (w >= 640 && h >= 480).then_some((w, h, ppp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_resolution_of_the_biggest_display() {
        let d = tempfile::tempdir().unwrap();
        let card = |name: &str, status: &str, modes: &str| {
            let p = d.path().join(name);
            std::fs::create_dir(&p).unwrap();
            std::fs::write(p.join("status"), status).unwrap();
            std::fs::write(p.join("modes"), modes).unwrap();
        };
        card("card1-eDP-1", "connected\n", "2560x1600\n1920x1200\n");
        card("card1-HDMI-A-1", "disconnected\n", "");
        card("card1-DP-1", "connected\n", "1920x1080\n");
        std::fs::create_dir(d.path().join("card1")).unwrap();
        assert_eq!(native_screen(d.path()), Some((2560, 1600)));
        let none = tempfile::tempdir().unwrap();
        assert_eq!(native_screen(none.path()), None);
    }

    #[test]
    fn times_as_the_vmm_writes_them() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_796_199_671), "2026-12-02T08:21:11Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn gvariant_strings() {
        assert_eq!(gv_str("Excel"), "'Excel'");
        assert_eq!(gv_str("Tony's VM"), r"'Tony\'s VM'");
        assert_eq!(gv_str(r"a\b"), r"'a\\b'");
    }

    #[test]
    fn screen_text() {
        assert_eq!(parse_screen("2560 1440 1.25\n"), Some((2560, 1440, 1.25)));
        assert_eq!(parse_screen("1920 1080"), Some((1920, 1080, 1.0)));
        assert_eq!(parse_screen("10 10 1"), None);
        assert_eq!(parse_screen("rubbish"), None);
    }
}
