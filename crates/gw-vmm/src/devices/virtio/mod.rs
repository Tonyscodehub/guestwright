//! virtio devices and the virtio-mmio transport (virtio 1.2, section 4.2).
//!
//! Queues are processed synchronously on the vCPU thread that kicked them.
//! Disks use the PCI transport (`devices::pci::virtio`); virtio-mmio is kept
//! for tests and microVM-style guests.

pub mod block;
pub mod mmio;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use virtio_queue::Queue;
use vm_memory::GuestMemoryMmap;
use vmm_sys_util::eventfd::EventFd;

use crate::devices::irq::LevelIrq;

pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

pub const TYPE_NET: u32 = 1;
pub const TYPE_BLOCK: u32 = 2;
pub const TYPE_CONSOLE: u32 = 3;
pub const TYPE_VSOCK: u32 = 19;

/// Interrupt status bits.
pub const INT_USED_RING: u32 = 1;
pub const INT_CONFIG: u32 = 2;

/// Shared between transport and device: the interrupt status register and
/// the irqfd that raises the line.
pub struct Interrupt {
    pub status: AtomicU32,
    line: Arc<LevelIrq>,
}

impl Interrupt {
    /// Edge-style: a plain irqfd (virtio-mmio).
    pub fn new(irq: Option<EventFd>) -> Arc<Self> {
        let line = match irq {
            Some(evt) => LevelIrq::new(evt),
            None => LevelIrq::disconnected(),
        };
        Self::new_level(Arc::new(line))
    }

    /// On a level-triggered line (PCI INTx with a resampler).
    pub fn new_level(line: Arc<LevelIrq>) -> Arc<Self> {
        Arc::new(Self {
            status: AtomicU32::new(0),
            line,
        })
    }

    pub fn signal(&self, bits: u32) {
        self.status.fetch_or(bits, Ordering::SeqCst);
        self.line.raise();
    }

    pub fn ack(&self, bits: u32) {
        self.status.fetch_and(!bits, Ordering::SeqCst);
    }
}

/// What a virtio device implements; the transport handles the rest.
pub trait VirtioDevice: Send {
    fn device_type(&self) -> u32;
    fn queue_max_sizes(&self) -> &[u16];
    fn features(&self) -> u64;
    fn ack_features(&mut self, features: u64);
    fn read_config(&self, offset: u64, data: &mut [u8]);
    fn write_config(&mut self, offset: u64, data: &[u8]);
    /// Called once the driver sets DRIVER_OK.
    fn activate(&mut self, mem: GuestMemoryMmap, interrupt: Arc<Interrupt>);
    /// The driver kicked queue `index`.
    fn process_queue(&mut self, index: usize, queue: &mut Queue);
    fn reset(&mut self) {}
}

/// Copy `data` into a config space read, tolerating any width and offset.
pub fn read_config_bytes(config: &[u8], offset: u64, data: &mut [u8]) {
    let off = offset as usize;
    for (i, b) in data.iter_mut().enumerate() {
        *b = config.get(off + i).copied().unwrap_or(0);
    }
}
