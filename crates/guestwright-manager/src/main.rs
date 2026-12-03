//! Guestwright Manager: the desktop console for Guestwright VMs. The same
//! program is also the background service (`--session`) and each seamless
//! app window (`--window`).

mod app;
mod apps;
mod console;
mod media;
mod display;
mod keymap;
mod filetypes_ui;
mod forms;
mod process;
mod seamless;
mod settings;
mod session;
mod share;
mod window;
mod wizard;

use gw_core::library::{default_root, Library};

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    let flag = |name: &str| args.iter().position(|a| a == name);
    // As root through pkexec: change Samba's settings for file sharing.
    if args.get(1).map(String::as_str) == Some("--share-helper") {
        std::process::exit(share::helper_main(args.get(2).map(String::as_str)));
    }
    let root = args
        .iter()
        .skip_while(|a| *a != "--library")
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(default_root);
    // The background service (started at login).
    if flag("--session").is_some() {
        std::process::exit(session::main(root));
    }
    // One app window from a VM (started by the background service).
    if let Some(i) = flag("--window") {
        let Some(w) = window::Args::parse(&args[i + 1..]) else {
            eprintln!("guestwright-manager: --window <vm> <window id> [--title t] [--app-id a] [--size WxH]");
            std::process::exit(2);
        };
        return window::run(w);
    }
    // `--launch <vm-id> <app-key> [files]`: from a desktop launcher. The
    // background service carries it out (starting if need be).
    if let Some(i) = flag("--launch") {
        let files = args.get(i + 3..).unwrap_or(&[])
            .iter()
            .take_while(|a| !a.starts_with("--"))
            .map(|f| std::fs::canonicalize(f).unwrap_or_else(|_| std::path::PathBuf::from(f)))
            .collect();
        let (Some(vm), Some(key)) = (args.get(i + 1), args.get(i + 2)) else {
            eprintln!("guestwright-manager: --launch <vm-id> <app-key> [files…]");
            std::process::exit(2);
        };
        let req = apps::LaunchRequest { vm: vm.clone(), app_key: key.clone(), files };
        if apps::tell_session(&apps::encode_launch(&req)) {
            return Ok(());
        }
        eprintln!("guestwright-manager: couldn't reach the Guestwright background service");
        std::process::exit(1);
    }
    // What this Manager is to do: show a VM's screen (`--connect`), or
    // show it just until Windows is signed in to (`--sign-in`).
    let connect = flag("--connect").and_then(|i| args.get(i + 1)).cloned();
    let sign_in = flag("--sign-in").and_then(|i| args.get(i + 1)).cloned();
    // One Manager at a time: a second hands its request to the first.
    let line = match (&connect, &sign_in) {
        (_, Some(id)) => format!("signin {id}\n"),
        (Some(id), None) => format!("connect {id}\n"),
        _ => "show\n".to_string(),
    };
    if apps::send_to(&apps::manager_socket(), &line) {
        return Ok(());
    }
    // Make sure the background service is running (it gives the tray icon,
    // and looks after apps).
    std::thread::spawn(|| apps::tell_session("refresh\n"));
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
        Box::new(move |cc| {
            egui_extras::install_image_loaders(&cc.egui_ctx);
            let mut app = app::App::new(cc, lib);
            if let Some(id) = sign_in {
                app.sign_in_only(&id);
            } else if let Some(id) = connect {
                app.queue(apps::Request::Connect(id));
            }
            Ok(Box::new(app::Shell::new(app)))
        }),
    )
}
