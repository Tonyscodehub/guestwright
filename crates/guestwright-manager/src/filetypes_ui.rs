//! "File Types…": choose which Linux file types open in which Windows app
//! of a VM, and which of those a double-click should open.

use std::path::PathBuf;

use eframe::egui::{self, RichText};
use gw_core::apps::{self, GuestApp};
use gw_core::filetypes::{self, Assoc, COMMON, WINDOWS_CHOICE};

struct Row {
    ext: String,
    mime: String,
    desc: String,
    /// None: left to Linux.
    app: Option<String>,
    default: bool,
    common: bool,
}

pub struct FileTypesWindow {
    pub vm_id: String,
    vm_name: String,
    dir: PathBuf,
    apps: Vec<GuestApp>,
    rows: Vec<Row>,
    new_ext: String,
    pub open: bool,
    status: Option<(String, bool)>,
    changed: bool,
}

fn mime_for(ext: &str) -> String {
    filetypes::mime_for(ext)
}

impl FileTypesWindow {
    pub fn new(vm_id: &str, vm_name: &str, dir: &std::path::Path) -> Self {
        let mut apps = apps::load_reported(dir);
        apps.sort_by_key(|a| a.name.to_lowercase());
        let saved = filetypes::load(dir);
        let mut rows: Vec<Row> = COMMON
            .iter()
            .map(|(ext, desc, _)| Row {
                ext: ext.to_string(),
                mime: mime_for(ext),
                desc: desc.to_string(),
                app: None,
                default: false,
                common: true,
            })
            .collect();
        for a in saved {
            match rows.iter_mut().find(|r| r.ext == a.ext) {
                Some(r) => {
                    r.mime = a.mime;
                    r.app = Some(a.app);
                    r.default = a.default;
                }
                None => rows.push(Row {
                    desc: filetypes::describe(&a.ext),
                    ext: a.ext,
                    mime: a.mime,
                    app: Some(a.app),
                    default: a.default,
                    common: false,
                }),
            }
        }
        Self {
            vm_id: vm_id.into(),
            vm_name: vm_name.into(),
            dir: dir.into(),
            apps,
            rows,
            new_ext: String::new(),
            open: true,
            status: None,
            changed: false,
        }
    }

    fn app_label(&self, app: &Option<String>) -> String {
        match app.as_deref() {
            None => "— (Linux apps)".into(),
            Some(WINDOWS_CHOICE) => "Windows' choice".into(),
            Some(id) => self.apps.iter().find(|a| a.id == id).map(|a| a.name.clone()).unwrap_or_else(|| "(app no longer there)".into()),
        }
    }

    /// Fill in the obvious app for types not set yet.
    fn suggest(&mut self) {
        let mut n = 0;
        for r in self.rows.iter_mut().filter(|r| r.app.is_none()) {
            if let Some(id) = filetypes::suggest(&r.ext, &self.apps) {
                r.app = Some(id);
                r.default = true;
                n += 1;
            }
        }
        self.changed |= n > 0;
        self.status = Some(if n == 0 {
            ("No obvious matches among this VM's apps.".into(), false)
        } else {
            (format!("Suggested apps for {n} types. Check them, then Apply."), false)
        });
    }

    fn apply(&mut self) {
        let types: Vec<Assoc> = self
            .rows
            .iter()
            .filter_map(|r| {
                Some(Assoc { ext: r.ext.clone(), mime: r.mime.clone(), app: r.app.clone()?, default: r.default })
            })
            .collect();
        let r = filetypes::save(&self.dir, &types).and_then(|_| crate::apps::sync_launchers(&self.dir, &self.vm_id, &self.vm_name));
        self.status = Some(match r {
            Ok(()) => {
                self.changed = false;
                let defaults = types.iter().filter(|t| t.default).count();
                (
                    format!(
                        "Saved. {} types open in Windows; {defaults} of them on a double-click. The rest appear under Open With.",
                        types.len()
                    ),
                    false,
                )
            }
            Err(e) => (format!("Couldn't apply: {e}"), true),
        });
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        let mut open = self.open;
        let mut close = false;
        egui::Window::new(format!("File Types – {}", self.vm_name))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([640.0, 520.0])
            .show(ctx, |ui| {
                ui.label("Choose which Windows app opens each kind of file from your Linux desktop. Ticked types open on a double-click; the rest are offered under Open With.");
                if self.apps.is_empty() {
                    ui.label(
                        RichText::new("This VM hasn't listed its apps yet: start it with the Guest Tools installed, then open Apps… once. \"Windows' choice\" works meanwhile.")
                            .small()
                            .weak(),
                    );
                }
                if gw_core::fileshare::load().is_none() {
                    ui.label(
                        RichText::new("Windows can only open your files once File ▸ Share Files with VMs is set up.")
                            .small()
                            .color(ui.visuals().warn_fg_color),
                    );
                }
                ui.add_space(6.0);
                let mut options: Vec<Option<String>> = vec![None, Some(WINDOWS_CHOICE.to_string())];
                options.extend(self.apps.iter().map(|a| Some(a.id.clone())));
                let labels: Vec<String> = options.iter().map(|o| self.app_label(o)).collect();
                let mut remove: Option<usize> = None;
                egui::ScrollArea::vertical().max_height(ui.available_height() - 90.0).show(ui, |ui| {
                    egui::Grid::new("filetypes").striped(true).num_columns(5).spacing([12.0, 6.0]).show(ui, |ui| {
                        ui.label(RichText::new("Type").strong());
                        ui.label(RichText::new("Kind").strong());
                        ui.label(RichText::new("Opens in").strong());
                        ui.label(RichText::new("Double-click").strong());
                        ui.label("");
                        ui.end_row();
                        for (i, r) in self.rows.iter_mut().enumerate() {
                            ui.label(RichText::new(format!(".{}", r.ext)).monospace());
                            ui.label(&r.desc).on_hover_text(&r.mime);
                            let current = options.iter().position(|o| *o == r.app).unwrap_or(0);
                            let mut sel = current;
                            egui::ComboBox::from_id_salt(("ft", &r.ext))
                                .width(220.0)
                                .selected_text(labels[current].clone())
                                .show_ui(ui, |ui| {
                                    for (k, l) in labels.iter().enumerate() {
                                        ui.selectable_value(&mut sel, k, l);
                                    }
                                });
                            if sel != current {
                                r.app = options[sel].clone();
                                r.default = r.app.is_some();
                                self.changed = true;
                            }
                            if ui.add_enabled(r.app.is_some(), egui::Checkbox::without_text(&mut r.default)).changed() {
                                self.changed = true;
                            }
                            if !r.common {
                                if ui.small_button("✖").on_hover_text("Remove this type").clicked() {
                                    remove = Some(i);
                                }
                            } else {
                                ui.label("");
                            }
                            ui.end_row();
                        }
                    });
                });
                if let Some(i) = remove {
                    self.rows.remove(i);
                    self.changed = true;
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Add a type:");
                    let resp = ui.add(egui::TextEdit::singleline(&mut self.new_ext).hint_text(".vsdx").desired_width(90.0));
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("Add").clicked() || enter {
                        match filetypes::clean_ext(&self.new_ext) {
                            Some(ext) if self.rows.iter().any(|r| r.ext == ext) => {
                                self.status = Some((format!(".{ext} is already in the list."), true));
                            }
                            Some(ext) => {
                                self.rows.push(Row {
                                    mime: mime_for(&ext),
                                    desc: filetypes::describe(&ext),
                                    app: Some(WINDOWS_CHOICE.to_string()),
                                    default: true,
                                    common: false,
                                    ext,
                                });
                                self.new_ext.clear();
                                self.changed = true;
                            }
                            None => self.status = Some(("Type an extension, like .vsdx".into(), true)),
                        }
                    }
                });
                if let Some((text, err)) = &self.status {
                    if *err {
                        ui.colored_label(ui.visuals().error_fg_color, text.as_str());
                    } else {
                        ui.label(text.as_str());
                    }
                }
                ui.horizontal(|ui| {
                    if ui.button("Suggest Apps").on_hover_text("Pick the obvious app (Word for .docx, and so on) for types not set yet").clicked() {
                        self.suggest();
                    }
                    if ui.add_enabled(self.changed, egui::Button::new("Apply")).clicked() {
                        self.apply();
                    }
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                });
            });
        self.open = open && !close;
    }
}
