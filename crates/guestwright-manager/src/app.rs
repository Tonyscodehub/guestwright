//! Guestwright Manager main window, laid out like Hyper-V Manager:
//! navigation on the left, the VM list and details in the middle, and an
//! Actions pane on the right.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText};
use egui_extras::{Column, TableBuilder};
use gw_core::hostcheck::{self, Status};
use gw_core::library::{Broken, Entry, Library};

use crate::process::{self, format_uptime, RunState, VmProcess, EXIT_GUEST_RESET};
use crate::{console, display, forms, settings, wizard};
use gw_core::vmdef::Boot;

/// How long a clean shutdown may take before we suggest Turn Off.
const SHUTDOWN_PATIENCE: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Summary,
    Console,
    Log,
}

/// Console screen and VMM log for a VM; kept after it stops.
#[derive(Clone)]
struct Io {
    console: Arc<Mutex<vt100::Parser>>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Io {
    fn new() -> Self {
        Self { console: Arc::new(Mutex::new(process::new_console())), log: Arc::new(Mutex::new(vec![])) }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnView {
    Screen,
    Serial,
    Log,
}

enum Confirm {
    Delete(String),
    TurnOff(String),
    Quit,
}

pub struct App {
    lib: Library,
    vms: Vec<Entry>,
    broken: Vec<Broken>,
    selected: Option<String>,
    running: HashMap<String, VmProcess>,
    io: HashMap<String, Io>,
    wizard: Option<wizard::Wizard>,
    settings: Option<settings::Settings>,
    confirm: Option<Confirm>,
    /// Which window the confirmation belongs in (the one the action came from).
    confirm_in: egui::ViewportId,
    /// What each Connect window is showing.
    connect_view: HashMap<String, ConnView>,
    /// Guest screens, for VMs with a display.
    displays: HashMap<String, display::DisplayView>,
    host: Vec<hostcheck::Item>,
    host_ok: bool,
    show_host: bool,
    show_about: bool,
    show_actions: bool,
    tab: Tab,
    console_windows: BTreeSet<String>,
    message: Option<(String, bool)>,
    binary: PathBuf,
    hostname: String,
    quitting: bool,
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, lib: Library) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::light());
        // Labels shouldn't swallow clicks meant for table rows.
        cc.egui_ctx.global_style_mut(|s| s.interaction.selectable_labels = false);
        let host = hostcheck::run();
        // GUESTWRIGHT_ASSUME_KVM=1 lets the UI be exercised on machines without KVM.
        let host_ok = hostcheck::can_run_vms(&host) || std::env::var_os("GUESTWRIGHT_ASSUME_KVM").is_some();
        let mut app = Self {
            lib,
            vms: vec![],
            broken: vec![],
            selected: None,
            running: HashMap::new(),
            io: HashMap::new(),
            wizard: None,
            settings: None,
            confirm: None,
            confirm_in: egui::ViewportId::ROOT,
            connect_view: HashMap::new(),
            displays: HashMap::new(),
            host,
            host_ok,
            // First thing a new user needs to know if VMs can't run here.
            show_host: !host_ok,
            show_about: false,
            show_actions: true,
            tab: Tab::Summary,
            console_windows: BTreeSet::new(),
            message: None,
            binary: process::vmm_binary(),
            hostname: hostname(),
            quitting: false,
        };
        app.refresh();
        app.selected = app.vms.first().map(|e| e.def.id.clone());
        app
    }

    fn refresh(&mut self) {
        let (vms, broken) = self.lib.list();
        self.vms = vms;
        self.broken = broken;
        if let Some(sel) = &self.selected {
            if !self.vms.iter().any(|e| &e.def.id == sel) {
                self.selected = self.vms.first().map(|e| e.def.id.clone());
            }
        }
    }

    fn entry(&self, id: &str) -> Option<&Entry> {
        self.vms.iter().find(|e| e.def.id == id)
    }

    fn io(&mut self, id: &str) -> Io {
        self.io.entry(id.to_string()).or_insert_with(Io::new).clone()
    }

    fn state_text(&self, id: &str) -> (&'static str, Color32) {
        match self.running.get(id).map(|p| &p.state) {
            Some(RunState::Running) => ("Running", Color32::from_rgb(16, 124, 16)),
            Some(RunState::ShuttingDown { since }) if since.elapsed() > SHUTDOWN_PATIENCE => {
                ("Not responding – Turn Off?", Color32::from_rgb(200, 30, 30))
            }
            Some(RunState::ShuttingDown { .. }) => ("Shutting down", Color32::from_rgb(196, 120, 0)),
            Some(RunState::TurningOff) => ("Turning off", Color32::from_rgb(196, 120, 0)),
            None => ("Off", Color32::GRAY),
        }
    }

    // ---------- actions ----------

    fn start(&mut self, id: &str, ctx: &egui::Context) {
        self.start_inner(id, ctx, false);
    }

    /// `rebooting`: the guest restarted itself, so keep its previous output
    /// on screen (a panic message just before a reboot is the useful part).
    fn start_inner(&mut self, id: &str, ctx: &egui::Context, rebooting: bool) {
        if self.running.contains_key(id) {
            return;
        }
        let Some(entry) = self.entry(id).cloned() else { return };
        if !self.host_ok {
            self.message = Some(("This host can't run VMs yet – see Help ▸ Host Compatibility.".into(), true));
            self.show_host = true;
            return;
        }
        if let Some(why) = entry.def.start_blocker() {
            self.message = Some((format!("{} can't start: {why}.", entry.def.name), true));
            return;
        }
        // Re-resolve each time, in case it was installed or fixed meanwhile.
        self.binary = process::vmm_binary();
        let io = self.io(id);
        if rebooting {
            io.console
                .lock()
                .unwrap()
                .process(b"\r\n\x1b[33m---------- guest restarted ----------\x1b[0m\r\n");
        } else {
            *io.console.lock().unwrap() = process::new_console();
        }
        let wake = ctx.clone();
        if matches!(entry.def.boot, Boot::Uefi { .. }) {
            let (shm, sock) = process::runtime_paths(id);
            self.displays
                .entry(id.to_string())
                .or_insert_with(|| display::DisplayView::new(shm, sock))
                .reset();
        }
        match VmProcess::spawn(&self.binary, &entry.dir, id, io.console, io.log, move || wake.request_repaint()) {
            Ok(p) => {
                self.running.insert(id.to_string(), p);
                self.message = Some((format!("Started {}.", entry.def.name), false));
            }
            Err(e) => {
                let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
                    " – it isn't executable; run install.sh, or chmod +x it"
                } else if e.kind() == std::io::ErrorKind::NotFound {
                    " – it's missing; run install.sh"
                } else {
                    ""
                };
                self.message = Some((
                    format!("Couldn't start {}: {e} ({}){hint}", entry.def.name, self.binary.display()),
                    true,
                ));
            }
        }
    }

    fn shut_down(&mut self, id: &str) {
        if let Some(p) = self.running.get_mut(id) {
            p.shut_down();
        }
    }

    fn turn_off(&mut self, id: &str) {
        if let Some(p) = self.running.get_mut(id) {
            p.turn_off();
        }
    }

    fn reset(&mut self, id: &str, ctx: &egui::Context) {
        if let Some(mut p) = self.running.remove(id) {
            p.turn_off();
            let _ = p.poll_exit();
        }
        self.start(id, ctx);
    }

    fn open_settings(&mut self, id: &str) {
        if let Some(e) = self.entry(id) {
            self.settings = Some(settings::Settings::new(&e.dir, &e.def, self.running.contains_key(id)));
        }
    }

    /// UEFI VMs have a screen; direct-boot Linux VMs only a serial console.
    fn has_screen(&self, id: &str) -> bool {
        self.entry(id).is_some_and(|e| matches!(e.def.boot, Boot::Uefi { .. }))
    }

    /// What a Connect window shows: the user's choice, else the screen if
    /// there is one.
    fn view_for(&self, id: &str) -> ConnView {
        match self.connect_view.get(id) {
            Some(ConnView::Screen) if !self.has_screen(id) => ConnView::Serial,
            Some(v) => *v,
            None if self.has_screen(id) => ConnView::Screen,
            None => ConnView::Serial,
        }
    }

    fn connect(&mut self, id: &str) {
        self.console_windows.insert(id.to_string());
    }

    fn delete(&mut self, id: &str) {
        let Some(e) = self.entry(id).cloned() else { return };
        if self.running.contains_key(id) {
            self.message = Some(("Turn the VM off before deleting it.".into(), true));
            return;
        }
        match self.lib.delete(&e.dir) {
            Ok(()) => {
                self.io.remove(id);
                self.console_windows.remove(id);
                self.message = Some((format!("Deleted {}.", e.def.name), false));
            }
            Err(err) => self.message = Some((format!("Couldn't delete {}: {err}", e.def.name), true)),
        }
        self.refresh();
    }

    /// Reap exited VMs, restart ones whose guest rebooted, update CPU figures.
    fn poll(&mut self, ctx: &egui::Context) {
        let mut exited = vec![];
        for (id, p) in self.running.iter_mut() {
            p.sample_cpu();
            if let Some(status) = p.poll_exit() {
                exited.push((id.clone(), status));
            }
        }
        for (id, status) in exited {
            let was_stopping = matches!(
                self.running.get(&id).map(|p| &p.state),
                Some(RunState::ShuttingDown { .. } | RunState::TurningOff)
            );
            self.running.remove(&id);
            let name = self.entry(&id).map(|e| e.def.name.clone()).unwrap_or_default();
            if status.code() == Some(EXIT_GUEST_RESET) && !was_stopping && !self.quitting {
                self.message = Some((format!("{name} restarted."), false));
                self.start_inner(&id, ctx, true);
            } else if status.success() || was_stopping {
                self.message = Some((format!("{name} is off."), false));
            } else {
                let last = self
                    .io
                    .get(&id)
                    .and_then(|io| io.log.lock().unwrap().iter().rev().find(|l| l.contains("guestwright:")).cloned());
                self.message = Some((
                    match last {
                        Some(l) => format!("{name} stopped: {}", l.trim_start_matches("guestwright: ")),
                        None => format!("{name} stopped unexpectedly ({status})."),
                    },
                    true,
                ));
            }
        }
        if !self.running.is_empty() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    // ---------- UI pieces ----------

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let sel = self.selected.clone();
        let ctx = ui.ctx().clone();
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("New Virtual Machine…").clicked() {
                    self.wizard = Some(wizard::Wizard::new());
                }
                if ui.button("Refresh").clicked() {
                    self.refresh();
                }
                if ui.button("Open VM Library Folder").clicked() {
                    let _ = std::process::Command::new("xdg-open").arg(self.lib.root()).spawn();
                }
                ui.separator();
                if ui.button("Quit").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Action", |ui| {
                let on = sel.as_ref().is_some_and(|id| self.running.contains_key(id));
                let has = sel.is_some();
                if ui.add_enabled(has, egui::Button::new("Connect…")).clicked() {
                    self.connect(sel.as_ref().unwrap());
                }
                if ui.add_enabled(has, egui::Button::new("Settings…")).clicked() {
                    self.open_settings(sel.as_ref().unwrap());
                }
                ui.separator();
                if ui.add_enabled(has && !on, egui::Button::new("Start")).clicked() {
                    self.start(sel.as_ref().unwrap(), &ctx);
                }
                if ui.add_enabled(on, egui::Button::new("Shut Down")).clicked() {
                    self.shut_down(sel.as_ref().unwrap());
                }
                if ui.add_enabled(on, egui::Button::new("Turn Off…")).clicked() {
                    self.confirm = Some(Confirm::TurnOff(sel.clone().unwrap()));
                    self.confirm_in = egui::ViewportId::ROOT;
                }
                if ui.add_enabled(on, egui::Button::new("Reset")).clicked() {
                    self.reset(sel.as_ref().unwrap(), &ctx);
                }
                ui.separator();
                if ui.add_enabled(has && !on, egui::Button::new("Delete…")).clicked() {
                    self.confirm = Some(Confirm::Delete(sel.clone().unwrap()));
                    self.confirm_in = egui::ViewportId::ROOT;
                }
            });
            ui.menu_button("View", |ui| {
                ui.checkbox(&mut self.show_actions, "Actions pane");
                ui.separator();
                if ui.button("Light theme").clicked() {
                    ui.ctx().set_visuals(egui::Visuals::light());
                }
                if ui.button("Dark theme").clicked() {
                    ui.ctx().set_visuals(egui::Visuals::dark());
                }
            });
            ui.menu_button("Help", |ui| {
                if ui.button("Host Compatibility…").clicked() {
                    self.host = hostcheck::run();
                    self.host_ok = hostcheck::can_run_vms(&self.host);
                    self.show_host = true;
                }
                if ui.button("About Guestwright Manager").clicked() {
                    self.show_about = true;
                }
            });
        });
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let sel = self.selected.clone();
        let on = sel.as_ref().is_some_and(|id| self.running.contains_key(id));
        let has = sel.is_some();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if ui.button("➕ New").on_hover_text("New Virtual Machine").clicked() {
                self.wizard = Some(wizard::Wizard::new());
            }
            ui.separator();
            if ui.add_enabled(has, egui::Button::new("🖥 Connect")).clicked() {
                self.connect(sel.as_ref().unwrap());
            }
            if ui.add_enabled(has && !on, egui::Button::new("▶ Start")).clicked() {
                self.start(sel.as_ref().unwrap(), &ctx);
            }
            if ui.add_enabled(on, egui::Button::new("⏻ Shut Down")).clicked() {
                self.shut_down(sel.as_ref().unwrap());
            }
            if ui.add_enabled(on, egui::Button::new("⏹ Turn Off")).clicked() {
                self.confirm = Some(Confirm::TurnOff(sel.clone().unwrap()));
                self.confirm_in = egui::ViewportId::ROOT;
            }
            if ui.add_enabled(on, egui::Button::new("⟲ Reset")).clicked() {
                self.reset(sel.as_ref().unwrap(), &ctx);
            }
            ui.separator();
            if ui.add_enabled(has, egui::Button::new("⚙ Settings")).clicked() {
                self.open_settings(sel.as_ref().unwrap());
            }
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if self.host_ok {
                ui.label(RichText::new("● KVM ready").color(Color32::from_rgb(16, 124, 16)));
            } else if ui
                .link(RichText::new("● This host can't run VMs yet – click for details").color(ui.visuals().error_fg_color))
                .clicked()
            {
                self.show_host = true;
            }
            ui.separator();
            ui.label(format!("{} VMs, {} running", self.vms.len(), self.running.len()));
            if let Some((m, err)) = &self.message {
                ui.separator();
                let c = if *err { ui.visuals().error_fg_color } else { ui.visuals().text_color() };
                ui.label(RichText::new(m).color(c));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(self.lib.root().display().to_string()).weak().small());
            });
        });
    }

    fn nav(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        ui.label(RichText::new("🖧  Guestwright Manager").strong());
        ui.indent("hosts", |ui| {
            let _ = ui.selectable_label(true, format!("🖥  {}", self.hostname));
        });
        if !self.broken.is_empty() {
            ui.add_space(12.0);
            ui.label(RichText::new("Couldn't read").color(ui.visuals().warn_fg_color));
            for b in &self.broken {
                ui.label(RichText::new(b.dir.file_name().unwrap_or_default().to_string_lossy()).small())
                    .on_hover_text(&b.error);
            }
        }
    }

    fn actions(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let section = |ui: &mut egui::Ui, title: &str| {
            ui.add_space(6.0);
            egui::Frame::new().fill(ui.visuals().faint_bg_color).inner_margin(4.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).strong());
            });
        };
        let link = |ui: &mut egui::Ui, enabled: bool, text: &str| -> bool {
            ui.add_enabled(enabled, egui::Button::new(text).frame(false)).clicked()
        };
        section(ui, "Actions");
        section(ui, &self.hostname.clone());
        if link(ui, true, "➕  New Virtual Machine…") {
            self.wizard = Some(wizard::Wizard::new());
        }
        if link(ui, true, "✔  Host Compatibility…") {
            self.host = hostcheck::run();
            self.host_ok = hostcheck::can_run_vms(&self.host);
            self.show_host = true;
        }
        if link(ui, true, "⟳  Refresh") {
            self.refresh();
        }

        if let Some(id) = self.selected.clone() {
            let Some(name) = self.entry(&id).map(|e| e.def.name.clone()) else { return };
            let on = self.running.contains_key(&id);
            section(ui, &name);
            if link(ui, true, "🖥  Connect…") {
                self.connect(&id);
            }
            if link(ui, true, "⚙  Settings…") {
                self.open_settings(&id);
            }
            if link(ui, !on, "▶  Start") {
                self.start(&id, &ctx);
            }
            if link(ui, on, "⏻  Shut Down") {
                self.shut_down(&id);
            }
            if link(ui, on, "⏹  Turn Off…") {
                self.confirm = Some(Confirm::TurnOff(id.clone()));
                self.confirm_in = egui::ViewportId::ROOT;
            }
            if link(ui, on, "⟲  Reset") {
                self.reset(&id, &ctx);
            }
            if link(ui, !on, "🗑  Delete…") {
                self.confirm = Some(Confirm::Delete(id.clone()));
                self.confirm_in = egui::ViewportId::ROOT;
            }
        }
    }

    fn vm_table(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Virtual Machines").strong());
        ui.add_space(4.0);
        if self.vms.is_empty() {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No virtual machines yet.").weak());
                if ui.button("➕ New Virtual Machine…").clicked() {
                    self.wizard = Some(wizard::Wizard::new());
                }
            });
            return;
        }
        struct Row {
            id: String,
            name: String,
            os: &'static str,
            state: (&'static str, Color32),
            cpu: String,
            mem: String,
            up: String,
        }
        let rows: Vec<Row> = self
            .vms
            .iter()
            .map(|e| {
                let p = self.running.get(&e.def.id);
                Row {
                    id: e.def.id.clone(),
                    name: e.def.name.clone(),
                    os: e.def.guest_os.label(),
                    state: self.state_text(&e.def.id),
                    cpu: p.map(|p| format!("{:.0} %", p.cpu_percent)).unwrap_or_default(),
                    mem: p.map(|_| forms::format_mib(e.def.memory_mib)).unwrap_or_default(),
                    up: p.map(|p| format_uptime(p.uptime())).unwrap_or_default(),
                }
            })
            .collect();
        let mut clicked = None;
        let mut double = None;
        TableBuilder::new(ui)
            .striped(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(220.0).at_least(120.0).resizable(true))
            .column(Column::initial(110.0).resizable(true))
            .column(Column::initial(80.0).resizable(true))
            .column(Column::initial(120.0).resizable(true))
            .column(Column::initial(90.0).resizable(true))
            .column(Column::remainder())
            .header(22.0, |mut h| {
                for t in ["Name", "State", "CPU Usage", "Assigned Memory", "Uptime", "Guest OS"] {
                    h.col(|ui| {
                        ui.label(RichText::new(t).strong());
                    });
                }
            })
            .body(|mut body| {
                for Row { id, name, os, state: (state, colour), cpu, mem, up } in &rows {
                    body.row(24.0, |mut row| {
                        row.set_selected(self.selected.as_ref() == Some(id));
                        row.col(|ui| {
                            ui.label(format!("🖥  {name}"));
                        });
                        row.col(|ui| {
                            ui.label(RichText::new(*state).color(*colour));
                        });
                        row.col(|ui| {
                            ui.label(cpu);
                        });
                        row.col(|ui| {
                            ui.label(mem);
                        });
                        row.col(|ui| {
                            ui.label(up);
                        });
                        row.col(|ui| {
                            ui.label(*os);
                        });
                        let r = row.response();
                        if r.clicked() {
                            clicked = Some(id.clone());
                        }
                        if r.double_clicked() {
                            double = Some(id.clone());
                        }
                    });
                }
            });
        if let Some(id) = clicked {
            self.selected = Some(id);
        }
        if let Some(id) = double {
            self.connect(&id);
        }
    }

    fn details(&mut self, ui: &mut egui::Ui) {
        let Some(id) = self.selected.clone() else {
            ui.label(RichText::new("Select a virtual machine.").weak());
            return;
        };
        let Some(e) = self.entry(&id).cloned() else { return };
        ui.horizontal(|ui| {
            ui.label(RichText::new(&e.def.name).strong().size(15.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                for (t, label) in [(Tab::Log, "Log"), (Tab::Console, "Console"), (Tab::Summary, "Summary")] {
                    if ui.selectable_label(self.tab == t, label).clicked() {
                        self.tab = t;
                    }
                }
            });
        });
        ui.separator();
        match self.tab {
            Tab::Summary => self.summary(ui, &e),
            Tab::Console => {
                let live = self.running.contains_key(&id);
                self.console_view(ui, &id, live);
            }
            Tab::Log => self.log_view(ui, &id),
        }
    }

    fn log_view(&mut self, ui: &mut egui::Ui, id: &str) {
        let file = self.entry(id).map(|e| e.dir.join(crate::process::LOG_FILE));
        let io = self.io(id);
        let log = io.log.lock().unwrap();
        ui.horizontal(|ui| {
            if ui.button("📋 Copy log").on_hover_text("Copy the whole log to the clipboard").clicked() {
                ui.ctx().copy_text(log.join("\n"));
            }
            if let Some(f) = &file {
                if ui.button("📂 Open log file").on_hover_text(f.display().to_string()).clicked() {
                    let _ = std::process::Command::new("xdg-open").arg(f).spawn();
                }
                ui.label(RichText::new(f.display().to_string()).weak().size(11.0));
            }
        });
        ui.separator();
        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink(false).show(ui, |ui| {
            if log.is_empty() {
                ui.label(RichText::new("Nothing logged yet. Start the VM to see VMM and firmware messages here.").weak());
            }
            for l in log.iter() {
                ui.add(egui::Label::new(RichText::new(l).monospace().size(12.0)).selectable(true));
            }
        });
    }

    fn summary(&self, ui: &mut egui::Ui, e: &Entry) {
        let def = &e.def;
        let (state, colour) = self.state_text(&def.id);
        ui.columns(2, |cols| {
            egui::Grid::new("sum-l").num_columns(2).spacing([14.0, 5.0]).show(&mut cols[0], |ui| {
                let row = |ui: &mut egui::Ui, k: &str, v: RichText| {
                    ui.label(RichText::new(k).weak());
                    ui.label(v);
                    ui.end_row();
                };
                row(ui, "State:", RichText::new(state).color(colour));
                row(ui, "Guest OS:", def.guest_os.label().into());
                row(ui, "Processors:", def.cpus.to_string().into());
                row(ui, "Memory:", forms::format_mib(def.memory_mib).into());
                row(ui, "Boot:", def.boot.label().into());
            });
            egui::Grid::new("sum-r").num_columns(2).spacing([14.0, 5.0]).show(&mut cols[1], |ui| {
                let row = |ui: &mut egui::Ui, k: &str, v: RichText| {
                    ui.label(RichText::new(k).weak());
                    ui.label(v);
                    ui.end_row();
                };
                row(ui, "Disks:", def.disks.len().to_string().into());
                row(ui, "TPM:", if def.tpm { "Enabled" } else { "Off" }.into());
                row(ui, "Folder:", RichText::new(e.dir.display().to_string()).small());
                if let Some(p) = self.running.get(&def.id) {
                    row(ui, "Uptime:", format_uptime(p.uptime()).into());
                    row(ui, "Process:", format!("pid {}", p.pid()).into());
                }
            });
        });
        if let Some(why) = def.start_blocker() {
            ui.add_space(8.0);
            forms::note(ui, &format!("Can't start: {why}."));
        } else if let Some(limits) = def.limitations() {
            ui.add_space(8.0);
            forms::note(ui, limits);
        }
        if !def.notes.is_empty() {
            ui.add_space(8.0);
            ui.label(RichText::new("Notes").weak());
            ui.label(&def.notes);
        }
    }

    fn console_view(&mut self, ui: &mut egui::Ui, id: &str, live: bool) {
        let io = self.io(id);
        if !live && io.console.lock().unwrap().screen().contents().trim().is_empty() {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("The virtual machine is turned off.").weak());
                if ui.button("▶ Start").clicked() {
                    self.start(id, ui.ctx());
                }
            });
            return;
        }
        ui.label(
            RichText::new(if live {
                "Click the console to type. Ctrl+V pastes from the host clipboard. Scroll for history."
            } else {
                "Scroll to see the last session's output."
            })
            .weak()
            .small(),
        );
        let (typed, rect) = {
            let mut parser = io.console.lock().unwrap();
            console::show(ui, &mut parser, live)
        };
        if !typed.is_empty() {
            if let Some(p) = self.running.get_mut(id) {
                p.send(&typed);
            }
        }
        if !live {
            // Make "off" unmistakable: dim the last screen and say so over it.
            ui.painter().rect_filled(rect, 4.0, Color32::from_black_alpha(185));
            let card = egui::Rect::from_center_size(rect.center(), egui::vec2(300.0, 110.0));
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(card)
                    .layout(egui::Layout::top_down(egui::Align::Center)),
            );
            child.label(RichText::new("⏻").size(30.0).color(Color32::from_gray(220)));
            child.label(RichText::new("The virtual machine is turned off").size(16.0).strong().color(Color32::WHITE));
            child.add_space(6.0);
            if child.button("▶ Start").clicked() {
                self.start(id, ui.ctx());
            }
        }
    }

    /// Connect windows to show: (VM id, viewport id, title).
    pub fn connect_windows(&mut self) -> Vec<(String, egui::ViewportId, String)> {
        let ids: Vec<String> = self.console_windows.iter().cloned().collect();
        let mut out = vec![];
        for id in ids {
            let Some(name) = self.entry(&id).map(|e| e.def.name.clone()) else {
                self.console_windows.remove(&id);
                continue;
            };
            let vid = egui::ViewportId::from_hash_of(("console", &id));
            out.push((id, vid, format!("{name} on {} – Virtual Machine Connection", self.hostname)));
        }
        out
    }

    /// One Connect window's contents. It runs as its own (deferred) viewport,
    /// so it keeps drawing when the main window is hidden behind it: on
    /// Wayland a hidden window is barely redrawn, and a window drawn as part
    /// of it would crawl along with it.
    pub fn connect_window_ui(&mut self, ui: &mut egui::Ui, id: &str, vid: egui::ViewportId) {
        let id = id.to_string();
        let mut close = false;
            let ctx = ui.ctx().clone();
            if ctx.input(|i| i.viewport().close_requested()) {
                close = true;
            }
            let on = self.running.contains_key(&id);
            egui::Panel::top("conn-toolbar").show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui.add_enabled(!on, egui::Button::new("▶ Start")).clicked() {
                        self.start(&id, &ctx);
                    }
                    if ui.add_enabled(on, egui::Button::new("⏻ Shut Down")).clicked() {
                        self.shut_down(&id);
                    }
                    if ui.add_enabled(on, egui::Button::new("⏹ Turn Off")).clicked() {
                        self.confirm = Some(Confirm::TurnOff(id.clone()));
                        self.confirm_in = vid;
                    }
                    if ui.add_enabled(on, egui::Button::new("⟲ Reset")).clicked() {
                        self.reset(&id, &ctx);
                    }
                    ui.separator();
                    let has_screen = self.has_screen(&id);
                    let mut view = self.view_for(&id);
                    let before = view;
                    if has_screen {
                        ui.selectable_value(&mut view, ConnView::Screen, "🖥 Screen");
                    }
                    ui.selectable_value(&mut view, ConnView::Serial, "⌨ Serial console");
                    ui.selectable_value(&mut view, ConnView::Log, "📜 Log").on_hover_text("VMM and firmware messages");
                    // Only remember a view the user actually picked.
                    if view != before {
                        self.connect_view.insert(id.clone(), view);
                    }
                    ui.separator();
                    if view == ConnView::Screen {
                        if ui.add_enabled(on, egui::Button::new("Ctrl+Alt+Del")).clicked() {
                            if let Some(d) = self.displays.get_mut(&id) {
                                d.ctrl_alt_del();
                            }
                        }
                        if ui.add_enabled(on, egui::Button::new("⊞ Win")).on_hover_text("Press the Windows key").clicked() {
                            if let Some(d) = self.displays.get_mut(&id) {
                                d.windows_key();
                            }
                        }
                        if ui
                            .add_enabled(on, egui::Button::new("⌨ Type text…"))
                            .on_hover_text("Paste text from your desktop and have it typed into the VM")
                            .clicked()
                        {
                            if let Some(d) = self.displays.get_mut(&id) {
                                d.open_typer(ui.ctx());
                            }
                        }
                    } else if ui.add_enabled(on, egui::Button::new("Send reboot")).on_hover_text("Types `reboot` at the serial console").clicked() {
                        if let Some(p) = self.running.get_mut(&id) {
                            p.send(b"reboot\r");
                        }
                    }
                });
            });
            let view = self.view_for(&id);
            egui::Panel::bottom("conn-status").show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (s, c) = self.state_text(&id);
                    ui.label(RichText::new(format!("Status: {s}")).color(c));
                    if view == ConnView::Screen && on {
                        if let Some(d) = self.displays.get(&id) {
                            ui.separator();
                            ui.label(d.hint());
                        }
                    }
                });
            });
            egui::CentralPanel::default().show(ui, |ui| match view {
                ConnView::Log => self.log_view(ui, &id),
                ConnView::Serial => self.console_view(ui, &id, on),
                ConnView::Screen => {
                    if !on {
                        self.console_view(ui, &id, false);
                    } else if let Some(d) = self.displays.get_mut(&id) {
                        d.show(ui, true);
                        d.typer_window(ui.ctx());
                    }
                }
            });
            if self.confirm.is_some() && self.confirm_in == vid {
                self.confirm_dialog(&ctx);
            }
        if close {
            self.console_windows.remove(&id);
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        if let Some(w) = &mut self.wizard {
            match w.show(ctx, &self.lib) {
                wizard::Outcome::Open => {}
                wizard::Outcome::Cancelled => self.wizard = None,
                wizard::Outcome::Created(id) => {
                    self.wizard = None;
                    self.refresh();
                    let name = self.entry(&id).map(|e| e.def.name.clone()).unwrap_or_default();
                    self.selected = Some(id);
                    self.message = Some((format!("Created {name}."), false));
                }
            }
        }

        if let Some(s) = &mut self.settings {
            let lib = &self.lib;
            let id = s.id.clone();
            let taken = |name: &str| lib.list().0.iter().any(|e| e.def.id != id && e.def.name.eq_ignore_ascii_case(name.trim()));
            match s.show(ctx, taken) {
                settings::Outcome::Open => {}
                settings::Outcome::Saved => {
                    self.refresh();
                    self.message = Some(("Settings saved.".into(), false));
                }
                settings::Outcome::SavedAndClosed => {
                    self.settings = None;
                    self.refresh();
                    self.message = Some(("Settings saved.".into(), false));
                }
                settings::Outcome::Closed => {
                    self.settings = None;
                    self.refresh();
                }
            }
        }

        if self.show_host {
            let mut open = true;
            egui::Window::new("Host Compatibility")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_width(620.0)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    egui::Grid::new("host").num_columns(3).spacing([10.0, 6.0]).show(ui, |ui| {
                        for i in &self.host {
                            let (t, c) = match i.status {
                                Status::Ok => ("✔", Color32::from_rgb(16, 124, 16)),
                                Status::Warn => ("⚠", Color32::from_rgb(196, 120, 0)),
                                Status::Fail => ("✖", Color32::from_rgb(200, 30, 30)),
                            };
                            ui.label(RichText::new(t).color(c).strong());
                            ui.label(RichText::new(&i.what).strong());
                            ui.add(egui::Label::new(&i.detail).wrap());
                            ui.end_row();
                        }
                    });
                    ui.add_space(8.0);
                    ui.label(if self.host_ok {
                        RichText::new("This host can run Guestwright VMs.").strong()
                    } else {
                        RichText::new("Fix the ✖ items, then click Check Again.").color(ui.visuals().error_fg_color)
                    });
                    if ui.button("Check Again").clicked() {
                        self.host = hostcheck::run();
                        self.host_ok = hostcheck::can_run_vms(&self.host);
                    }
                });
            self.show_host &= open;
        }

        if self.show_about {
            let mut open = true;
            egui::Window::new("About Guestwright Manager")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(RichText::new("Guestwright Manager").size(18.0).strong());
                    ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
                    ui.add_space(6.0);
                    ui.label("A Rust hypervisor for Linux desktops, built on KVM.");
                    ui.label(RichText::new(format!("VMM: {}", self.binary.display())).weak().small());
                });
            self.show_about &= open;
        }

        if self.confirm.is_some() && self.confirm_in == egui::ViewportId::ROOT {
            self.confirm_dialog(ctx);
        }
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        if let Some(c) = &self.confirm {
            let (title, body, button) = match c {
                Confirm::Delete(id) => {
                    let e = self.entry(id);
                    let name = e.map(|e| e.def.name.clone()).unwrap_or_default();
                    let dir = e.map(|e| e.dir.display().to_string()).unwrap_or_default();
                    (
                        "Delete Virtual Machine".to_string(),
                        format!("Delete '{name}'?\n\nThis permanently removes its folder, including any disk images inside it:\n{dir}\n\nDisks stored outside that folder are kept."),
                        "Delete",
                    )
                }
                Confirm::TurnOff(id) => {
                    let name = self.entry(id).map(|e| e.def.name.clone()).unwrap_or_default();
                    (
                        "Turn Off".to_string(),
                        format!("Turn off '{name}'?\n\nThis is like pulling the plug: anything the guest hasn't saved is lost. Use Shut Down for a clean stop."),
                        "Turn Off",
                    )
                }
                Confirm::Quit => (
                    "Quit Guestwright Manager".to_string(),
                    format!("{} VM(s) are running. Quitting turns them off.", self.running.len()),
                    "Turn Off and Quit",
                ),
            };
            let mut choice = None;
            egui::Modal::new(egui::Id::unique("guestwright-confirm")).show(ctx, |ui| {
                ui.set_width(440.0);
                ui.label(RichText::new(title).size(16.0).strong());
                ui.add_space(6.0);
                ui.label(body);
                ui.add_space(10.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Cancel").clicked() {
                        choice = Some(false);
                    }
                    if ui.button(RichText::new(button).color(ui.visuals().error_fg_color)).clicked() {
                        choice = Some(true);
                    }
                });
            });
            match choice {
                Some(true) => match self.confirm.take().unwrap() {
                    Confirm::Delete(id) => self.delete(&id),
                    Confirm::TurnOff(id) => self.turn_off(&id),
                    Confirm::Quit => {
                        self.quitting = true;
                        for p in self.running.values_mut() {
                            p.turn_off();
                        }
                        self.running.clear();
                        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
                    }
                },
                Some(false) => self.confirm = None,
                None => {}
            }
        }
    }
}

impl App {
    pub fn root_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);

        // Don't silently kill running VMs on close.
        if ctx.input(|i| i.viewport().close_requested()) && !self.running.is_empty() && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm = Some(Confirm::Quit);
            self.confirm_in = egui::ViewportId::ROOT;
        }

        // Shortcuts.
        if self.wizard.is_none() && self.settings.is_none() && self.confirm.is_none() && ctx.memory(|m| m.focused().is_none()) {
            if let Some(id) = self.selected.clone() {
                if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.connect(&id);
                }
                if ctx.input(|i| i.key_pressed(egui::Key::Delete)) && !self.running.contains_key(&id) {
                    self.confirm = Some(Confirm::Delete(id));
                    self.confirm_in = egui::ViewportId::ROOT;
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F5)) {
                self.refresh();
            }
        }

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(2.0);
            self.toolbar(ui);
            ui.add_space(2.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("nav").resizable(true).default_size(200.0).show(ui, |ui| self.nav(ui));
        if self.show_actions {
            egui::Panel::right("actions").resizable(true).default_size(230.0).show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.actions(ui));
            });
        }
        egui::CentralPanel::default().show(ui, |ui| {
            egui::Panel::bottom("details")
                .resizable(true)
                .default_size(380.0)
                .size_range(300.0..=900.0)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    self.details(ui);
                });
            egui::CentralPanel::default().show(ui, |ui| self.vm_table(ui));
        });

        self.dialogs(&ctx);
    }
}

/// The app as eframe sees it: the state is shared with the Connect windows,
/// which draw on their own schedule.
pub struct Shell {
    app: Arc<Mutex<App>>,
}

impl Shell {
    pub fn new(app: App) -> Self {
        Self { app: Arc::new(Mutex::new(app)) }
    }
}

impl eframe::App for Shell {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let windows = {
            let mut app = self.app.lock().unwrap();
            app.root_ui(ui);
            app.connect_windows()
        };
        for (id, vid, title) in windows {
            let app = self.app.clone();
            let builder = egui::ViewportBuilder::default().with_title(title).with_inner_size([960.0, 600.0]);
            ui.ctx().show_viewport_deferred(vid, builder, move |ui, _class| {
                app.lock().unwrap().connect_window_ui(ui, &id, vid);
            });
        }
    }

    /// Runs even while the main window is hidden, so VMs that reboot are
    /// still restarted and exits noticed.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.app.lock().unwrap().poll(ctx);
    }
}
