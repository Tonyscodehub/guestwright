//! Form pieces shared by the New VM wizard and the Settings dialog.

use std::path::PathBuf;

use eframe::egui::{self, RichText};
use gw_core::vmdef::{Boot, GuestOs, Chipset};

pub fn heading(ui: &mut egui::Ui, title: &str, blurb: &str) {
    ui.label(RichText::new(title).size(18.0).strong());
    if !blurb.is_empty() {
        ui.add_space(2.0);
        ui.label(RichText::new(blurb).weak());
    }
    ui.add_space(10.0);
}

pub fn note(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(4.0)
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(format!("ℹ  {text}")).small()).wrap());
        });
}

/// A path text box with a Browse… button. Returns true if changed.
pub fn path_picker(
    ui: &mut egui::Ui,
    label: &str,
    path: &mut String,
    filter: Option<(&str, &[&str])>,
) -> bool {
    let mut changed = false;
    ui.label(label);
    ui.horizontal(|ui| {
        let w = ui.available_width() - 90.0;
        changed |= ui.add(egui::TextEdit::singleline(path).desired_width(w)).changed();
        if ui.button("Browse…").clicked() {
            let mut dlg = rfd::FileDialog::new();
            if let Some((name, exts)) = filter {
                // GTK and portal filters match case-sensitively: offer both
                // cases (Microsoft's ISOs are .ISO), and an escape hatch.
                let mut all: Vec<String> = Vec::new();
                for e in exts {
                    all.push(e.to_lowercase());
                    all.push(e.to_uppercase());
                }
                all.dedup();
                dlg = dlg.add_filter(name, &all).add_filter("All files", &["*"]);
            }
            let start = PathBuf::from(path.as_str());
            if let Some(dir) = start.parent().filter(|d| d.is_dir()) {
                dlg = dlg.set_directory(dir);
            }
            if let Some(p) = dlg.pick_file() {
                *path = p.display().to_string();
                changed = true;
            }
        }
    });
    ui.add_space(6.0);
    changed
}

pub fn os_picker(ui: &mut egui::Ui, os: &mut GuestOs) -> bool {
    let mut changed = false;
    egui::ComboBox::from_id_salt("guest-os")
        .width(220.0)
        .selected_text(os.label())
        .show_ui(ui, |ui| {
            for o in GuestOs::ALL {
                changed |= ui.selectable_value(os, o, o.label()).changed();
            }
        });
    changed
}

pub fn processors(ui: &mut egui::Ui, cpus: &mut u8) {
    let host = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(32) as u8;
    ui.horizontal(|ui| {
        ui.label("Number of virtual processors:");
        ui.add(egui::DragValue::new(cpus).range(1..=32).speed(0.1));
    });
    ui.label(RichText::new(format!("This host has {host} logical processors.")).weak().small());
    if *cpus > host {
        ui.colored_label(ui.visuals().warn_fg_color, "More virtual processors than the host has will run slowly.");
    }
}

pub fn memory(ui: &mut egui::Ui, mib: &mut u64) {
    ui.horizontal(|ui| {
        ui.label("Startup memory:");
        ui.add(egui::DragValue::new(mib).range(128..=262_144).speed(64.0).suffix(" MB"));
    });
    ui.horizontal_wrapped(|ui| {
        for (label, v) in [("1 GB", 1024), ("2 GB", 2048), ("4 GB", 4096), ("8 GB", 8192), ("16 GB", 16384)] {
            if ui.selectable_label(*mib == v, label).clicked() {
                *mib = v;
            }
        }
    });
    if let Some(total) = host_memory_mib() {
        ui.label(RichText::new(format!("This host has {} of memory.", format_mib(total))).weak().small());
        if *mib > total * 3 / 4 {
            ui.colored_label(ui.visuals().warn_fg_color, "That leaves very little memory for the host.");
        }
    }
}

pub fn host_memory_mib() -> Option<u64> {
    let m = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = m.lines().find(|l| l.starts_with("MemTotal:"))?.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

pub fn format_mib(mib: u64) -> String {
    if mib >= 1024 && mib.is_multiple_of(1024) {
        format!("{} GB", mib / 1024)
    } else if mib >= 1024 {
        format!("{:.1} GB", mib as f64 / 1024.0)
    } else {
        format!("{mib} MB")
    }
}

/// Editable boot settings, as strings for the text boxes.
#[derive(Clone, Debug, Default)]
pub struct BootForm {
    pub uefi: bool,
    pub kernel: String,
    pub initrd: String,
    pub append: String,
    pub iso: String,
    pub secure_boot: bool,
    pub chipset: Chipset,
}

impl BootForm {
    pub fn for_os(os: GuestOs) -> Self {
        let exists = |p: &str| std::path::Path::new(p).exists().then(|| p.to_string());
        Self {
            uefi: os.is_windows(),
            kernel: exists("/boot/vmlinuz").unwrap_or_default(),
            initrd: exists("/boot/initrd.img").unwrap_or_default(),
            append: String::new(),
            iso: String::new(),
            secure_boot: os.is_windows(),
            chipset: Chipset::Q35,
        }
    }

    pub fn from_boot(b: &Boot) -> Self {
        match b {
            Boot::DirectKernel { kernel, initrd, append } => Self {
                uefi: false,
                kernel: kernel.display().to_string(),
                initrd: initrd.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                append: append.clone(),
                ..Default::default()
            },
            Boot::Uefi { iso, secure_boot, chipset } => Self {
                uefi: true,
                iso: iso.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                secure_boot: *secure_boot,
                chipset: *chipset,
                ..Default::default()
            },
        }
    }

    pub fn to_boot(&self) -> Boot {
        let opt = |s: &str| (!s.trim().is_empty()).then(|| PathBuf::from(s.trim()));
        if self.uefi {
            Boot::Uefi { iso: opt(&self.iso), secure_boot: self.secure_boot, chipset: self.chipset }
        } else {
            Boot::DirectKernel {
                kernel: PathBuf::from(self.kernel.trim()),
                initrd: opt(&self.initrd),
                append: self.append.trim().to_string(),
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.uefi, false, "Direct kernel boot (Linux)");
            ui.radio_value(&mut self.uefi, true, "UEFI firmware");
        });
        ui.add_space(8.0);
        if self.uefi {
            path_picker(ui, "Install from ISO image:", &mut self.iso, Some(("Disc images", &["iso"])));
            ui.horizontal(|ui| {
                ui.label("Chipset:");
                egui::ComboBox::from_id_salt("chipset").selected_text(self.chipset.label()).show_ui(ui, |ui| {
                    for c in [Chipset::Q35, Chipset::Pc] {
                        ui.selectable_value(&mut self.chipset, c, c.label());
                    }
                });
            });
            ui.add_enabled_ui(self.chipset == Chipset::Q35, |ui| {
                ui.checkbox(&mut self.secure_boot, "Enable Secure Boot");
            });
            if self.chipset == Chipset::Pc && self.secure_boot {
                ui.colored_label(ui.visuals().warn_fg_color, "Secure Boot needs the Q35 chipset.");
            }
            ui.add_space(6.0);
            note(ui, "UEFI boot is in preview. Settings such as the boot order are kept in the VM's folder; Secure Boot uses Microsoft's keys.");
        } else {
            path_picker(ui, "Kernel (bzImage or vmlinux):", &mut self.kernel, None);
            unreadable_help(ui, &[self.kernel.as_str(), self.initrd.as_str()]);
            path_picker(ui, "Initial ramdisk (optional):", &mut self.initrd, None);
            ui.label("Extra kernel parameters (optional):");
            ui.add(egui::TextEdit::singleline(&mut self.append).hint_text("root=/dev/vda rw").desired_width(f32::INFINITY));
        }
    }
}

/// Why a file can't be used, if it can't. Ubuntu and Pop!_OS make the kernel
/// in /boot readable only by root, which is the usual reason.
pub fn file_problem(path: &str) -> Option<String> {
    let p = path.trim();
    if p.is_empty() {
        return None;
    }
    match std::fs::File::open(p) {
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Some(format!("{p} is only readable by root."))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(format!("{p} doesn't exist.")),
        Err(e) => Some(format!("{p}: {e}")),
    }
}

/// The commands that copy /boot files somewhere the user owns.
pub fn copy_command(paths: &[&str]) -> String {
    let files: Vec<&str> = paths.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect();
    format!(
        "mkdir -p ~/guestwright-kernel && sudo cp {} ~/guestwright-kernel/ && sudo chown $USER: ~/guestwright-kernel/*",
        files.join(" ")
    )
}

fn unreadable_help(ui: &mut egui::Ui, paths: &[&str]) {
    let denied: Vec<&str> = paths
        .iter()
        .copied()
        .filter(|p| matches!(std::fs::File::open(p.trim()), Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied))
        .collect();
    if denied.is_empty() {
        return;
    }
    egui::Frame::new()
        .fill(ui.visuals().warn_fg_color.gamma_multiply(0.12))
        .corner_radius(4.0)
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Only root can read these files").strong());
            ui.label("Copy them somewhere you own by running this in a terminal, then choose the copies:");
            let cmd = copy_command(&denied);
            ui.label(RichText::new(&cmd).monospace().small());
            if ui.button("📋 Copy command").clicked() {
                ui.ctx().copy_text(cmd);
            }
        });
    ui.add_space(6.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_form_round_trips() {
        for b in [
            Boot::DirectKernel { kernel: "/k".into(), initrd: Some("/i".into()), append: "quiet".into() },
            Boot::DirectKernel { kernel: "/k".into(), initrd: None, append: String::new() },
            Boot::Uefi { iso: Some("/w.iso".into()), secure_boot: true, chipset: Chipset::Q35 },
            Boot::Uefi { iso: None, secure_boot: false, chipset: Chipset::Pc },
        ] {
            assert_eq!(BootForm::from_boot(&b).to_boot(), b);
        }
    }

    #[test]
    fn copy_command_lists_only_given_files() {
        let c = copy_command(&["/boot/vmlinuz", " ", "/boot/initrd.img"]);
        assert!(c.contains("sudo cp /boot/vmlinuz /boot/initrd.img ~/guestwright-kernel/"));
        assert!(file_problem("").is_none());
        assert!(file_problem("/definitely/not/here").unwrap().contains("doesn't exist"));
    }

    #[test]
    fn memory_formatting() {
        assert_eq!(format_mib(512), "512 MB");
        assert_eq!(format_mib(2048), "2 GB");
        assert_eq!(format_mib(1536), "1.5 GB");
    }
}
