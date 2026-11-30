//! Control socket: the Manager sends keyboard, mouse and power-button
//! events here (see `gw_core::display::control`).

use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gw_core::display::control;
use gw_vmm::devices::pm::PowerManagement;
use gw_vmm::devices::ps2::I8042;

pub fn spawn(path: PathBuf, ps2: Arc<Mutex<I8042>>, pm: Arc<Mutex<PowerManagement>>) -> std::io::Result<()> {
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    log::info!("control socket at {}", path.display());
    std::thread::Builder::new().name("control".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let ps2 = ps2.clone();
            let pm = pm.clone();
            let _ = std::thread::Builder::new().name("control-conn".into()).spawn(move || {
                let mut buf = vec![];
                let mut chunk = [0u8; 4096];
                loop {
                    let n = match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    for (kind, payload) in control::drain(&mut buf) {
                        dispatch(kind, &payload, &ps2, &pm);
                    }
                }
            });
        }
    })?;
    Ok(())
}

fn dispatch(kind: u8, p: &[u8], ps2: &Mutex<I8042>, pm: &Mutex<PowerManagement>) {
    match kind {
        control::KEY => ps2.lock().unwrap().key(p),
        control::MOUSE if p.len() == 6 => {
            let dx = i16::from_le_bytes([p[0], p[1]]) as i32;
            let dy = i16::from_le_bytes([p[2], p[3]]) as i32;
            ps2.lock().unwrap().mouse(dx, dy, p[4] as i8 as i32, p[5]);
        }
        control::POWER_BUTTON if !pm.lock().unwrap().press_power_button() => {
            eprintln!("guestwright: the guest isn't listening for the power button yet");
        }
        _ => {}
    }
}
