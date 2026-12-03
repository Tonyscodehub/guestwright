//! "Share Files with VMs…": sets up Samba shares of your home folder (and of everything else)
//! that only this computer can reach, and keeps its details for the VMs.
//!
//! The system changes need root, so the Manager runs itself through pkexec
//! (`--share-helper <mode>`), which shows the desktop's usual password
//! prompt. Guestwright never sees your login password: the share uses its
//! own random Samba password, passed to the helper on stdin.

use std::ffi::CStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};

use eframe::egui::{self, RichText};
use gw_core::fileshare::{self, FileShare, SAMBA_CONF, SMB_CONF};

const EXIT_EXISTS: i32 = 3;
const EXIT_NO_SAMBA: i32 = 4;

// ---- the root helper ----------------------------------------------------

fn find_tool(name: &str) -> Option<PathBuf> {
    ["/usr/sbin", "/usr/bin", "/sbin", "/bin"].iter().map(|d| Path::new(d).join(name)).find(|p| p.exists())
}

pub fn samba_installed() -> bool {
    find_tool("smbd").is_some()
}

/// The user pkexec was run by: (name, home).
fn invoking_user() -> Option<(String, PathBuf)> {
    let uid: libc::uid_t = std::env::var("PKEXEC_UID").ok()?.parse().ok()?;
    // SAFETY: getpwuid returns a static record or null; we copy out at once.
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() || uid == 0 {
            return None;
        }
        let name = CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
        let home = PathBuf::from(CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned());
        Some((name, home))
    }
}

fn run_quiet(cmd: &mut Command) -> bool {
    cmd.stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn set_samba_password(smbpasswd: &Path, user: &str, password: &str) -> Result<(), String> {
    let mut child = Command::new(smbpasswd)
        .args(["-s", "-a", user])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("couldn't run smbpasswd: {e}"))?;
    if let Some(mut i) = child.stdin.take() {
        let _ = writeln!(i, "{password}\n{password}");
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("smbpasswd failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let _ = run_quiet(Command::new(smbpasswd).args(["-e", user]));
    Ok(())
}

/// Write our share into Samba's configuration, checking it with testparm
/// and putting things back if it doesn't pass.
fn write_samba_config(user: &str, section: Option<&str>) -> Result<(), String> {
    let old_ours = std::fs::read_to_string(SAMBA_CONF).ok();
    let ours = fileshare::merge_sections(old_ours.as_deref().unwrap_or(""), user, section);
    let smb = std::fs::read_to_string(SMB_CONF).map_err(|e| format!("couldn't read {SMB_CONF}: {e}"))?;
    let new_smb = fileshare::with_include(&smb);
    std::fs::write(SAMBA_CONF, &ours).map_err(|e| format!("couldn't write {SAMBA_CONF}: {e}"))?;
    if let Some(n) = &new_smb {
        let backup = format!("{SMB_CONF}.before-guestwright");
        if !Path::new(&backup).exists() {
            let _ = std::fs::write(&backup, &smb);
        }
        std::fs::write(SMB_CONF, n).map_err(|e| format!("couldn't update {SMB_CONF}: {e}"))?;
    }
    if let Some(testparm) = find_tool("testparm") {
        let out = Command::new(testparm).args(["-s"]).stdout(Stdio::null()).stderr(Stdio::piped()).output();
        if let Ok(o) = out {
            if !o.status.success() {
                // Put things back as they were.
                match &old_ours {
                    Some(t) => drop(std::fs::write(SAMBA_CONF, t)),
                    None => drop(std::fs::remove_file(SAMBA_CONF)),
                }
                if new_smb.is_some() {
                    let _ = std::fs::write(SMB_CONF, &smb);
                }
                let err = String::from_utf8_lossy(&o.stderr);
                let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
                return Err(format!("Samba didn't accept the new configuration, so it was put back: {last}"));
            }
        }
    }
    Ok(())
}

fn reload_samba() -> Result<(), String> {
    let _ = run_quiet(Command::new("systemctl").args(["enable", "--now", "smbd"]));
    if run_quiet(Command::new("systemctl").args(["reload-or-restart", "smbd"])) {
        return Ok(());
    }
    if run_quiet(Command::new("systemctl").args(["restart", "samba"])) {
        return Ok(());
    }
    Err("couldn't start or reload Samba (smbd)".into())
}

/// `guestwright-manager --share-helper <mode>`, as root via pkexec.
/// Modes: `setup` (password on stdin, used only if there's no Samba
/// account yet), `password` (set the Samba password from stdin), and
/// `remove`. Exit 0 on success, 3 if `setup` found an existing account
/// (the share is set up but its password left alone), 4 without Samba,
/// 2 on any other failure (with the reason on stderr).
pub fn helper_main(mode: Option<&str>) -> i32 {
    match helper(mode.unwrap_or("")) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e}");
            2
        }
    }
}

fn helper(mode: &str) -> Result<i32, String> {
    // SAFETY: no arguments.
    if unsafe { libc::geteuid() } != 0 {
        return Err("the file sharing helper must be run through pkexec".into());
    }
    if mode == "refresh" {
        return refresh_all();
    }
    let (user, home) = invoking_user().ok_or("couldn't tell which user asked for this")?;
    let (Some(_), Some(smbpasswd), Some(pdbedit)) = (find_tool("smbd"), find_tool("smbpasswd"), find_tool("pdbedit")) else {
        eprintln!("Samba isn't installed");
        return Ok(EXIT_NO_SAMBA);
    };
    let read_password = || -> Result<String, String> {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
        let pw = line.trim_end_matches(['\r', '\n']).to_string();
        if pw.is_empty() {
            return Err("no password was given".into());
        }
        Ok(pw)
    };
    match mode {
        "setup" => {
            let pw = read_password()?;
            write_samba_config(&user, Some(&fileshare::samba_section(&user, &home)))?;
            let exists = run_quiet(Command::new(&pdbedit).args(["-L", "-u", &user]));
            if !exists {
                set_samba_password(&smbpasswd, &user, &pw)?;
            }
            reload_samba()?;
            Ok(if exists { EXIT_EXISTS } else { 0 })
        }
        "password" => {
            let pw = read_password()?;
            set_samba_password(&smbpasswd, &user, &pw)?;
            reload_samba()?;
            Ok(0)
        }
        "remove" => {
            write_samba_config(&user, None)?;
            reload_samba()?;
            Ok(0)
        }
        _ => Err(format!("unknown mode '{mode}'")),
    }
}

/// `--share-helper refresh`, as root when the package is installed or
/// upgraded: bring every user's shares up to this version's settings
/// (keeping what each shares), so nobody has to set up sharing again.
fn refresh_all() -> Result<i32, String> {
    let Ok(old) = std::fs::read_to_string(SAMBA_CONF) else { return Ok(0) };
    let homes = fileshare::shared_homes(&old);
    let mut new = old.clone();
    for (user, home) in &homes {
        new = fileshare::merge_sections(&new, user, Some(&fileshare::samba_section(user, home)));
    }
    if new == old {
        return Ok(0);
    }
    if find_tool("smbd").is_none() {
        return Ok(EXIT_NO_SAMBA);
    }
    // One write, checked by testparm (and put back if it fails), for all.
    let mut it = homes.iter();
    let Some((first, home)) = it.next() else { return Ok(0) };
    std::fs::write(SAMBA_CONF, &new).map_err(|e| format!("couldn't write {SAMBA_CONF}: {e}"))?;
    if let Err(e) = write_samba_config(first, Some(&fileshare::samba_section(first, home))) {
        let _ = std::fs::write(SAMBA_CONF, &old);
        return Err(e);
    }
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(SAMBA_CONF, std::fs::Permissions::from_mode(0o644));
    reload_samba()?;
    for (user, _) in &homes {
        println!("Guestwright: brought {user}'s file sharing up to date");
    }
    Ok(0)
}

// ---- running it from the Manager -----------------------------------------

enum Outcome {
    Done,
    Exists,
    NoSamba,
    Cancelled,
    Failed(String),
}

/// Run the helper through pkexec on a thread (the prompt blocks).
fn spawn_helper(mode: &'static str, password: Option<String>) -> Receiver<Outcome> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let outcome = (|| {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let mut child = Command::new("pkexec")
                .arg(exe)
                .args(["--share-helper", mode])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("couldn't run pkexec: {e}"))?;
            if let Some(mut i) = child.stdin.take() {
                let _ = writeln!(i, "{}", password.unwrap_or_default());
            }
            let out = child.wait_with_output().map_err(|e| e.to_string())?;
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Ok(match out.status.code() {
                Some(0) => Outcome::Done,
                Some(EXIT_EXISTS) => Outcome::Exists,
                Some(EXIT_NO_SAMBA) => Outcome::NoSamba,
                Some(126) | Some(127) if err.is_empty() || err.contains("Not authorized") || err.contains("dismissed") => {
                    Outcome::Cancelled
                }
                _ => Outcome::Failed(if err.is_empty() { "the helper failed".into() } else { err }),
            })
        })();
        let _ = tx.send(outcome.unwrap_or_else(Outcome::Failed));
    });
    rx
}

fn current_user() -> (String, PathBuf) {
    // SAFETY: as in invoking_user, for our own uid.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() {
            return (
                CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned(),
                PathBuf::from(CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned()),
            );
        }
    }
    (std::env::var("USER").unwrap_or_default(), std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default())
}

fn done_text(home: &str, files: Option<&str>) -> String {
    match files {
        Some(files) => format!(
            "Done. In Windows, your home folder is drive {home} (\"Linux home\") and everything else is drive {files} (\"Linux files\"), within a minute in running VMs and at sign-in from now on."
        ),
        None => format!(
            "Done. In Windows, your home folder is drive {home} (\"Linux home\"), within a minute in running VMs and at sign-in from now on."
        ),
    }
}

enum Step {
    Idle,
    Busy(Receiver<Outcome>, &'static str, Option<String>),
    /// A Samba account exists: use its password, or replace it.
    Existing,
    Message(String, bool),
}

pub struct ShareWindow {
    step: Step,
    existing_pw: String,
    user: String,
    home: PathBuf,
    /// Windows drive letters: the home folder's, and everything else's.
    drive: String,
    files_drive: String,
    /// Share everything else too, or just the home folder.
    everything: bool,
}

/// What the Manager should do after a frame.
pub enum ShareEvent {
    /// Tell running VMs to map the share again.
    Changed,
}

impl ShareWindow {
    pub fn new() -> Self {
        let (user, home) = current_user();
        let current = fileshare::load();
        let drive = current.as_ref().map_or("L:".to_string(), |c| c.drive.clone());
        let files_drive = current.as_ref().filter(|c| c.files_share.is_some()).map_or("M:".to_string(), |c| c.files_drive.clone());
        let everything = current.as_ref().is_some_and(|c| c.files_share.is_some());
        Self { step: Step::Idle, existing_pw: String::new(), user, home, drive, files_drive, everything }
    }

    fn start(&mut self, mode: &'static str, password: Option<String>) {
        self.step = Step::Busy(spawn_helper(mode, password.clone()), mode, password);
    }

    fn save(&self, password: String) -> Result<(), String> {
        let fs = FileShare {
            share: fileshare::share_name(&self.user),
            user: self.user.clone(),
            password,
            drive: self.drive.clone(),
            home: self.home.clone(),
            files_share: self.everything.then(|| fileshare::files_share_name(&self.user)),
            files_drive: self.files_drive.clone(),
            // Setting up always adds both shares to Samba.
            files_ready: true,
            samba_version: fileshare::SAMBA_VERSION,
        };
        fileshare::save(&fs).map_err(|e| format!("couldn't save the share's details: {e}"))
    }

    /// Draw the window; false once it's closed.
    pub fn show(&mut self, ctx: &egui::Context, event: &mut Option<ShareEvent>) -> bool {
        // Collect a finished helper run.
        if let Step::Busy(rx, mode, pw) = &self.step {
            if let Ok(o) = rx.try_recv() {
                let (mode, pw) = (*mode, pw.clone());
                self.step = match (o, mode) {
                    (Outcome::Done, "remove") => {
                        fileshare::forget();
                        Step::Message(
                            "File sharing is off. VMs that are running keep the drive until Windows restarts or you sign out.".into(),
                            false,
                        )
                    }
                    (Outcome::Done, _) => match self.save(pw.unwrap_or_default()) {
                        Ok(()) => {
                            *event = Some(ShareEvent::Changed);
                            Step::Message(
                                done_text(&self.drive, self.everything.then_some(self.files_drive.as_str())),
                                false,
                            )
                        }
                        Err(e) => Step::Message(e, true),
                    },
                    // Already has a Samba account: if it's the one we set up
                    // (we know its password), just carry on with it.
                    (Outcome::Exists, _) => match fileshare::load() {
                        Some(c) if c.user == self.user => match self.save(c.password) {
                            Ok(()) => {
                                *event = Some(ShareEvent::Changed);
                                Step::Message(done_text(&self.drive, self.everything.then_some(self.files_drive.as_str())), false)
                            }
                            Err(e) => Step::Message(e, true),
                        },
                        _ => Step::Existing,
                    },
                    (Outcome::NoSamba, _) => Step::Message(
                        "Samba isn't installed. Install it with: sudo apt install samba\nThen try again.".into(),
                        true,
                    ),
                    (Outcome::Cancelled, _) => Step::Idle,
                    (Outcome::Failed(e), _) => Step::Message(format!("That didn't work: {e}"), true),
                };
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }

        let mut open = true;
        let mut close = false;
        egui::Window::new("Share Your Files with VMs")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(480.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_max_width(480.0);
                let current = fileshare::load();
                match &mut self.step {
                    Step::Idle => {
                        ui.label("Make your Linux files a drive in your Windows VMs, so Windows apps can open and save them in place.");
                        ui.add_space(6.0);
                        let before = (self.everything, self.drive.clone(), self.files_drive.clone());
                        ui.radio_value(&mut self.everything, false, RichText::new("Home folder only").strong());
                        ui.indent("share-home-only", |ui| {
                            ui.label(RichText::new(format!(
                                "Windows sees just your home folder ({}). The safer choice: Windows apps can't reach anything else on this computer. Files elsewhere (your NAS, USB sticks) won't open in Windows apps.",
                                self.home.display()
                            )).small());
                        });
                        ui.add_space(4.0);
                        ui.radio_value(&mut self.everything, true, RichText::new("Home folder and everything else").strong());
                        ui.indent("share-everything", |ui| {
                            ui.label(RichText::new(
                                "Also gives Windows a second drive with everything your Linux account can reach – other drives, your NAS, USB sticks – so files open in Windows apps wherever they are. Any Windows app can then read and change those files too.",
                            ).small());
                        });
                        ui.add_space(8.0);
                        // Drive letters (changing them needs no password: running
                        // VMs just map again).
                        egui::Grid::new("share-drives").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                            ui.label("Home folder in Windows:");
                            drive_picker(ui, "share-home-drive", &mut self.drive, &self.files_drive);
                            ui.end_row();
                            if self.everything {
                                ui.label("Everything else in Windows:");
                                drive_picker(ui, "share-files-drive", &mut self.files_drive, &self.drive);
                                ui.end_row();
                            }
                        });
                        ui.add_space(6.0);
                        ui.label(RichText::new(
                            "It's shared with Samba, and only this computer and its VMs can reach it – not the rest of your network. Windows sees only what your Linux account can. Setting up asks for your password once, to change the system's Samba settings. The share gets its own random password; Guestwright never sees yours.",
                        ).small());
                        ui.add_space(8.0);
                        // Already set up: changes take effect straight away,
                        // unless they need Samba changed.
                        let changed = before != (self.everything, self.drive.clone(), self.files_drive.clone());
                        // Set up by an older version (without today's protections), or
                        // without the second share.
                        let outdated = current.as_ref().is_some_and(|c| c.samba_version < fileshare::SAMBA_VERSION);
                        let needs_setup = outdated || current.as_ref().is_some_and(|c| self.everything && !c.can_share_everything());
                        if changed && !needs_setup {
                            if let Some(mut c) = current.clone() {
                                c.drive = self.drive.clone();
                                c.files_drive = self.files_drive.clone();
                                c.files_share = self.everything.then(|| fileshare::files_share_name(&self.user));
                                match fileshare::save(&c) {
                                    Ok(()) => *event = Some(ShareEvent::Changed),
                                    Err(e) => self.step = Step::Message(format!("couldn't save that: {e}"), true),
                                }
                            }
                        }
                        if let Some(c) = &current {
                            let status = match &c.files_share {
                                Some(_) => format!("On: your home folder is drive {}, and everything else drive {}.", c.drive, c.files_drive),
                                None => format!("On: your home folder is drive {}.", c.drive),
                            };
                            ui.label(RichText::new(status).strong());
                            if outdated {
                                ui.colored_label(
                                    ui.visuals().warn_fg_color,
                                    "Sharing was set up by an older Guestwright: Update Sharing keeps your SSH keys, passwords, browser profiles, and app settings out of Windows.",
                                );
                            } else if needs_setup {
                                ui.colored_label(
                                    ui.visuals().warn_fg_color,
                                    format!("Sharing everything else needs Samba's settings changed once: Share Other Drives Too (drive {}).", self.files_drive),
                                );
                            }
                            ui.add_space(4.0);
                        }
                        if !samba_installed() {
                            ui.colored_label(ui.visuals().error_fg_color, "Samba isn't installed. Install it with: sudo apt install samba");
                        }
                        ui.horizontal(|ui| {
                            let label = match &current {
                                None => "Set Up File Sharing".to_string(),
                                Some(_) if outdated => "Update Sharing".to_string(),
                                Some(_) if needs_setup => format!("Share Other Drives Too ({})", self.files_drive),
                                Some(_) => "Set Up Again".to_string(),
                            };
                            if ui.add_enabled(samba_installed(), egui::Button::new(label)).clicked() {
                                match fileshare::random_password() {
                                    Ok(pw) => self.start("setup", Some(pw)),
                                    Err(e) => self.step = Step::Message(format!("couldn't make a password: {e}"), true),
                                }
                            }
                            if current.is_some() && ui.button("Turn Off").clicked() {
                                self.start("remove", None);
                            }
                            if ui.button("Close").clicked() {
                                close = true;
                            }
                        });
                    }
                    Step::Busy(..) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Waiting for you to authenticate, then setting up Samba…");
                        });
                    }
                    Step::Existing => {
                        ui.label(format!(
                            "You already have a Samba password for {}, used when other computers connect to this one. Enter it so your VMs can use it too, or let Guestwright replace it with a new one.",
                            self.user
                        ));
                        ui.label(RichText::new("If you replace it, anything else that uses your current Samba password will need the new one, which Guestwright keeps to itself.").small());
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("Samba password:");
                            ui.add(egui::TextEdit::singleline(&mut self.existing_pw).password(true).desired_width(220.0));
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.add_enabled(!self.existing_pw.is_empty(), egui::Button::new("Use This Password")).clicked() {
                                let pw = std::mem::take(&mut self.existing_pw);
                                self.step = match self.save(pw) {
                                    Ok(()) => {
                                        *event = Some(ShareEvent::Changed);
                                        Step::Message(format!("{} If the password was wrong, they won't appear – use Set Up Again and replace it.", done_text(&self.drive, self.everything.then_some(self.files_drive.as_str()))), false)
                                    }
                                    Err(e) => Step::Message(e, true),
                                };
                            }
                            if ui.button("Replace It").clicked() {
                                match fileshare::random_password() {
                                    Ok(pw) => self.start("password", Some(pw)),
                                    Err(e) => self.step = Step::Message(format!("couldn't make a password: {e}"), true),
                                }
                            }
                            if ui.button("Cancel").clicked() {
                                self.step = Step::Idle;
                            }
                        });
                    }
                    Step::Message(text, error) => {
                        let error = *error;
                        if error {
                            ui.colored_label(ui.visuals().error_fg_color, text.as_str());
                        } else {
                            ui.label(text.as_str());
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("OK").clicked() {
                                close = true;
                            }
                            if error && ui.button("Back").clicked() {
                                self.step = Step::Idle;
                            }
                        });
                    }
                }
            });
        // Keep the window while the helper runs, so its result isn't lost.
        open && !close || matches!(self.step, Step::Busy(..))
    }
}

/// A drive letter, D: to Z:, apart from `other` (the other share's).
fn drive_picker(ui: &mut egui::Ui, id: &str, value: &mut String, other: &str) {
    egui::ComboBox::from_id_salt(id).selected_text(value.as_str()).width(70.0).show_ui(ui, |ui| {
        for c in 'D'..='Z' {
            let d = format!("{c}:");
            if d != other {
                ui.selectable_value(value, d.clone(), d);
            }
        }
    });
}
