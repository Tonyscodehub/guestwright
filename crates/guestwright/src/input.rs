//! Control socket: the Manager sends keyboard, mouse and power-button
//! events here (see `gw_core::display::control`).

use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gw_core::display::control;
use gw_vmm::devices::pm::PowerManagement;
use gw_vmm::devices::ps2::I8042;
use gw_vmm::devices::usb::tablet::SharedTablet;

use crate::agent::AgentHandle;
use crate::media::Media;

pub fn spawn(
    path: PathBuf,
    ps2: Arc<Mutex<I8042>>,
    tablet: Option<SharedTablet>,
    pm: Arc<Mutex<PowerManagement>>,
    agent: Option<AgentHandle>,
    media: Option<Media>,
    vm: Arc<gw_vmm::VmControl>,
) -> std::io::Result<()> {
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    log::info!("control socket at {}", path.display());
    std::thread::Builder::new().name("control".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };

            let ps2 = ps2.clone();
            let tablet = tablet.clone();
            let pm = pm.clone();
            let agent = agent.clone();
            let media = media.clone();
            let vm = vm.clone();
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
                        // The Manager wants to hear about the guest's windows
                        // on this connection.
                        if kind == control::WATCH {
                            if let (Some(a), Ok(w)) = (&agent, stream.try_clone()) {
                                let only = payload.get(..8).map(|b| u64::from_le_bytes(b.try_into().unwrap()));
                                a.watch(w, only);
                            }
                            continue;
                        }
                        if kind == control::RESET {
                            vm.request_reset();
                            continue;
                        }
                        dispatch(kind, &payload, &ps2, tablet.as_ref(), &pm, agent.as_ref(), media.as_ref());
                    }
                }
            });
        }
    })?;
    Ok(())
}

fn dispatch(
    kind: u8,
    p: &[u8],
    ps2: &Mutex<I8042>,
    tablet: Option<&SharedTablet>,
    pm: &Mutex<PowerManagement>,
    agent: Option<&AgentHandle>,
    media: Option<&Media>,
) {
    match kind {
        control::KEY => ps2.lock().unwrap().key(p),
        control::MOUSE if p.len() == 6 => {
            let dx = i16::from_le_bytes([p[0], p[1]]) as i32;
            let dy = i16::from_le_bytes([p[2], p[3]]) as i32;
            ps2.lock().unwrap().mouse(dx, dy, p[4] as i8 as i32, p[5]);
        }
        control::TABLET if p.len() == 6 => {
            if let Some(t) = tablet {
                let x = u16::from_le_bytes([p[0], p[1]]);
                let y = u16::from_le_bytes([p[2], p[3]]);
                t.lock().unwrap().update(x, y, p[4], p[5] as i8);
            }
        }
        control::LAUNCH_APP => {
            let mut parts = p.split(|b| *b == 0).map(|x| String::from_utf8_lossy(x).into_owned());
            if let (Some(a), Some(id)) = (agent, parts.next()) {
                a.launch(id, parts.collect());
            }
        }
        control::MEDIA if !p.is_empty() => {
            if let Some(m) = media {
                let path = String::from_utf8_lossy(&p[1..]).into_owned();
                m.change(p[0] as usize, (!path.is_empty()).then(|| path.into()));
            }
        }
        control::AGENT => {
            if let (Some(a), Some(m)) = (agent, gw_seamless::codec::from_bytes(p)) {
                a.forward(m);
            }
        }
        control::MAP_SHARE => {
            if let Some(a) = agent {
                a.map_share();
            }
        }
        control::LIST_APPS => {
            if let Some(a) = agent {
                a.list_apps();
            }
        }
        control::POWER_BUTTON if !pm.lock().unwrap().press_power_button() => {
            eprintln!("guestwright: the guest isn't listening for the power button yet");
        }
        _ => {}
    }
}
