//! New Virtual Machine wizard.

use std::path::PathBuf;

use eframe::egui::{self, RichText};
use gw_core::library::Library;
use gw_core::vmdef::{Disk, GuestOs, VmDef};

use crate::forms::{self, BootForm};

const PAGES: [&str; 6] = [
    "Name and guest OS",
    "Processors",
    "Memory",
    "Boot and installation",
    "Virtual hard disk",
    "Summary",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiskChoice {
    New,
    Existing,
    None,
}

pub struct Wizard {
    page: usize,
    pub name: String,
    pub os: GuestOs,
    pub cpus: u8,
    pub memory_mib: u64,
    pub boot: BootForm,
    pub disk: DiskChoice,
    pub disk_gib: u64,
    pub existing_disk: String,
    pub error: Option<String>,
}

pub enum Outcome {
    Open,
    Cancelled,
    Created(String),
}

impl Wizard {
    pub fn new() -> Self {
        let os = GuestOs::Linux;
        let (cpus, memory_mib, disk_gib) = os.defaults();
        Self {
            page: 0,
            name: "New Virtual Machine".into(),
            os,
            cpus,
            memory_mib,
            boot: BootForm::for_os(os),
            disk: DiskChoice::None,
            disk_gib,
            existing_disk: String::new(),
            error: None,
        }
    }

    fn apply_os_defaults(&mut self) {
        let (cpus, mem, disk) = self.os.defaults();
        self.cpus = cpus;
        self.memory_mib = mem;
        self.disk_gib = disk;
        self.boot = BootForm::for_os(self.os);
        // Linux direct boot with the host's kernel needs no disk to get going;
        // Windows always needs one.
        self.disk = if self.os.is_windows() { DiskChoice::New } else { DiskChoice::None };
    }

    pub fn build(&self) -> (VmDef, Option<u64>) {
        let mut disks = vec![];
        if self.disk == DiskChoice::Existing && !self.existing_disk.trim().is_empty() {
            disks.push(Disk { path: PathBuf::from(self.existing_disk.trim()), read_only: false });
        }
        let def = VmDef {
            name: self.name.trim().to_string(),
            id: String::new(),
            guest_os: self.os,
            cpus: self.cpus,
            memory_mib: self.memory_mib,
            boot: self.boot.to_boot(),
            disks,
            tpm: self.os == GuestOs::Windows11,
            notes: String::new(),
            created: 0,
            start_with_desktop: false,
            reach_host: false,
            share_clipboard: true,
        };
        let new_disk = (self.disk == DiskChoice::New).then_some(self.disk_gib);
        (def, new_disk)
    }

    /// Check the current page before moving on.
    fn page_error(&self, lib: &Library) -> Option<String> {
        match self.page {
            0 if self.name.trim().is_empty() => Some("Give the VM a name.".into()),
            0 if lib.name_taken(&self.name, None) => Some(format!("A VM called '{}' already exists.", self.name.trim())),
            3 if !self.boot.uefi && self.boot.kernel.trim().is_empty() => Some("Choose a kernel to boot.".into()),
            3 if !self.boot.uefi => forms::file_problem(&self.boot.kernel)
                .or_else(|| forms::file_problem(&self.boot.initrd)),
            4 if self.disk == DiskChoice::Existing && !PathBuf::from(self.existing_disk.trim()).is_file() => {
                Some("That disk image doesn't exist.".into())
            }
            4 if self.disk == DiskChoice::New && self.disk_gib == 0 => Some("The disk needs a size.".into()),
            _ => None,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, lib: &Library) -> Outcome {
        let mut outcome = Outcome::Open;
        let mut open = true;
        egui::Window::new("New Virtual Machine Wizard")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .fixed_size([720.0, 430.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.horizontal_top(|ui| {
                    // Page list, Hyper-V style.
                    ui.vertical(|ui| {
                        ui.set_width(180.0);
                        ui.add_space(4.0);
                        for (i, p) in PAGES.iter().enumerate() {
                            let text = if i == self.page { RichText::new(*p).strong() } else { RichText::new(*p).weak() };
                            if ui.selectable_label(i == self.page, text).clicked() && i < self.page {
                                self.page = i;
                                self.error = None;
                            }
                        }
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        ui.set_width(500.0);
                        ui.set_min_height(360.0);
                        self.page_ui(ui);
                    });
                });
                ui.separator();
                ui.horizontal(|ui| {
                    if let Some(e) = &self.error {
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            outcome = Outcome::Cancelled;
                        }
                        let last = self.page == PAGES.len() - 1;
                        if ui.add(egui::Button::new(if last { "Finish" } else { "Next >" }).min_size([80.0, 0.0].into())).clicked() {
                            if let Some(e) = self.page_error(lib) {
                                self.error = Some(e);
                            } else if last {
                                let (def, disk) = self.build();
                                match lib.create(def, disk) {
                                    Ok(entry) => outcome = Outcome::Created(entry.def.id),
                                    Err(e) => self.error = Some(e.to_string()),
                                }
                            } else {
                                self.page += 1;
                                self.error = None;
                            }
                        }
                        if ui.add_enabled(self.page > 0, egui::Button::new("< Previous")).clicked() {
                            self.page -= 1;
                            self.error = None;
                        }
                    });
                });
            });
        if !open {
            outcome = Outcome::Cancelled;
        }
        outcome
    }

    fn page_ui(&mut self, ui: &mut egui::Ui) {
        match self.page {
            0 => {
                forms::heading(ui, "Specify name and guest OS", "Choose a name you'll recognise in the VM list, and the operating system you'll install.");
                ui.label("Name:");
                ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(f32::INFINITY));
                ui.add_space(10.0);
                ui.label("Guest operating system:");
                if forms::os_picker(ui, &mut self.os) {
                    self.apply_os_defaults();
                }
                ui.add_space(10.0);
                if self.os.is_windows() {
                    forms::note(ui, "Windows VMs get UEFI firmware with Secure Boot, a SATA disk and DVD, a network card, and a USB tablet, all with drivers built into Windows, and (for Windows 11) a TPM 2.0.");
                }
            }
            1 => {
                forms::heading(ui, "Assign processors", "Virtual processors are shared with the host; you can change this later.");
                forms::processors(ui, &mut self.cpus);
            }
            2 => {
                forms::heading(ui, "Assign memory", "Memory is reserved for the VM while it runs.");
                forms::memory(ui, &mut self.memory_mib);
            }
            3 => {
                forms::heading(ui, "Boot and installation", "How the VM starts.");
                self.boot.ui(ui);
            }
            4 => {
                forms::heading(ui, "Connect virtual hard disk", "Disks are raw images; new ones are sparse, so they only take space as the guest writes to them.");
                ui.radio_value(&mut self.disk, DiskChoice::New, "Create a virtual hard disk");
                ui.add_enabled_ui(self.disk == DiskChoice::New, |ui| {
                    ui.indent("new", |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Size:");
                            ui.add(egui::DragValue::new(&mut self.disk_gib).range(1..=4096).suffix(" GB"));
                        });
                    });
                });
                ui.radio_value(&mut self.disk, DiskChoice::Existing, "Use an existing disk image");
                ui.add_enabled_ui(self.disk == DiskChoice::Existing, |ui| {
                    ui.indent("existing", |ui| {
                        forms::path_picker(ui, "Image file:", &mut self.existing_disk, Some(("Disk images", &["img", "raw", "ext4"])));
                    });
                });
                ui.radio_value(&mut self.disk, DiskChoice::None, "Attach a disk later");
            }
            _ => {
                forms::heading(ui, "Completing the New Virtual Machine Wizard", "You've chosen:");
                let (def, disk) = self.build();
                egui::Grid::new("summary").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                    let row = |ui: &mut egui::Ui, k: &str, v: String| {
                        ui.label(RichText::new(k).weak());
                        ui.label(v);
                        ui.end_row();
                    };
                    row(ui, "Name", def.name.clone());
                    row(ui, "Guest OS", def.guest_os.label().into());
                    row(ui, "Processors", def.cpus.to_string());
                    row(ui, "Memory", forms::format_mib(def.memory_mib));
                    row(ui, "Boot", def.boot.label().into());
                    row(ui, "TPM", if def.tpm { "Enabled".into() } else { "Off".into() });
                    row(
                        ui,
                        "Hard disk",
                        match (self.disk, disk) {
                            (DiskChoice::New, Some(g)) => format!("New, {g} GB (sparse)"),
                            (DiskChoice::Existing, _) => self.existing_disk.clone(),
                            _ => "None".into(),
                        },
                    );
                });
                ui.add_space(10.0);
                ui.label(RichText::new("Click Finish to create the VM.").weak());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_11_gets_tpm_uefi_and_a_disk() {
        let mut w = Wizard::new();
        w.os = GuestOs::Windows11;
        w.apply_os_defaults();
        let (def, disk) = w.build();
        assert!(def.tpm);
        assert!(matches!(def.boot, gw_core::vmdef::Boot::Uefi { secure_boot: true, .. }));
        assert_eq!(disk, Some(80));
        assert_eq!((def.cpus, def.memory_mib), (4, 8192));
    }

    #[test]
    fn wizard_creates_a_vm_in_the_library() {
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open(root.path()).unwrap();
        let kernel = root.path().join("vmlinuz");
        std::fs::write(&kernel, b"k").unwrap();
        let mut w = Wizard::new();
        w.name = "Test box".into();
        w.boot.uefi = false;
        w.boot.kernel = kernel.display().to_string();
        w.disk = DiskChoice::New;
        w.disk_gib = 1;
        for page in 0..PAGES.len() {
            w.page = page;
            assert_eq!(w.page_error(&lib), None, "page {page}");
        }
        let (def, disk) = w.build();
        let e = lib.create(def, disk).unwrap();
        assert!(e.dir.join("disk0.img").exists());
        w.page = 0;
        assert!(w.page_error(&lib).is_some(), "name now taken");
    }
}
