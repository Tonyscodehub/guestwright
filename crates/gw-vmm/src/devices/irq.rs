//! Level-triggered interrupt lines (PCI INTx, the ACPI SCI) on top of KVM's
//! resampling irqfds.
//!
//! KVM holds the line asserted from when we kick the irqfd until the guest
//! sends EOI. It then drops the line and signals the resample eventfd; if the
//! device still has something pending we kick it again. That gives proper
//! level semantics without a userspace IOAPIC.

use std::sync::Arc;

use vmm_sys_util::eventfd::EventFd;

pub struct LevelIrq {
    trigger: Option<EventFd>,
}

impl LevelIrq {
    /// A line not connected to KVM (tests, or devices created before the VM).
    pub fn disconnected() -> Self {
        Self { trigger: None }
    }

    pub fn new(trigger: EventFd) -> Self {
        Self {
            trigger: Some(trigger),
        }
    }

    /// Assert the line (KVM keeps it asserted until EOI).
    pub fn raise(&self) {
        if let Some(t) = &self.trigger {
            if let Err(e) = t.write(1) {
                log::warn!("failed to raise interrupt: {e}");
            }
        }
    }
}

/// Watch `resample` and re-raise the line whenever `pending()` says the
/// device still wants attention after the guest's EOI.
pub fn spawn_resampler(
    name: String,
    resample: EventFd,
    line: Arc<LevelIrq>,
    pending: impl Fn() -> bool + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new().name(name.clone()).spawn(move || {
        // How often the guest acknowledged the line and how often it was
        // still pending: a line that's re-raised thousands of times a second
        // is an interrupt storm that starves the guest.
        let mut eois = 0u64;
        let mut reraised = 0u64;
        let mut since = std::time::Instant::now();
        loop {
            match resample.read() {
                Ok(_) => {
                    eois += 1;
                    if pending() {
                        reraised += 1;
                        line.raise();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    log::error!("interrupt resampler stopped: {e}");
                    return;
                }
            }
            let elapsed = since.elapsed();
            if elapsed.as_secs() >= 10 {
                if eois > 0 {
                    log::info!(
                        "health: {name} – {:.0} interrupts/s acknowledged, {:.0}/s still pending after EOI",
                        eois as f64 / elapsed.as_secs_f64(),
                        reraised as f64 / elapsed.as_secs_f64()
                    );
                }
                eois = 0;
                reraised = 0;
                since = std::time::Instant::now();
            }
        }
    })?;
    Ok(())
}
