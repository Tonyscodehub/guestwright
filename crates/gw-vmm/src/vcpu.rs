//! vCPU setup and run loop.

use std::sync::Arc;

use kvm_ioctls::{VcpuExit, VcpuFd};

use crate::devices::bus::Bus;
use crate::x86::{cpuid, regs};
use crate::{Error, Result, VmControl};

/// Exit counts between health reports, by (kind, address).
#[derive(Default)]
struct ExitStats {
    counts: std::collections::HashMap<(&'static str, u64), u64>,
    total: u64,
}

impl ExitStats {
    fn note(&mut self, kind: &'static str, addr: u64) {
        // Group MMIO by 4 KiB page so one device shows as one line.
        let addr = if kind.starts_with("mmio") { addr & !0xfff } else { addr };
        *self.counts.entry((kind, addr)).or_default() += 1;
        self.total += 1;
    }

    fn summary(&mut self) -> String {
        let mut v: Vec<_> = self.counts.drain().collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.1));
        let top: Vec<String> = v.iter().take(4).map(|((k, a), n)| format!("{k} {a:#x} ×{n}")).collect();
        let s = format!("{} exits{}{}", self.total, if top.is_empty() { "" } else { ": " }, top.join(", "));
        self.total = 0;
        s
    }
}

/// Signal used to kick vCPUs out of KVM_RUN for a health report.
pub fn kick_signal() -> libc::c_int {
    libc::SIGRTMIN()
}

/// Install a do-nothing handler so the kick interrupts KVM_RUN (EINTR)
/// instead of killing the process. Call once before starting vCPUs.
pub fn install_kick_handler() {
    extern "C" fn noop(_: libc::c_int) {}
    // SAFETY: installing a handler that does nothing.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = noop as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(kick_signal(), &sa, std::ptr::null_mut());
    }
}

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
    pub fn configure_firmware(&self, supported: &kvm_bindings::CpuId, count: u8, hyperv: bool) -> Result<()> {
        let mut c = supported.clone();
        cpuid::patch(&mut c, self.id, count);
        if hyperv {
            // SynIC (KVM's in-kernel synthetic interrupt controller) brings
            // the synthetic timers: Windows' clock tick then comes from the
            // host's timers inside KVM, with no exits to us, instead of the
            // emulated RTC.
            let cap = kvm_bindings::kvm_enable_cap { cap: kvm_bindings::KVM_CAP_HYPERV_SYNIC2, ..Default::default() };
            // GUESTWRIGHT_SYNIC=0 turns them off, in case of trouble.
            let wanted = std::env::var("GUESTWRIGHT_SYNIC").map_or(true, |v| v != "0");
            let synic = wanted && match self.fd.enable_cap(&cap) {
                Ok(()) => true,
                Err(e) => {
                    if self.id == 0 {
                        log::warn!("Hyper-V synthetic timers unavailable ({e}); Windows will use the RTC");
                    }
                    false
                }
            };
            if synic && self.id == 0 {
                log::info!("Hyper-V synthetic timers on (KVM SynIC)");
            }
            cpuid::add_hyperv(&mut c, synic);
        }
        self.fd.set_cpuid2(&c).map_err(Error::Vcpu)
    }

    /// One line on what this vCPU is doing: running or halted, where, and
    /// which devices it has been touching.
    fn report(&self, stats: &mut ExitStats) {
        let state = match self.fd.get_mp_state().map(|m| m.mp_state) {
            Ok(kvm_bindings::KVM_MP_STATE_RUNNABLE) => "running",
            Ok(kvm_bindings::KVM_MP_STATE_HALTED) => "halted (waiting for an interrupt)",
            Ok(kvm_bindings::KVM_MP_STATE_UNINITIALIZED) | Ok(kvm_bindings::KVM_MP_STATE_INIT_RECEIVED) => {
                "not started by the guest yet"
            }
            Ok(_) => "other",
            Err(_) => "unknown",
        };
        let rip = self.fd.get_regs().map(|r| r.rip).unwrap_or(0);
        let mode = self.fd.get_sregs().map(|s| {
            if s.efer & (1 << 10) != 0 {
                "64-bit"
            } else if s.cr0 & 1 != 0 {
                "protected"
            } else {
                "real"
            }
        });
        log::info!(
            "health: vcpu{} {state}, rip {rip:#x} ({}), {}",
            self.id,
            mode.unwrap_or("?"),
            stats.summary()
        );
    }

    /// Run until the VM is asked to stop or the guest shuts down.
    pub fn run(mut self) {
        let mut stats = ExitStats::default();
        while !self.control.should_exit() {
            match self.fd.run() {
                Ok(exit) => match exit {
                    VcpuExit::IoIn(port, data) => {
                        stats.note("io-in", port as u64);
                        if !self.io_bus.read(port as u64, data) {
                            data.fill(0xff);
                        }
                    }
                    VcpuExit::IoOut(port, data) => {
                        stats.note("io-out", port as u64);
                        // Port 0x80 is POST codes; everything unclaimed is ignored.
                        let _ = self.io_bus.write(port as u64, data);
                    }
                    VcpuExit::MmioRead(addr, data) => {
                        stats.note("mmio-read", addr);
                        if !self.mmio_bus.read(addr, data) {
                            log::trace!("vcpu{}: unclaimed MMIO read {addr:#x}", self.id);
                            data.fill(0xff);
                        }
                    }
                    VcpuExit::MmioWrite(addr, data) => {
                        stats.note("mmio-write", addr);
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
                // Kicked for a health report.
                Err(e) if e.errno() == libc::EINTR => self.report(&mut stats),
                Err(e) if e.errno() == libc::EAGAIN => {}
                Err(e) => {
                    log::error!("vcpu{}: KVM_RUN failed: {e}", self.id);
                    self.control.request_stop();
                }
            }
        }
    }
}
