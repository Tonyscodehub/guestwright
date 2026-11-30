//! Guestwright Manager: the desktop console for Guestwright VMs.

mod app;
mod console;
mod display;
mod keymap;
mod forms;
mod process;
mod settings;
mod wizard;

use gw_core::library::{default_root, Library};

fn main() -> eframe::Result {
    let root = std::env::args()
        .skip_while(|a| a != "--library")
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(default_root);
    let lib = match Library::open(&root) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("guestwright-manager: can't open VM library {}: {e}", root.display());
            std::process::exit(1);
        }
    };

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Guestwright Manager")
            .with_app_id("guestwright-manager")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([900.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Guestwright Manager",
        options,
        Box::new(|cc| Ok(Box::new(app::Shell::new(app::App::new(cc, lib))))),
    )
}
