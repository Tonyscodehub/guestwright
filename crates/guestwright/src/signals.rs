//! Graceful shutdown from outside.
//!
//! * SIGTERM presses the VM's ACPI power button, so the guest shuts down
//!   cleanly (this is what Guestwright Manager's Shut Down sends). A second
//!   SIGTERM, or one while the guest has no ACPI driver listening, stops the
//!   VM outright.
//! * SIGINT and SIGHUP stop the VM.

use std::sync::{Arc, Mutex};

use gw_vmm::devices::pm::PowerManagement;
use gw_vmm::VmControl;

pub struct Blocked(libc::sigset_t);

pub fn block_termination() -> Blocked {
    // SAFETY: sigset manipulation on a local, then pthread_sigmask for this
    // thread (threads spawned later inherit it).
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        Blocked(set)
    }
}

pub fn spawn_handler(set: Blocked, pm: Arc<Mutex<PowerManagement>>, control: Arc<VmControl>) {
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut pressed = false;
            loop {
                let mut sig: libc::c_int = 0;
                // SAFETY: waits on the set we blocked; writes the signal number.
                if unsafe { libc::sigwait(&set.0, &mut sig) } != 0 {
                    continue;
                }
                match sig {
                    libc::SIGTERM if !pressed => {
                        pressed = true;
                        if pm.lock().unwrap().press_power_button() {
                            eprintln!("guestwright: power button pressed – waiting for the guest to shut down");
                        } else {
                            eprintln!("guestwright: the guest isn't listening for the power button (no ACPI driver yet); shut it down from inside, or Turn Off");
                        }
                    }
                    _ => {
                        eprintln!("guestwright: stopping the VM");
                        control.request_stop();
                    }
                }
            }
        })
        .expect("spawn signal thread");
}
