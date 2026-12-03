//! One app window from a Windows VM, as a window of its own on the Linux
//! desktop: `guestwright-manager --window <vm> <window id> …`, started by
//! the background service. It's the whole process, so it has nothing else
//! to show (on Wayland a process can't hide its main window), and it ends
//! when its guest window goes away.

use std::time::{Duration, Instant};

use eframe::egui;

use crate::display::DisplayView;
use crate::process;
use crate::seamless::{self, VmSeamless};

pub struct Args {
    pub vm: String,
    pub window: u64,
    pub title: String,
    pub app_id: String,
    pub size: Option<(u32, u32)>,
}

impl Args {
    /// From what follows `--window`.
    pub fn parse(args: &[String]) -> Option<Self> {
        let vm = args.first()?.clone();
        let window = u64::from_str_radix(args.get(1)?, 16).ok()?;
        let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
        let size = opt("--size").and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        });
        Some(Self {
            vm,
            window,
            title: opt("--title").unwrap_or_else(|| "Windows app".into()),
            app_id: opt("--app-id").unwrap_or_else(|| "guestwright".into()),
            size,
        })
    }
}

struct WindowApp {
    args: Args,
    disp: DisplayView,
    seamless: VmSeamless,
    title: String,
    started: Instant,
    /// When the VM's control socket last answered.
    connected_at: Instant,
}

pub fn run(args: Args) -> eframe::Result {
    // Points from pixels: the scale a window last saw (better than nothing;
    // the first frame puts it right).
    let ppp = crate::session::load_screen().map_or(1.0, |s| s.2);
    let size = args.size.map_or(egui::vec2(800.0, 600.0), |(w, h)| egui::vec2(w as f32, h as f32) / ppp);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(args.title.clone())
            .with_app_id(args.app_id.clone())
            .with_inner_size(size)
            .with_min_inner_size([120.0, 60.0]),
        ..Default::default()
    };
    let (shm, sock) = process::runtime_paths(&args.vm);
    let mut disp = DisplayView::new(shm, sock);
    disp.watch_only(args.window);
    let title = args.title.clone();
    eframe::run_native(
        &args.title.clone(),
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::light());
            Ok(Box::new(WindowApp {
                args,
                disp,
                seamless: VmSeamless::new(vec![]),
                title,
                started: Instant::now(),
                connected_at: Instant::now(),
            }))
        }),
    )
}

impl eframe::App for WindowApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Keep the screen size on record for starting VMs at login.
        let ppp = ctx.pixels_per_point();
        if let Some(m) = ctx.input(|i| i.viewport().monitor_size).filter(|m| m.x >= 640.0 && m.y >= 480.0) {
            crate::session::save_screen((m.x * ppp).round() as u32, (m.y * ppp).round() as u32, ppp);
        }
        if self.disp.ensure_connected() {
            self.connected_at = Instant::now();
        } else if self.connected_at.elapsed() > Duration::from_secs(3) {
            eprintln!("window {:x}: the VM has gone", self.args.window);
            std::process::exit(0);
        }
        let id = self.args.window;
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            seamless::window_ui(ui, &mut self.disp, &mut self.seamless, id);
        });
        let s = &self.seamless;
        match s.window(id) {
            Some(g) => {
                let title = s.title_for(g);
                if title != self.title {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
                    self.title = title;
                }
            }
            // Gone from the guest (closed), or the Guest Tools went (signed
            // out): this window's done. Wait for the first list, though.
            None if s.list_seq > 0 || !s.agent_up && self.started.elapsed() > Duration::from_secs(10) => {
                eprintln!("window {:x}: gone from the guest, closing (agent up: {}, lists: {})", self.args.window, s.agent_up, s.list_seq);
                std::process::exit(0);
            }
            None => {}
        }
        ctx.request_repaint_after(Duration::from_millis(33));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments() {
        let a: Vec<String> = ["win11", "1a2b", "--title", "Untitled – Notepad", "--app-id", "guestwright-win11-3", "--size", "800x600"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let p = Args::parse(&a).unwrap();
        assert_eq!((p.vm.as_str(), p.window, p.title.as_str()), ("win11", 0x1a2b, "Untitled – Notepad"));
        assert_eq!(p.app_id, "guestwright-win11-3");
        assert_eq!(p.size, Some((800, 600)));
        assert!(Args::parse(&a[..1]).is_none());
    }
}
