//! vCPU setup and run loop.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use kvm_bindings::kvm_run;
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
        let addr = if kind.starts_with("mmio") {
            addr & !0xfff
        } else {
            addr
        };
        *self.counts.entry((kind, addr)).or_default() += 1;
        self.total += 1;
    }

    fn summary(&mut self) -> String {
        let mut v: Vec<_> = self.counts.drain().collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.1));
        let top: Vec<String> = v
            .iter()
            .take(4)
            .map(|((k, a), n)| format!("{k} {a:#x} ×{n}"))
            .collect();
        let s = format!(
            "{} exits{}{}",
            self.total,
            if top.is_empty() { "" } else { ": " },
            top.join(", ")
        );
        self.total = 0;
        s
    }
}

/// Signal used to kick vCPUs out of KVM_RUN for a health report.
pub fn kick_signal() -> libc::c_int {
    libc::SIGRTMIN()
}

thread_local! {
    /// This thread's vCPU run structure, so the kick handler can make KVM_RUN
    /// return at once even if the signal lands just before it's entered.
    static RUN: Cell<*mut kvm_run> = const { Cell::new(std::ptr::null_mut()) };
    /// Was this thread's vCPU in System Management Mode at its last exit?
    static IN_SMM: Cell<bool> = const { Cell::new(false) };
}

/// Is the vCPU whose exit is being handled on this thread in SMM? (For the
/// flash chip, which only takes writes from SMM once Secure Boot is on.)
pub fn in_smm() -> bool {
    IN_SMM.with(|c| c.get())
}

/// Install the kick handler: it sets `immediate_exit`, so KVM_RUN returns
/// EINTR whether the signal arrives inside it or just before. Call once
/// before starting vCPUs.
pub fn install_kick_handler() {
    extern "C" fn kick(_: libc::c_int) {
        let p = RUN.with(|c| c.get());
        if !p.is_null() {
            // SAFETY: the run structure is mapped for the life of the vCPU
            // thread; a byte store is async-signal-safe.
            unsafe { std::ptr::write_volatile(&mut (*p).immediate_exit, 1) };
        }
    }
    // SAFETY: installing a handler that only stores a byte.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = kick as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(kick_signal(), &sa, std::ptr::null_mut());
    }
}

/// Requests for a vCPU thread, delivered with a kick.
#[derive(Default)]
pub struct VcpuSignals {
    /// Inject an SMI before re-entering the guest.
    pub smi: AtomicBool,
    /// Log a health line.
    pub report: AtomicBool,
    /// From the last health line: exits in the interval, and the state
    /// (see `STATE_*`).
    pub last_exits: std::sync::atomic::AtomicU64,
    pub last_state: std::sync::atomic::AtomicU8,
}

pub const STATE_UNKNOWN: u8 = 0;
pub const STATE_RUNNING: u8 = 1;
pub const STATE_HALTED: u8 = 2;
/// Waiting to be started (after INIT, before SIPI).
pub const STATE_WAITING: u8 = 3;

impl VcpuSet {
    /// The boot has hung on a CPU that never started: one waits for a
    /// SIPI, the first is busy (spinning, waiting for it), and nothing at
    /// all is reaching us. (A SIPI KVM threw away while the CPU was in SMM.)
    pub fn stuck_on_a_cpu(&self) -> bool {
        let states: Vec<u8> = self
            .signals
            .iter()
            .map(|s| s.last_state.load(Ordering::SeqCst))
            .collect();
        let exits: u64 = self
            .signals
            .iter()
            .map(|s| s.last_exits.load(Ordering::SeqCst))
            .sum();
        states.len() > 1
            && states[0] == STATE_RUNNING
            && states[1..].contains(&STATE_WAITING)
            && exits == 0
    }
}

/// Every vCPU's signals and thread, for kicking them all.
#[derive(Default)]
pub struct VcpuSet {
    pub signals: Vec<Arc<VcpuSignals>>,
    pub threads: OnceLock<Vec<libc::pthread_t>>,
}

impl VcpuSet {
    pub fn kick_all(&self) {
        if let Some(ts) = self.threads.get() {
            for t in ts {
                // SAFETY: vCPU threads live as long as the process does.
                unsafe { libc::pthread_kill(*t, kick_signal()) };
            }
        }
    }
}

impl crate::devices::pci::q35::SmiSink for VcpuSet {
    /// SMIs are broadcast to every vCPU, as OVMF expects of QEMU.
    fn raise_smi(&self) {
        for s in &self.signals {
            s.smi.store(true, Ordering::SeqCst);
        }
        self.kick_all();
    }
}

pub struct Vcpu {
    pub id: u8,
    fd: VcpuFd,
    io_bus: Bus,
    mmio_bus: Bus,
    control: Arc<VmControl>,
    signals: Arc<VcpuSignals>,
}

impl Vcpu {
    pub fn new(
        id: u8,
        fd: VcpuFd,
        io_bus: Bus,
        mmio_bus: Bus,
        control: Arc<VmControl>,
        signals: Arc<VcpuSignals>,
    ) -> Self {
        Self {
            id,
            fd,
            io_bus,
            mmio_bus,
            control,
            signals,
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
    pub fn configure_firmware(
        &self,
        supported: &kvm_bindings::CpuId,
        count: u8,
        hyperv: bool,
    ) -> Result<()> {
        let mut c = supported.clone();
        cpuid::patch(&mut c, self.id, count);
        if self.id == 0 {
            cpuid::log_topology(&c);
        }
        if hyperv {
            // SynIC (KVM's in-kernel synthetic interrupt controller) brings
            // the synthetic timers: Windows' clock tick then comes from the
            // host's timers inside KVM, with no exits to us, instead of the
            // emulated RTC.
            let cap = kvm_bindings::kvm_enable_cap {
                cap: kvm_bindings::KVM_CAP_HYPERV_SYNIC2,
                ..Default::default()
            };
            // GUESTWRIGHT_SYNIC=0 turns them off, in case of trouble.
            let wanted = std::env::var("GUESTWRIGHT_SYNIC").map_or(true, |v| v != "0");
            let synic = wanted
                && match self.fd.enable_cap(&cap) {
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
        let mp = self.fd.get_mp_state().map(|m| m.mp_state);
        self.signals.last_exits.store(stats.total, Ordering::SeqCst);
        self.signals.last_state.store(
            match mp {
                Ok(kvm_bindings::KVM_MP_STATE_RUNNABLE) => STATE_RUNNING,
                Ok(kvm_bindings::KVM_MP_STATE_HALTED) => STATE_HALTED,
                Ok(kvm_bindings::KVM_MP_STATE_UNINITIALIZED)
                | Ok(kvm_bindings::KVM_MP_STATE_INIT_RECEIVED) => STATE_WAITING,
                _ => STATE_UNKNOWN,
            },
            Ordering::SeqCst,
        );
        let state = match mp {
            Ok(kvm_bindings::KVM_MP_STATE_RUNNABLE) => "running",
            Ok(kvm_bindings::KVM_MP_STATE_HALTED) => "halted (waiting for an interrupt)",
            Ok(kvm_bindings::KVM_MP_STATE_UNINITIALIZED)
            | Ok(kvm_bindings::KVM_MP_STATE_INIT_RECEIVED) => "not started by the guest yet",
            Ok(_) => "other",
            Err(_) => "unknown",
        };
        let rip = self.fd.get_regs().map(|r| r.rip).unwrap_or(0);
        let smm = match self.fd.get_vcpu_events() {
            Ok(ev) if ev.smi.smm != 0 => " in SMM",
            Ok(ev) if ev.smi.pending != 0 => " SMI pending",
            _ => "",
        };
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
            "health: vcpu{} {state}{smm}, rip {rip:#x} ({}), {}",
            self.id,
            mode.unwrap_or("?"),
            stats.summary()
        );
    }

    /// Run until the VM is asked to stop or the guest shuts down.
    pub fn run(mut self) {
        let mut stats = ExitStats::default();
        let run_ptr: *mut kvm_run = self.fd.get_kvm_run();
        RUN.with(|c| c.set(run_ptr));
        while !self.control.should_exit() {
            if self.signals.smi.swap(false, Ordering::SeqCst) {
                // A CPU waiting to be started (after INIT, before SIPI)
                // doesn't take SMIs on real hardware. KVM would keep it
                // pending and enter SMM the moment the CPU starts, alone,
                // where it waits for the others while any INIT is held and
                // SIPIs are thrown away: the CPU then never starts, and
                // the firmware waits for it for ever. Drop it instead.
                let waiting = matches!(
                    self.fd.get_mp_state().map(|m| m.mp_state),
                    Ok(kvm_bindings::KVM_MP_STATE_INIT_RECEIVED)
                        | Ok(kvm_bindings::KVM_MP_STATE_UNINITIALIZED)
                );
                if waiting {
                    log::debug!("vcpu{}: not started yet; SMI not delivered", self.id);
                } else if let Err(e) = self.fd.smi() {
                    log::error!("vcpu{}: injecting an SMI failed: {e}", self.id);
                }
            }
            let result = self.fd.run();
            // SAFETY: run_ptr is this vCPU's mapped run structure.
            let flags = unsafe { std::ptr::read_volatile(&(*run_ptr).flags) };
            IN_SMM.with(|c| c.set(flags as u32 & kvm_bindings::KVM_RUN_X86_SMM != 0));
            match result {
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
                        log::error!(
                            "vcpu{}: entry failed, reason {reason:#x} on cpu {cpu}",
                            self.id
                        );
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
                // Kicked: for an SMI (handled at the top of the loop) or a report.
                Err(e) if e.errno() == libc::EINTR => {
                    // SAFETY: as above.
                    unsafe { std::ptr::write_volatile(&mut (*run_ptr).immediate_exit, 0) };
                    if self.signals.report.swap(false, Ordering::SeqCst) {
                        self.report(&mut stats);
                    }
                }
                Err(e) if e.errno() == libc::EAGAIN => {}
                Err(e) => {
                    log::error!("vcpu{}: KVM_RUN failed: {e}", self.id);
                    self.control.request_stop();
                }
            }
        }
    }
}

#[cfg(test)]
mod stuck_tests {
    use super::*;

    fn set(states: &[(u8, u64)]) -> VcpuSet {
        let signals = states
            .iter()
            .map(|(st, ex)| {
                let s = VcpuSignals::default();
                s.last_state.store(*st, Ordering::SeqCst);
                s.last_exits.store(*ex, Ordering::SeqCst);
                Arc::new(s)
            })
            .collect();
        VcpuSet { signals, threads: OnceLock::new() }
    }

    #[test]
    fn a_boot_waiting_for_a_cpu_that_never_started_is_stuck() {
        // As in the log: CPU 0 spinning, 1 waiting for a SIPI, 2 and 3 parked.
        assert!(set(&[(STATE_RUNNING, 0), (STATE_WAITING, 0), (STATE_HALTED, 0), (STATE_HALTED, 0)]).stuck_on_a_cpu());
        // Still talking to devices: just busy.
        assert!(!set(&[(STATE_RUNNING, 12), (STATE_WAITING, 0), (STATE_HALTED, 0)]).stuck_on_a_cpu());
        // All started: an idle guest, not a stuck boot.
        assert!(!set(&[(STATE_RUNNING, 0), (STATE_HALTED, 0)]).stuck_on_a_cpu());
        // Firmware idling at a prompt.
        assert!(!set(&[(STATE_HALTED, 0), (STATE_WAITING, 0)]).stuck_on_a_cpu());
        assert!(!set(&[(STATE_RUNNING, 0)]).stuck_on_a_cpu());
    }
}
