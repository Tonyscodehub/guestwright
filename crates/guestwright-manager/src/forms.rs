//! Form pieces shared by the New VM wizard and the Settings dialog.

use std::path::PathBuf;

use eframe::egui::{self, RichText};
use gw_core::vmdef::{Boot, GuestOs};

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
            ui.label(RichText::new(format!("ℹ  {text}")).small());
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
                dlg = dlg.add_filter(name, exts);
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
            Boot::Uefi { iso, secure_boot } => Self {
                uefi: true,
                iso: iso.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                secure_boot: *secure_boot,
                ..Default::default()
            },
        }
    }

    pub fn to_boot(&self) -> Boot {
        let opt = |s: &str| (!s.trim().is_empty()).then(|| PathBuf::from(s.trim()));
        if self.uefi {
            Boot::Uefi { iso: opt(&self.iso), secure_boot: self.secure_boot }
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
            ui.checkbox(&mut self.secure_boot, "Enable Secure Boot");
            ui.add_space(6.0);
            note(ui, "UEFI and Windows guests arrive in phase 2 of the VMM. You can create this VM now; Start unlocks when that lands.");
        } else {
            path_picker(ui, "Kernel (bzImage or vmlinux):", &mut self.kernel, None);
            path_picker(ui, "Initial ramdisk (optional):", &mut self.initrd, None);
            ui.label("Extra kernel parameters (optional):");
            ui.add(egui::TextEdit::singleline(&mut self.append).hint_text("root=/dev/vda rw").desired_width(f32::INFINITY));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_form_round_trips() {
        for b in [
            Boot::DirectKernel { kernel: "/k".into(), initrd: Some("/i".into()), append: "quiet".into() },
            Boot::DirectKernel { kernel: "/k".into(), initrd: None, append: String::new() },
            Boot::Uefi { iso: Some("/w.iso".into()), secure_boot: true },
            Boot::Uefi { iso: None, secure_boot: false },
        ] {
            assert_eq!(BootForm::from_boot(&b).to_boot(), b);
        }
    }

    #[test]
    fn memory_formatting() {
        assert_eq!(format_mib(512), "512 MB");
        assert_eq!(format_mib(2048), "2 GB");
        assert_eq!(format_mib(1536), "1.5 GB");
    }
}
