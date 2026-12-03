//! DVD drives while the VM runs: the Manager swaps discs over the control
//! socket, the guest can eject its own, and both end up in
//! `<vm>/media.state` for the Manager's toolbar. A change to the VM's own
//! DVD drive is saved to its definition, so it's still there next start.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gw_core::vmdef::{Boot, VmDef};
use gw_vmm::devices::pci::ahci::Ahci;

pub const STATE_FILE: &str = "media.state";

#[derive(Clone)]
pub struct Media {
    sata: Arc<Mutex<Ahci>>,
    shared: Arc<Mutex<Shared>>,
}

struct Shared {
    dir: Option<PathBuf>,
    tools: Option<PathBuf>,
    /// (port, role, disc)
    drives: Vec<(usize, &'static str, Option<PathBuf>)>,
}

impl Shared {
    fn set(&mut self, port: usize, disc: Option<PathBuf>) {
        let Some(d) = self.drives.iter_mut().find(|d| d.0 == port) else { return };
        d.2 = disc.clone();
        let role = d.1;
        self.write();
        if role == "dvd" {
            if let Some(dir) = &self.dir {
                persist(dir, disc);
            }
        }
    }

    fn write(&self) {
        let Some(dir) = &self.dir else { return };
        let mut out = String::new();
        for (port, role, disc) in &self.drives {
            let p = disc.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            out.push_str(&format!("{port}\t{role}\t{p}\n"));
        }
        let tmp = dir.join(format!("{STATE_FILE}.tmp"));
        if std::fs::write(&tmp, out).is_ok() {
            let _ = std::fs::rename(tmp, dir.join(STATE_FILE));
        }
    }
}

/// Save the VM's DVD (not the Guest Tools disc) to its definition.
fn persist(dir: &Path, disc: Option<PathBuf>) {
    let Ok(mut def) = VmDef::load(dir) else { return };
    if let Boot::Uefi { iso, .. } = &mut def.boot {
        *iso = disc;
        if let Err(e) = def.save(dir) {
            log::warn!("couldn't save the DVD to the VM's settings: {e}");
        }
    }
}

impl Media {
    pub fn new(sata: Arc<Mutex<Ahci>>, dir: Option<PathBuf>, tools: Option<PathBuf>) -> Self {
        let drives = sata
            .lock()
            .unwrap()
            .dvd_drives()
            .into_iter()
            .map(|(port, disc)| {
                let role = if disc.is_some() && disc == tools { "tools" } else { "dvd" };
                (port, role, disc)
            })
            .collect();
        let shared = Arc::new(Mutex::new(Shared { dir, tools, drives }));
        shared.lock().unwrap().write();
        {
            let shared = shared.clone();
            sata.lock().unwrap().set_media_listener(Box::new(move |port, disc| {
                // Called with the controller locked; only touch our own state.
                shared.lock().unwrap().set(port, disc.map(Path::to_path_buf));
            }));
        }
        Self { sata, shared }
    }

    /// Insert `disc` into the drive on `port`, or eject with None.
    pub fn change(&self, port: usize, disc: Option<PathBuf>) {
        let r = self.sata.lock().unwrap().change_media(port, disc.as_deref());
        match r {
            Ok(()) => {
                let mut s = self.shared.lock().unwrap();
                // Inserting the Guest Tools disc makes that drive the tools drive again.
                let tools = s.tools.clone();
                if let Some(d) = s.drives.iter_mut().find(|d| d.0 == port) {
                    if disc.is_some() && disc == tools {
                        d.1 = "tools";
                    }
                }
                s.set(port, disc);
            }
            Err(e) => log::warn!("couldn't change the DVD on port {port}: {e}"),
        }
    }

    /// Remove the state file when the VM stops.
    pub fn finish(&self) {
        if let Some(dir) = &self.shared.lock().unwrap().dir {
            let _ = std::fs::remove_file(dir.join(STATE_FILE));
        }
    }
}
