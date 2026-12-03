//! VM Settings dialog: hardware list on the left, page on the right.

use std::path::{Path, PathBuf};

use eframe::egui::{self, RichText};
use gw_core::library::create_disk;
use gw_core::vmdef::{Disk, GuestOs, VmDef};

use crate::forms::{self, BootForm};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Firmware,
    Security,
    Memory,
    Processor,
    Disks,
    Name,
    AutoStart,
}

const HARDWARE: [(Page, &str); 5] = [
    (Page::Firmware, "🖴  Firmware / boot"),
    (Page::Security, "🔒  Security"),
    (Page::Memory, "▦  Memory"),
    (Page::Processor, "⚙  Processor"),
    (Page::Disks, "🖸  Hard drives"),
];

pub struct Settings {
    pub id: String,
    dir: PathBuf,
    original: VmDef,
    edit: VmDef,
    boot: BootForm,
    page: Page,
    new_disk_gib: u64,
    error: Option<String>,
    read_only: bool,
    /// Disk images created in this dialog but not yet saved into the VM.
    created: Vec<PathBuf>,
}

pub enum Outcome {
    Open,
    Closed,
    /// Apply: saved, dialog stays open.
    Saved,
    /// OK: saved and closed.
    SavedAndClosed,
}

impl Settings {
    pub fn new(dir: &Path, def: &VmDef, running: bool) -> Self {
        Self {
            id: def.id.clone(),
            dir: dir.to_path_buf(),
            original: def.clone(),
            edit: def.clone(),
            boot: BootForm::from_boot(&def.boot),
            page: Page::Memory,
            new_disk_gib: 20,
            error: None,
            read_only: running,
            created: vec![],
        }
    }

    fn current(&self) -> VmDef {
        VmDef { boot: self.boot.to_boot(), ..self.edit.clone() }
    }

    fn dirty(&self) -> bool {
        self.current() != self.original
    }

    fn save(&mut self, names_taken: impl Fn(&str) -> bool) -> bool {
        let def = self.current();
        if let Err(e) = def.validate() {
            self.error = Some(e.to_string());
            return false;
        }
        if !def.name.eq_ignore_ascii_case(&self.original.name) && names_taken(&def.name) {
            self.error = Some(format!("A VM called '{}' already exists.", def.name));
            return false;
        }
        match def.save(&self.dir) {
            Ok(()) => {
                self.original = def;
                self.error = None;
                self.created.clear();
                true
            }
            Err(e) => {
                self.error = Some(e.to_string());
                false
            }
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, names_taken: impl Fn(&str) -> bool) -> Outcome {
        let mut outcome = Outcome::Open;
        let mut open = true;
        let title = format!("Settings for {}", self.original.name);
        egui::Window::new(title)
            .id(egui::Id::unique("guestwright-vm-settings"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .fixed_size([760.0, 440.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                if self.read_only {
                    forms::note(ui, "This VM is running. Shut it down to change its settings.");
                    ui.add_space(6.0);
                }
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(200.0);
                        ui.label(RichText::new("Hardware").strong());
                        for (p, label) in HARDWARE {
                            if ui.selectable_label(self.page == p, label).clicked() {
                                self.page = p;
                            }
                        }
                        ui.add_space(8.0);
                        ui.label(RichText::new("Management").strong());
                        if ui.selectable_label(self.page == Page::Name, "✏  Name and notes").clicked() {
                            self.page = Page::Name;
                        }
                        if ui.selectable_label(self.page == Page::AutoStart, "⏵  Automatic start").clicked() {
                            self.page = Page::AutoStart;
                        }
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        ui.set_width(520.0);
                        ui.set_min_height(340.0);
                        ui.add_enabled_ui(!self.read_only, |ui| self.page_ui(ui));
                    });
                });
                ui.separator();
                ui.horizontal(|ui| {
                    if let Some(e) = &self.error {
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let can_save = !self.read_only && self.dirty();
                        if ui.add_enabled(can_save, egui::Button::new("Apply")).clicked() && self.save(&names_taken) {
                            outcome = Outcome::Saved;
                        }
                        if ui.button("Cancel").clicked() {
                            outcome = Outcome::Closed;
                        }
                        if ui.add(egui::Button::new("OK").min_size([70.0, 0.0].into())).clicked() {
                            if !can_save {
                                outcome = Outcome::Closed;
                            } else if self.save(&names_taken) {
                                outcome = Outcome::SavedAndClosed;
                            }
                        }
                    });
                });
            });
        if !open {
            outcome = Outcome::Closed;
        }
        if matches!(outcome, Outcome::Closed) {
            // Cancelled: don't leave new, never-attached disk images behind.
            for p in self.created.drain(..) {
                let _ = std::fs::remove_file(self.dir.join(p));
            }
        }
        outcome
    }

    fn page_ui(&mut self, ui: &mut egui::Ui) {
        match self.page {
            Page::Firmware => {
                forms::heading(ui, "Firmware and boot", "");
                self.boot.ui(ui);
            }
            Page::Security => {
                forms::heading(ui, "Security", "");
                ui.add_enabled_ui(self.boot.uefi, |ui| {
                    ui.checkbox(&mut self.boot.secure_boot, "Enable Secure Boot");
                });
                ui.checkbox(&mut self.edit.tpm, "Enable Trusted Platform Module (TPM 2.0)");
                if self.edit.guest_os == GuestOs::Windows11 && !self.edit.tpm {
                    ui.colored_label(ui.visuals().warn_fg_color, "Windows 11 requires a TPM.");
                }
                ui.add_space(6.0);
                forms::note(
                    ui,
                    "Secure Boot uses Microsoft's keys, so Windows and most Linux distributions start as normal. \
                     Switching it on or off resets the VM's UEFI settings (such as the boot order) the next time it starts.",
                );
                forms::note(ui, "The TPM is provided by swtpm on the host and its state is kept in the VM's folder.");
                ui.add_space(10.0);
                ui.checkbox(&mut self.edit.share_clipboard, "Share the clipboard");
                forms::note(
                    ui,
                    "Copy in one, paste in the other, both ways. Anything you copy on this computer – a password from \
                     your password manager, say – reaches the VM too; turn this off for a VM you don't trust with that. \
                     Takes effect when the VM next starts.",
                );
                ui.add_space(6.0);
                ui.checkbox(&mut self.edit.reach_host, "Reach services on this computer");
                forms::note(
                    ui,
                    "Off (recommended): the VM can reach the internet and your network, but on this computer only what \
                     Guestwright needs – your shared files, name lookups, and the Guest Tools' link. On: it can also reach \
                     anything here that only listens to this computer (a dev server, a database, an admin page), which \
                     usually trusts its visitors to be your own programs.",
                );
            }
            Page::Memory => {
                forms::heading(ui, "Memory", "");
                forms::memory(ui, &mut self.edit.memory_mib);
            }
            Page::Processor => {
                forms::heading(ui, "Processor", "");
                forms::processors(ui, &mut self.edit.cpus);
            }
            Page::Disks => self.disks_ui(ui),
            Page::AutoStart => {
                forms::heading(ui, "Automatic start", "");
                ui.checkbox(&mut self.edit.start_with_desktop, "Start this VM when I log in");
                ui.add_space(4.0);
                ui.label(
                    "It starts in the background, out of sight, so its apps open quickly and its \
                     list of apps stays up to date. You can also turn this on or off from the VM's \
                     right-click menu while it's running.",
                );
            }
            Page::Name => {
                forms::heading(ui, "Name and notes", "");
                ui.label("Name:");
                ui.add(egui::TextEdit::singleline(&mut self.edit.name).desired_width(f32::INFINITY));
                ui.add_space(8.0);
                ui.label("Guest operating system:");
                forms::os_picker(ui, &mut self.edit.guest_os);
                ui.add_space(8.0);
                ui.label("Notes:");
                ui.add(egui::TextEdit::multiline(&mut self.edit.notes).desired_rows(6).desired_width(f32::INFINITY));
            }
        }
    }

    fn disks_ui(&mut self, ui: &mut egui::Ui) {
        forms::heading(ui, "Hard drives", "Disks appear to Linux guests as /dev/vda, /dev/vdb… in this order.");
        let mut remove = None;
        let mut swap = None;
        let n = self.edit.disks.len();
        if n == 0 {
            ui.label(RichText::new("No disks attached.").weak());
        }
        egui::Grid::new("disks").num_columns(4).striped(true).spacing([10.0, 6.0]).show(ui, |ui| {
            for (i, d) in self.edit.disks.iter_mut().enumerate() {
                let full = VmDef::resolve(&self.dir, &d.path);
                let size = std::fs::metadata(&full).map(|m| m.len()).ok();
                let device = format!("vd{}", (b'a' + i as u8) as char);
                ui.label(RichText::new(device).monospace());
                ui.vertical(|ui| {
                    ui.label(d.path.display().to_string());
                    ui.label(
                        RichText::new(match size {
                            Some(s) => format!("{:.1} GB", s as f64 / (1u64 << 30) as f64),
                            None => "missing".into(),
                        })
                        .small()
                        .weak(),
                    );
                });
                ui.checkbox(&mut d.read_only, "Read-only");
                ui.horizontal(|ui| {
                    if ui.add_enabled(i > 0, egui::Button::new("⬆").small()).on_hover_text("Move up").clicked() {
                        swap = Some(i);
                    }
                    if ui.button("Remove").on_hover_text("Detach (the image file is kept)").clicked() {
                        remove = Some(i);
                    }
                });
                ui.end_row();
            }
        });
        if let Some(i) = swap {
            self.edit.disks.swap(i - 1, i);
        }
        if let Some(i) = remove {
            self.edit.disks.remove(i);
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.button("Add existing…").clicked() {
                if let Some(p) = rfd::FileDialog::new().pick_file() {
                    self.edit.disks.push(Disk { path: p, read_only: false });
                }
            }
            ui.separator();
            ui.add(egui::DragValue::new(&mut self.new_disk_gib).range(1..=4096).suffix(" GB"));
            if ui.button("Create new disk").clicked() {
                let name = (0..)
                    .map(|i| PathBuf::from(format!("disk{i}.img")))
                    .find(|p| !self.dir.join(p).exists())
                    .expect("some free name");
                match create_disk(&self.dir.join(&name), self.new_disk_gib) {
                    Ok(()) => {
                        self.created.push(name.clone());
                        self.edit.disks.push(Disk { path: name, read_only: false });
                    }
                    Err(e) => self.error = Some(format!("Couldn't create the disk: {e}")),
                }
            }
        });
    }
}
