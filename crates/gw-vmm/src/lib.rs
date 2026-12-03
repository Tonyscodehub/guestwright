//! Guestwright virtual machine monitor.
//!
//! A type-2 VMM on top of Linux KVM. KVM provides the CPU and memory
//! virtualisation (plus the in-kernel PIC, IOAPIC, LAPIC and PIT); everything
//! else – firmware handoff, device models, buses – lives here.

pub mod acpi;
pub mod devices;
pub mod layout;
pub mod smbios;
pub mod vcpu;
pub mod vm;
pub mod x86;

use std::sync::atomic::{AtomicBool, Ordering};

use vmm_sys_util::eventfd::EventFd;

pub use vm::{DiskConfig, ExitReason, Firmware, Vm, VmConfig};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("KVM: {0}")]
    Kvm(kvm_ioctls::Error),
    #[error("vCPU: {0}")]
    Vcpu(kvm_ioctls::Error),
    #[error("guest memory: {0}")]
    Memory(String),
    #[error("VM setup: {0}")]
    Setup(&'static str),
    #[error("kernel: {0}")]
    Kernel(String),
    #[error("{0}: {1}")]
    Io(&'static str, std::io::Error),
    #[error("device: {0}")]
    Device(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Shared run state: anything may ask the VM to stop or reset; the main
/// thread waits on `event`.
pub struct VmControl {
    event: EventFd,
    reset: AtomicBool,
    stop: AtomicBool,
}

impl VmControl {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            event: EventFd::new(0)?,
            reset: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        })
    }

    pub fn request_reset(&self) {
        self.reset.store(true, Ordering::SeqCst);
        let _ = self.event.write(1);
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.event.write(1);
    }

    pub fn reset_requested(&self) -> bool {
        self.reset.load(Ordering::SeqCst)
    }

    pub fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    pub fn should_exit(&self) -> bool {
        self.reset_requested() || self.stop_requested()
    }

    /// Block until something asks the VM to stop or reset.
    pub fn wait(&self) {
        while !self.should_exit() {
            let _ = self.event.read();
        }
    }
}
