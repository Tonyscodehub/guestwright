//! vCPU setup and run loop.

use std::sync::Arc;

use kvm_ioctls::{VcpuExit, VcpuFd};

use crate::devices::bus::Bus;
use crate::x86::{cpuid, regs};
use crate::{Error, Result, VmControl};

pub struct Vcpu {
    pub id: u8,
    fd: VcpuFd,
    io_bus: Bus,
    mmio_bus: Bus,
    control: Arc<VmControl>,
}

impl Vcpu {
    pub fn new(id: u8, fd: VcpuFd, io_bus: Bus, mmio_bus: Bus, control: Arc<VmControl>) -> Self {
        Self {
            id,
            fd,
            io_bus,
            mmio_bus,
            control,
        }
    }

    /// Program CPUID, MSRs, FPU, LAPIC and (for every vCPU) the long-mode
    /// boot state. Application processors are then parked by KVM until the
    /// BSP sends INIT/SIPI, which resets them properly.
    pub fn configure(&self, supported: &kvm_bindings::CpuId, count: u8, entry: u64) -> Result<()> {
        let mut c = supported.clone();
        cpuid::patch(&mut c, self.id, count);
        self.fd.set_cpuid2(&c).map_err(Error::Vcpu)?;
        regs::setup_msrs(&self.fd)?;
        regs::setup_regs(&self.fd, entry)?;
        regs::setup_fpu(&self.fd)?;
        regs::setup_sregs(&self.fd)?;
        regs::setup_lapic(&self.fd)?;
        Ok(())
    }

    /// For firmware boot: CPUID only. KVM creates vCPUs in the x86 reset
    /// state (CS:IP = F000:FFF0, executing from the top of flash), and APs
    /// wait for INIT/SIPI from the firmware.
    pub fn configure_firmware(&self, supported: &kvm_bindings::CpuId, count: u8) -> Result<()> {
        let mut c = supported.clone();
        cpuid::patch(&mut c, self.id, count);
        self.fd.set_cpuid2(&c).map_err(Error::Vcpu)
    }

    /// Run until the VM is asked to stop or the guest shuts down.
    pub fn run(mut self) {
        while !self.control.should_exit() {
            match self.fd.run() {
                Ok(exit) => match exit {
                    VcpuExit::IoIn(port, data) => {
                        if !self.io_bus.read(port as u64, data) {
                            data.fill(0xff);
                        }
                    }
                    VcpuExit::IoOut(port, data) => {
                        // Port 0x80 is POST codes; everything unclaimed is ignored.
                        let _ = self.io_bus.write(port as u64, data);
                    }
                    VcpuExit::MmioRead(addr, data) => {
                        if !self.mmio_bus.read(addr, data) {
                            log::trace!("vcpu{}: unclaimed MMIO read {addr:#x}", self.id);
                            data.fill(0xff);
                        }
                    }
                    VcpuExit::MmioWrite(addr, data) => {
                        if !self.mmio_bus.write(addr, data) {
                            log::trace!("vcpu{}: unclaimed MMIO write {addr:#x}", self.id);
                        }
                    }
                    VcpuExit::Hlt => {
                        // With the in-kernel LAPIC, HLT only exits if every
                        // interrupt source is masked: treat it as power-off.
                        log::info!("vcpu{} halted with interrupts off", self.id);
                        self.control.request_stop();
                    }
                    VcpuExit::Shutdown => {
                        log::info!("vcpu{}: triple fault / shutdown", self.id);
                        self.control.request_reset();
                    }
                    VcpuExit::SystemEvent(kind, _) => {
                        log::info!("vcpu{}: system event {kind}", self.id);
                        self.control.request_reset();
                    }
                    VcpuExit::FailEntry(reason, cpu) => {
                        log::error!("vcpu{}: entry failed, reason {reason:#x} on cpu {cpu}", self.id);
                        self.control.request_stop();
                    }
                    VcpuExit::InternalError => {
                        log::error!("vcpu{}: KVM internal error", self.id);
                        self.control.request_stop();
                    }
                    other => {
                        log::debug!("vcpu{}: unhandled exit {other:?}", self.id);
                    }
                },
                Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => {}
                Err(e) => {
                    log::error!("vcpu{}: KVM_RUN failed: {e}", self.id);
                    self.control.request_stop();
                }
            }
        }
    }
}
