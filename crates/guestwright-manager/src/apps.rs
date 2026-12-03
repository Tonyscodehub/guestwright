//! A VM's apps on the Linux desktop: the Apps window (tick which guest apps
//! get a launcher), the `.desktop` files and icons behind those launchers,
//! and the single-instance socket that launchers talk to.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, RichText};
use gw_core::apps::{self, app_key, GuestApp};

/// `--launch <vm-id> <app-key>` from a launcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchRequest {
    pub vm: String,
    pub app_key: String,
    /// Linux files to open with the app.
    pub files: Vec<PathBuf>,
}

fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn applications_dir() -> PathBuf {
    data_home().join("applications")
}

fn icons_dir() -> PathBuf {
    data_home().join("guestwright").join("icons")
}

/// Every launcher carries this category, which the menu below collects
/// into a "Guestwright Apps" group.
pub const MENU_CATEGORY: &str = "X-Guestwright";

/// A "Guestwright Apps" folder in freedesktop menus (KDE Plasma, Xfce,
/// MATE, Cinnamon and others read these).
fn ensure_menu_group() {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let dirs = data_home().join("desktop-directories");
    if std::fs::create_dir_all(&dirs).is_ok() {
        let _ = std::fs::write(
            dirs.join("guestwright-apps.directory"),
            "[Desktop Entry]\nType=Directory\nName=Guestwright Apps\nComment=Apps from your Guestwright VMs\nIcon=guestwright\n",
        );
    }
    if let Some(c) = config {
        let merged = c.join("menus").join("applications-merged");
        if std::fs::create_dir_all(&merged).is_ok() {
            let _ = std::fs::write(
                merged.join("guestwright-apps.menu"),
                format!(
                    "<!DOCTYPE Menu PUBLIC \"-//freedesktop//DTD Menu 1.0//EN\" \
                     \"http://www.freedesktop.org/standards/menu-spec/1.0/menu.dtd\">\n\
                     <Menu>\n  <Name>Applications</Name>\n  <Menu>\n    <Name>Guestwright Apps</Name>\n    \
                     <Directory>guestwright-apps.directory</Directory>\n    <Include>\n      \
                     <Category>{MENU_CATEGORY}</Category>\n    </Include>\n  </Menu>\n</Menu>\n"
                ),
            );
        }
    }
}

/// COSMIC's app grid defaults (from cosmic-app-library), written out only if
/// it has no groups file yet, so adding ours doesn't lose them.
const COSMIC_DEFAULT_GROUPS: &str = r#"[
    (name: "cosmic-office", icon: "folder-symbolic", filter: Categories(categories: ["Office"], exclude: [], include: ["org.gnome.Totem", "org.gnome.eog", "simple-scan", "thunderbird"])),
    (name: "cosmic-system", icon: "folder-symbolic", filter: Categories(categories: ["System", "Settings"], exclude: ["com.system76.CosmicStore", "com.system76.CosmicTerm"], include: [])),
    (name: "cosmic-utilities", icon: "folder-symbolic", filter: Categories(categories: ["Utility"], exclude: ["com.system76.CosmicEdit", "com.system76.CosmicFiles"], include: ["nm-connection-editor"])),
]"#;

/// Add a "Guestwright Apps" folder to COSMIC's groups (a RON list), unless
/// it's there already. `None` if nothing needs writing.
pub fn cosmic_groups_with_ours(existing: Option<&str>) -> Option<String> {
    let text = existing.filter(|t| t.trim().starts_with('[')).unwrap_or(COSMIC_DEFAULT_GROUPS);
    if text.contains(MENU_CATEGORY) {
        return existing.is_none().then(|| text.to_string());
    }
    let end = text.rfind(']')?;
    let head = text[..end].trim_end();
    let sep = if head.ends_with('[') || head.ends_with(',') { "" } else { "," };
    Some(format!(
        "{head}{sep}\n    (name: \"Guestwright Apps\", icon: \"folder-symbolic\", filter: Categories(categories: [\"{MENU_CATEGORY}\"], exclude: [], include: [])),\n]{}",
        &text[end + 1..]
    ))
}

/// COSMIC: put the folder in its app grid.
fn ensure_cosmic_group() {
    let Some(config) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    else {
        return;
    };
    let app_dir = config.join("cosmic").join("com.system76.CosmicAppLibrary");
    if !app_dir.is_dir() {
        return; // not COSMIC
    }
    let file = app_dir.join("v1").join("groups");
    let existing = std::fs::read_to_string(&file).ok();
    if let Some(new) = cosmic_groups_with_ours(existing.as_deref()) {
        let _ = std::fs::create_dir_all(app_dir.join("v1"));
        let tmp = file.with_extension("new");
        if std::fs::write(&tmp, new).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
    }
}

pub fn launcher_name(vm_id: &str, app: &GuestApp) -> String {
    format!("guestwright-{vm_id}-{}", app_key(&app.id))
}

/// Text for a .desktop value: no control characters.
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// The app key for "open with whatever Windows uses for the type".
pub const OPEN_KEY: &str = "open";

fn quoted_exe(manager: &Path) -> String {
    manager.display().to_string().replace('\\', "\\\\").replace('"', "\\\"")
}

fn mime_lines(s: &mut String, mimes: &[String], hidden: bool) {
    if !mimes.is_empty() {
        s.push_str(&format!("MimeType={};\n", mimes.join(";")));
    }
    if hidden {
        // Only for opening files: not in the app menu.
        s.push_str("NoDisplay=true\n");
    }
}

/// The .desktop file for `app` of VM `vm_id` (named `vm_name`), opening
/// `mimes`; `hidden` keeps it out of the app menu.
pub fn desktop_entry(
    manager: &Path,
    vm_id: &str,
    vm_name: &str,
    app: &GuestApp,
    icon: Option<&Path>,
    mimes: &[String],
    hidden: bool,
) -> String {
    let mut s = String::from("[Desktop Entry]\nType=Application\n");
    s.push_str(&format!("Name={}\n", clean(&app.name)));
    s.push_str(&format!("Comment={} in {} (Windows, through Guestwright)\n", clean(&app.name), clean(vm_name)));
    // The VM id and the app key are hex, so nothing needs quoting but the path.
    s.push_str(&format!(
        "Exec=\"{}\" --launch {vm_id} {} %F\n",
        manager.display().to_string().replace('\\', "\\\\").replace('"', "\\\""),
        app_key(&app.id)
    ));
    if let Some(i) = icon {
        s.push_str(&format!("Icon={}\n", i.display()));
    }
    s.push_str(&format!("Categories={MENU_CATEGORY};\nStartupNotify=true\nTerminal=false\n"));
    s.push_str(&format!("X-Guestwright-VM={vm_id}\n"));
    mime_lines(&mut s, mimes, hidden);
    s
}

/// "Open in Windows": files open in whatever Windows uses for their type.
fn open_entry(manager: &Path, vm_id: &str, vm_name: &str, mimes: &[String]) -> String {
    let mut s = String::from("[Desktop Entry]\nType=Application\n");
    s.push_str(&format!("Name=Open in Windows ({})\n", clean(vm_name)));
    s.push_str(&format!("Comment=Open in the Windows app {} uses for the file type\n", clean(vm_name)));
    s.push_str(&format!("Exec=\"{}\" --launch {vm_id} {OPEN_KEY} %F\n", quoted_exe(manager)));
    s.push_str("Icon=guestwright\nTerminal=false\n");
    s.push_str(&format!("X-Guestwright-VM={vm_id}\n"));
    mime_lines(&mut s, mimes, true);
    s
}

fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_default()
}

/// Every list of default apps that counts: mimeapps.list, and the
/// desktop-specific ones that come first when they exist (cosmic-, kde-
/// …), which would otherwise outrank ours.
fn mimeapps_paths() -> Vec<PathBuf> {
    let dir = config_home();
    let mut paths = vec![dir.join("mimeapps.list")];
    let mut desktops: Vec<String> = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .map(|d| d.trim().to_lowercase())
        .filter(|d| !d.is_empty())
        .collect();
    // Whatever the session: KDE apps (Dolphin) read kde-mimeapps.list.
    desktops.extend(["cosmic".to_string(), "kde".to_string(), "gnome".to_string()]);
    for d in desktops {
        let p = dir.join(format!("{d}-mimeapps.list"));
        if p.exists() && !paths.contains(&p) {
            paths.push(p);
        }
    }
    paths
}

/// Write every launcher for a VM from its published apps and file types,
/// and remove any it no longer needs. Apps only used for file types get a
/// launcher that stays out of the menu. Types the desktop doesn't know are
/// defined, and types marked as default become the desktop's default.
pub fn sync_launchers(vm_dir: &Path, vm_id: &str, vm_name: &str) -> std::io::Result<()> {
    use std::collections::{BTreeMap, BTreeSet};
    use gw_core::filetypes;
    let manager = std::env::current_exe()?;
    let published: BTreeSet<String> = apps::load_published(vm_dir).into_iter().collect();
    let reported = apps::load_reported(vm_dir);
    // Published apps open their usual file types (Excel: .xlsx …) without
    // being asked, unless the user took a type off.
    let shown: Vec<GuestApp> = reported.iter().filter(|a| published.contains(&a.id)).cloned().collect();
    if let Ok(true) = filetypes::auto_assign(vm_dir, &shown) {
        eprintln!("guestwright-manager: file types: gave {vm_name}'s published apps their usual types");
    }
    let types = filetypes::load(vm_dir);
    let mut mimes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for t in &types {
        mimes.entry(t.app.clone()).or_default().push(t.mime.clone());
    }
    std::fs::create_dir_all(applications_dir())?;
    let mut keep: BTreeSet<String> = BTreeSet::new();
    let mut defaults: Vec<(String, String)> = vec![];
    for app in &reported {
        let m = mimes.get(&app.id).cloned().unwrap_or_default();
        let shown = published.contains(&app.id);
        if !shown && m.is_empty() {
            continue;
        }
        let name = launcher_name(vm_id, app);
        let icon = match apps::icon_path(vm_dir, app) {
            Some(src) if src.is_file() => {
                std::fs::create_dir_all(icons_dir())?;
                let dst = icons_dir().join(format!("{name}.png"));
                std::fs::copy(&src, &dst)?;
                keep.insert(format!("{name}.png"));
                Some(dst)
            }
            _ => None,
        };
        let entry = desktop_entry(&manager, vm_id, vm_name, app, icon.as_deref(), &m, !shown);
        std::fs::write(applications_dir().join(format!("{name}.desktop")), entry)?;
        keep.insert(format!("{name}.desktop"));
        for t in types.iter().filter(|t| t.default && t.app == app.id) {
            defaults.push((t.mime.clone(), format!("{name}.desktop")));
        }
    }
    if let Some(m) = mimes.get(filetypes::WINDOWS_CHOICE) {
        let name = format!("guestwright-{vm_id}-{OPEN_KEY}");
        std::fs::write(applications_dir().join(format!("{name}.desktop")), open_entry(&manager, vm_id, vm_name, m))?;
        keep.insert(format!("{name}.desktop"));
        for t in types.iter().filter(|t| t.default && t.app == filetypes::WINDOWS_CHOICE) {
            defaults.push((t.mime.clone(), format!("{name}.desktop")));
        }
    }
    let prefix = format!("guestwright-{vm_id}-");
    for dir in [applications_dir(), icons_dir()] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with(&prefix) && !keep.contains(&n) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
    if !published.is_empty() {
        ensure_menu_group();
        ensure_cosmic_group();
    }

    // Types the desktop doesn't know: define them.
    let custom: Vec<(String, String, String)> = types
        .iter()
        .filter(|t| filetypes::is_custom(&t.mime))
        .map(|t| (t.mime.clone(), t.ext.clone(), filetypes::describe(&t.ext)))
        .collect();
    let mime_dir = data_home().join("mime");
    let package = mime_dir.join("packages").join(format!("guestwright-{vm_id}.xml"));
    let had = package.exists();
    if custom.is_empty() {
        let _ = std::fs::remove_file(&package);
    } else {
        std::fs::create_dir_all(package.parent().unwrap())?;
        std::fs::write(&package, filetypes::mime_package(&custom))?;
    }
    if had || !custom.is_empty() {
        let _ = std::process::Command::new("update-mime-database")
            .arg(&mime_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }

    // Defaults.
    for list in mimeapps_paths() {
        let old = std::fs::read_to_string(&list).unwrap_or_default();
        let new = filetypes::set_defaults(&old, &prefix, &defaults);
        if new != old && !(old.is_empty() && defaults.is_empty()) {
            if let Some(d) = list.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(&list, new)?;
        }
    }
    refresh_desktop_database();
    Ok(())
}

/// Remove every launcher for a VM (when it's deleted).
pub fn remove_all_launchers(vm_id: &str) {
    let prefix = format!("guestwright-{vm_id}-");
    for dir in [applications_dir(), icons_dir()] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with(&prefix) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
    refresh_desktop_database();
}

fn refresh_desktop_database() {
    let quiet = |cmd: &mut std::process::Command| {
        cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    };
    let mut c = std::process::Command::new("update-desktop-database");
    c.arg(applications_dir());
    quiet(&mut c);
    if let Ok(mut ch) = c.spawn() {
        std::thread::spawn(move || ch.wait());
    }
    // KDE apps (Dolphin) keep their own cache of apps and types, which
    // nothing refreshes outside a Plasma session.
    for tool in ["kbuildsycoca6", "kbuildsycoca5"] {
        let mut c = std::process::Command::new(tool);
        quiet(&mut c);
        if let Ok(mut ch) = c.spawn() {
            std::thread::spawn(move || ch.wait());
            break;
        }
    }
}

// ---- talking to the background service and the Manager --------------------

/// The background service's socket: launches go here.
pub fn session_socket() -> PathBuf {
    gw_core::display::runtime_dir().join("guestwright-session.sock")
}

/// The Manager's socket: "show", "connect", "sign in".
pub fn manager_socket() -> PathBuf {
    gw_core::display::runtime_dir().join("guestwright-manager.sock")
}

/// What arrives on either socket.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Launch(LaunchRequest),
    /// Bring the Manager to the front.
    Show,
    /// Open a VM's own window (its Windows desktop).
    Connect(String),
    /// Open it so the user can sign in, closing it again once they have.
    SignIn(String),
    /// Something changed (a VM started, settings saved): look again.
    Refresh,
    Quit,
}

pub fn encode_launch(req: &LaunchRequest) -> String {
    let mut msg = format!("launch {} {}\n", req.vm, req.app_key);
    for f in &req.files {
        let f = f.to_string_lossy();
        if !f.contains('\n') {
            msg.push_str(&format!("file {f}\n"));
        }
    }
    msg.push_str("end\n");
    msg
}

/// Send `text` to whoever listens at `path`. True if someone took it.
pub fn send_to(path: &Path, text: &str) -> bool {
    let Ok(mut s) = UnixStream::connect(path) else { return false };
    s.write_all(text.as_bytes()).is_ok()
}

/// Read requests from one connection.
pub fn read_requests(conn: impl std::io::Read, mut on: impl FnMut(Request)) {
    // "launch <vm> <key>", any "file <path>" lines, then "end".
    let mut pending: Option<LaunchRequest> = None;
    for line in BufReader::new(conn).lines().map_while(Result::ok) {
        if let Some(f) = line.strip_prefix("file ") {
            if let Some(r) = &mut pending {
                r.files.push(PathBuf::from(f));
            }
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let req = match parts[..] {
            ["launch", vm, key] => {
                if let Some(r) = pending.take() {
                    on(Request::Launch(r));
                }
                pending = Some(LaunchRequest { vm: vm.into(), app_key: key.into(), files: vec![] });
                None
            }
            ["end"] => pending.take().map(Request::Launch),
            ["show"] => Some(Request::Show),
            ["connect", vm] => Some(Request::Connect(vm.into())),
            ["signin", vm] => Some(Request::SignIn(vm.into())),
            ["refresh"] => Some(Request::Refresh),
            ["quit"] => Some(Request::Quit),
            _ => None,
        };
        if let Some(r) = req {
            on(r);
        }
    }
    if let Some(r) = pending.take() {
        on(Request::Launch(r));
    }
}

/// Answer requests at `path` on a thread of its own. False if another
/// process is already listening there.
pub fn serve(path: PathBuf, on: impl Fn(Request) + Send + Sync + 'static) -> bool {
    if UnixStream::connect(&path).is_ok() {
        return false;
    }
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else {
        eprintln!("guestwright-manager: can't listen on {}", path.display());
        return false;
    };
    let on = Arc::new(on);
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let on = on.clone();
            std::thread::spawn(move || read_requests(conn, |r| on(r)));
        }
    });
    true
}

/// The Manager's requests, for its window to pick up.
pub fn listen(queue: Arc<Mutex<Vec<Request>>>, ctx: egui::Context) {
    serve(manager_socket(), move |r| {
        if r == Request::Show {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        queue.lock().unwrap().push(r);
        ctx.request_repaint();
    });
}

/// Tell the background service something; start it first if it isn't
/// running. False if it couldn't be reached.
pub fn tell_session(text: &str) -> bool {
    if send_to(&session_socket(), text) {
        return true;
    }
    let Ok(me) = std::env::current_exe() else { return false };
    let mut cmd = std::process::Command::new(me);
    cmd.arg("--session").stdin(std::process::Stdio::null());
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe; nothing else runs in pre_exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let _ = cmd.spawn();
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if send_to(&session_socket(), text) {
            return true;
        }
    }
    false
}

/// Rewrite every published app's launcher, so older ones pick up changes
/// (such as taking files to open).
pub fn refresh_launchers(vms: &[gw_core::library::Entry]) {
    for e in vms {
        if apps::load_published(&e.dir).is_empty() && gw_core::filetypes::load(&e.dir).is_empty() {
            continue;
        }
        let _ = sync_launchers(&e.dir, &e.def.id, &e.def.name);
    }
}

// ---- the Apps window -------------------------------------------------------

pub struct AppsWindow {
    pub vm_id: String,
    vm_name: String,
    dir: PathBuf,
    apps: Vec<GuestApp>,
    published: BTreeSet<String>,
    filter: String,
    pub open: bool,
    error: Option<String>,
}

impl AppsWindow {
    pub fn new(vm_id: &str, vm_name: &str, dir: &Path) -> Self {
        let mut w = Self {
            vm_id: vm_id.into(),
            vm_name: vm_name.into(),
            dir: dir.into(),
            apps: vec![],
            published: BTreeSet::new(),
            filter: String::new(),
            open: true,
            error: None,
        };
        w.reload();
        w
    }

    fn reload(&mut self) {
        self.apps = apps::load_reported(&self.dir);
        self.published = apps::load_published(&self.dir).into_iter().collect();
    }

    fn set_published(&mut self, app: &GuestApp, on: bool) {
        if on {
            self.published.insert(app.id.clone());
        } else {
            self.published.remove(&app.id);
        }
        let ids: Vec<String> = self.published.iter().cloned().collect();
        let r = apps::save_published(&self.dir, &ids).and_then(|_| sync_launchers(&self.dir, &self.vm_id, &self.vm_name));
        self.error = r.err().map(|e| e.to_string());
    }

    /// Draw the window. `refresh` is called when the user asks for a fresh
    /// list from the guest (true if the VM is running to ask).
    pub fn show(&mut self, ctx: &egui::Context, mut refresh: impl FnMut() -> bool) {
        let mut open = self.open;
        egui::Window::new(format!("Apps – {}", self.vm_name))
            .open(&mut open)
            .default_size([520.0, 560.0])
            .show(ctx, |ui| {
                ui.label(
                    "Tick an app to put it on your Linux desktop. It opens from your app launcher like any \
                     other, starting the VM if it isn't running.",
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("⟳ Refresh list from Windows").clicked() {
                        if refresh() {
                            self.error = Some("Asked Windows for its apps; the list updates in a few seconds.".into());
                        } else {
                            self.error = Some("Start the VM (with Guestwright Tools installed) to refresh.".into());
                        }
                    }
                    if ui.button("Reload").clicked() {
                        self.reload();
                    }
                    ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter").desired_width(160.0));
                });
                if let Some(e) = &self.error {
                    ui.label(RichText::new(e).weak());
                }
                ui.separator();
                if self.apps.is_empty() {
                    ui.add_space(20.0);
                    ui.label(
                        "No apps yet. Start the VM, install Guestwright Tools from the GW_TOOLS drive, \
                         and the list appears here.",
                    );
                    return;
                }
                let f = self.filter.to_lowercase();
                let shown: Vec<GuestApp> =
                    self.apps.iter().filter(|a| f.is_empty() || a.name.to_lowercase().contains(&f)).cloned().collect();
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    for app in shown {
                        ui.horizontal(|ui| {
                            let mut on = self.published.contains(&app.id);
                            if ui.checkbox(&mut on, "").changed() {
                                self.set_published(&app, on);
                            }
                            match apps::icon_path(&self.dir, &app) {
                                Some(p) if p.is_file() => {
                                    ui.add(
                                        egui::Image::new(format!("file://{}", p.display()))
                                            .fit_to_exact_size(egui::vec2(24.0, 24.0)),
                                    );
                                }
                                _ => {
                                    ui.add_space(28.0);
                                }
                            }
                            ui.label(&app.name);
                        });
                    }
                });
            });
        self.open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosmic_groups() {
        // No file yet: COSMIC's defaults plus ours.
        let fresh = cosmic_groups_with_ours(None).unwrap();
        assert!(fresh.contains("cosmic-office") && fresh.contains("cosmic-utilities"));
        assert!(fresh.contains("Guestwright Apps"));
        assert_eq!(fresh.matches("(name:").count(), 4);
        assert!(fresh.trim_end().ends_with(']'));
        // An existing list, last entry without a trailing comma: ours appended.
        let mine = "[\n    (name: \"Games\", icon: \"folder-symbolic\", filter: AppIds([\"steam\"]))\n]";
        let out = cosmic_groups_with_ours(Some(mine)).unwrap();
        assert!(out.contains("AppIds([\"steam\"])),\n    (name: \"Guestwright Apps\""));
        // Already there: nothing to write.
        assert_eq!(cosmic_groups_with_ours(Some(&out)), None);
        // An empty list.
        assert!(cosmic_groups_with_ours(Some("[]")).unwrap().starts_with("[\n    (name: \"Guestwright Apps\""));
        // And COSMIC can read what we write (its types, mirrored).
        #[derive(serde::Deserialize, Debug)]
        #[allow(dead_code)]
        enum FilterType {
            AppIds(Vec<String>),
            Categories { categories: Vec<String>, exclude: Vec<String>, include: Vec<String> },
            None,
        }
        #[derive(serde::Deserialize, Debug)]
        #[allow(dead_code)]
        struct AppGroup {
            name: String,
            icon: String,
            filter: FilterType,
        }
        for text in [fresh, out] {
            let groups: Vec<AppGroup> = ron::from_str(&text).unwrap();
            assert_eq!(groups.last().unwrap().name, "Guestwright Apps");
        }
    }

    #[test]
    fn desktop_entries_launch_by_key() {
        let app = GuestApp { id: "Microsoft.Office.WINWORD.EXE.15".into(), name: "Word".into(), icon: None };
        let e = desktop_entry(Path::new("/home/tony/.local/bin/guestwright-manager"), "6ecc24e5", "Win11Test", &app, None, &[], false);
        assert!(e.starts_with("[Desktop Entry]\nType=Application\nName=Word\n"));
        assert!(e.contains(&format!(
            "Exec=\"/home/tony/.local/bin/guestwright-manager\" --launch 6ecc24e5 {} %F\n",
            app_key(&app.id)
        )));
        assert!(!e.contains("Icon="));
        let with_icon = desktop_entry(Path::new("/m"), "1", "VM", &app, Some(Path::new("/i/x.png")), &[], false);
        assert!(with_icon.contains("Icon=/i/x.png\n"));
        assert!(!with_icon.contains("MimeType") && !with_icon.contains("NoDisplay"));
        let typed = desktop_entry(Path::new("/m"), "1", "VM", &app, None, &["a/b".into(), "c/d".into()], true);
        assert!(typed.contains("MimeType=a/b;c/d;\n") && typed.contains("NoDisplay=true\n"));
    }
}
