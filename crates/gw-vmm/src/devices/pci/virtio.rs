//! virtio-pci, modern (virtio 1.x, spec section 4.1), with legacy INTx
//! interrupts. MSI-X arrives with the phase 2 devices.
//!
//! BAR0 (16 KiB, 32-bit memory):
//!   0x0000 common configuration
//!   0x1000 ISR status (read to clear)
//!   0x2000 device-specific configuration
//!   0x3000 queue notifications (queue n at 0x3000 + 4n)

use std::sync::atomic::Ordering;
use std::sync::Arc;

use virtio_queue::{Queue, QueueT};
use vm_memory::GuestMemoryMmap;

use super::{ConfigSpace, PciDevice};
use crate::devices::virtio::{Interrupt, VirtioDevice, VIRTIO_F_VERSION_1};

const VENDOR: u16 = 0x1af4;
const DEVICE_BASE: u16 = 0x1040;

const COMMON: u64 = 0x0000;
const ISR: u64 = 0x1000;
const DEVICE_CFG: u64 = 0x2000;
const NOTIFY: u64 = 0x3000;
const BAR_SIZE: u32 = 0x4000;
const NOTIFY_MULTIPLIER: u32 = 4;
const NO_VECTOR: u16 = 0xffff;

const CAP_COMMON: u8 = 1;
const CAP_NOTIFY: u8 = 2;
const CAP_ISR: u8 = 3;
const CAP_DEVICE: u8 = 4;

const STATUS_FEATURES_OK: u8 = 8;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FAILED: u8 = 0x80;

fn vendor_cap(kind: u8, offset: u32, length: u32, extra: Option<u32>) -> Vec<u8> {
    let len = if extra.is_some() { 20 } else { 16 };
    let mut c = vec![0x09, 0, len, kind, 0 /* bar */, 0, 0, 0];
    c.extend_from_slice(&offset.to_le_bytes());
    c.extend_from_slice(&length.to_le_bytes());
    if let Some(e) = extra {
        c.extend_from_slice(&e.to_le_bytes());
    }
    c
}

/// PCI class for each virtio device type.
fn class_for(device_type: u32) -> u32 {
    match device_type {
        1 => 0x02_0000, // network controller
        2 => 0x01_8000, // mass storage, other
        _ => 0xff_0000, // unassigned
    }
}

pub struct VirtioPci {
    config: ConfigSpace,
    device: Box<dyn VirtioDevice>,
    mem: GuestMemoryMmap,
    interrupt: Arc<Interrupt>,
    queues: Vec<Queue>,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    status: u8,
    config_generation: u8,
    activated: bool,
}

impl VirtioPci {
    pub fn new(
        device: Box<dyn VirtioDevice>,
        mem: GuestMemoryMmap,
        interrupt: Arc<Interrupt>,
    ) -> Self {
        let kind = device.device_type();
        let mut config = ConfigSpace::new(
            VENDOR,
            DEVICE_BASE + kind as u16,
            class_for(kind),
            1,
            (VENDOR, 0x1100),
        );
        config.add_mem_bar(0, BAR_SIZE);
        config.add_capability(&vendor_cap(CAP_COMMON, COMMON as u32, 0x38, None));
        config.add_capability(&vendor_cap(CAP_ISR, ISR as u32, 4, None));
        config.add_capability(&vendor_cap(CAP_DEVICE, DEVICE_CFG as u32, 0x1000, None));
        config.add_capability(&vendor_cap(
            CAP_NOTIFY,
            NOTIFY as u32,
            0x1000,
            Some(NOTIFY_MULTIPLIER),
        ));
        let queues = device
            .queue_max_sizes()
            .iter()
            .map(|s| Queue::new(*s).expect("valid queue size"))
            .collect();
        Self {
            config,
            device,
            mem,
            interrupt,
            queues,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            status: 0,
            config_generation: 0,
            activated: false,
        }
    }

    /// Is the INTx line still wanted?
    pub fn interrupt_pending(&self) -> bool {
        self.interrupt.status.load(Ordering::SeqCst) != 0
    }

    pub fn interrupt(&self) -> Arc<Interrupt> {
        self.interrupt.clone()
    }

    fn queue(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_select as usize)
    }

    fn reset(&mut self) {
        for q in &mut self.queues {
            q.reset();
        }
        self.driver_features = 0;
        self.queue_select = 0;
        self.status = 0;
        self.activated = false;
        self.interrupt.ack(u32::MAX);
        self.device.reset();
    }

    fn set_status(&mut self, v: u8) {
        if v == 0 {
            self.reset();
            return;
        }
        let mut v = v;
        if v & STATUS_FEATURES_OK != 0 && self.status & STATUS_FEATURES_OK == 0 {
            let offered = self.device.features();
            if self.driver_features & !offered != 0
                || self.driver_features & VIRTIO_F_VERSION_1 == 0
            {
                log::warn!("virtio-pci: driver negotiated unsupported features");
                v &= !STATUS_FEATURES_OK;
            } else {
                self.device.ack_features(self.driver_features);
            }
        }
        self.status = v;
        if !self.activated
            && v & STATUS_DRIVER_OK != 0
            && v & STATUS_FAILED == 0
            && v & STATUS_FEATURES_OK != 0
        {
            self.activated = true;
            self.device
                .activate(self.mem.clone(), self.interrupt.clone());
        }
    }

    fn common_read(&mut self, off: u64) -> u64 {
        let f = self.device.features();
        match off {
            0x00 => self.device_feature_select as u64,
            0x04 => match self.device_feature_select {
                0 => f & 0xffff_ffff,
                1 => f >> 32,
                _ => 0,
            },
            0x08 => self.driver_feature_select as u64,
            0x0c => match self.driver_feature_select {
                0 => self.driver_features & 0xffff_ffff,
                1 => self.driver_features >> 32,
                _ => 0,
            },
            0x10 => NO_VECTOR as u64,
            0x12 => self.queues.len() as u64,
            0x14 => self.status as u64,
            0x15 => self.config_generation as u64,
            0x16 => self.queue_select as u64,
            0x18 => self.queue().map(|q| q.size() as u64).unwrap_or(0),
            0x1a => NO_VECTOR as u64,
            0x1c => self.queue().map(|q| q.ready() as u64).unwrap_or(0),
            0x1e => self.queue_select as u64, // notify offset = queue index
            0x20 => self.queue().map(|q| q.desc_table()).unwrap_or(0),
            0x28 => self.queue().map(|q| q.avail_ring()).unwrap_or(0),
            0x30 => self.queue().map(|q| q.used_ring()).unwrap_or(0),
            // High halves of the 64-bit queue addresses.
            0x24 => self.queue().map(|q| q.desc_table() >> 32).unwrap_or(0),
            0x2c => self.queue().map(|q| q.avail_ring() >> 32).unwrap_or(0),
            0x34 => self.queue().map(|q| q.used_ring() >> 32).unwrap_or(0),
            _ => 0,
        }
    }

    fn common_write(&mut self, off: u64, v: u64, len: usize) {
        let lo = Some(v as u32);
        // Only an 8-byte access carries the high half.
        let hi = (len == 8).then_some((v >> 32) as u32);
        match off {
            0x00 => self.device_feature_select = v as u32,
            0x08 => self.driver_feature_select = v as u32,
            0x0c => match self.driver_feature_select {
                0 => {
                    self.driver_features = (self.driver_features & !0xffff_ffff) | (v & 0xffff_ffff)
                }
                1 => {
                    self.driver_features =
                        (self.driver_features & 0xffff_ffff) | (v & 0xffff_ffff) << 32
                }
                _ => {}
            },
            0x10 | 0x1a => {} // MSI-X vectors: not supported yet, reads say NO_VECTOR
            0x14 => self.set_status(v as u8),
            0x16 => self.queue_select = v as u16,
            0x18 => {
                if let Some(q) = self.queue() {
                    q.set_size(v as u16)
                }
            }
            0x1c => {
                if let Some(q) = self.queue() {
                    q.set_ready(v == 1)
                }
            }
            0x20 => self
                .queue()
                .map(|q| q.set_desc_table_address(lo, hi))
                .unwrap_or(()),
            0x24 => self
                .queue()
                .map(|q| q.set_desc_table_address(None, lo))
                .unwrap_or(()),
            0x28 => self
                .queue()
                .map(|q| q.set_avail_ring_address(lo, hi))
                .unwrap_or(()),
            0x2c => self
                .queue()
                .map(|q| q.set_avail_ring_address(None, lo))
                .unwrap_or(()),
            0x30 => self
                .queue()
                .map(|q| q.set_used_ring_address(lo, hi))
                .unwrap_or(()),
            0x34 => self
                .queue()
                .map(|q| q.set_used_ring_address(None, lo))
                .unwrap_or(()),
            _ => log::debug!("virtio-pci: ignored common write {off:#x}"),
        }
    }

    fn notify(&mut self, index: usize) {
        if !self.activated {
            return;
        }
        if let Some(q) = self.queues.get_mut(index) {
            if q.ready() {
                self.device.process_queue(index, q);
            }
        }
    }
}

fn to_u64(data: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    b[..data.len().min(8)].copy_from_slice(&data[..data.len().min(8)]);
    u64::from_le_bytes(b)
}

impl PciDevice for VirtioPci {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }
    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn bar_read(&mut self, _bar: usize, offset: u64, data: &mut [u8]) {
        let v = match offset {
            o if o < ISR => self.common_read(o),
            ISR => {
                // Reading ISR acknowledges the interrupt.
                let s = self.interrupt.status.swap(0, Ordering::SeqCst);
                s as u64
            }
            o if (DEVICE_CFG..NOTIFY).contains(&o) => {
                self.device.read_config(o - DEVICE_CFG, data);
                return;
            }
            _ => 0,
        };
        let bytes = v.to_le_bytes();
        let n = data.len().min(8);
        data[..n].copy_from_slice(&bytes[..n]);
    }

    fn bar_write(&mut self, _bar: usize, offset: u64, data: &[u8]) {
        match offset {
            o if o < ISR => {
                self.common_write(o, to_u64(data), data.len());
            }
            o if (DEVICE_CFG..NOTIFY).contains(&o) => {
                self.device.write_config(o - DEVICE_CFG, data);
                self.config_generation = self.config_generation.wrapping_add(1);
            }
            o if o >= NOTIFY => self.notify(((o - NOTIFY) / NOTIFY_MULTIPLIER as u64) as usize),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::block::Block;
    use std::io::Write;
    use vm_memory::{Bytes, GuestAddress};

    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x2000;
    const USED: u64 = 0x3000;

    fn w(d: &mut VirtioPci, off: u64, v: u64, len: usize) {
        d.bar_write(0, off, &v.to_le_bytes()[..len]);
    }
    fn r(d: &mut VirtioPci, off: u64, len: usize) -> u64 {
        let mut b = vec![0u8; len];
        d.bar_read(0, off, &mut b);
        to_u64(&b)
    }

    fn setup() -> (VirtioPci, GuestMemoryMmap, tempfile::NamedTempFile) {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        let mut img = vec![0u8; 8 * 512];
        img[512..516].copy_from_slice(b"PCI!");
        f.write_all(&img).unwrap();
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 1 << 20)]).unwrap();
        let blk = Block::open(f.path(), false).unwrap();
        let d = VirtioPci::new(Box::new(blk), mem.clone(), Interrupt::new(None));
        (d, mem, f)
    }

    #[test]
    fn identity_and_capabilities() {
        let (d, _, _) = setup();
        let c = d.config();
        assert_eq!(c.read(0), 0x1042_1af4, "modern virtio-blk");
        assert_eq!(c.read(2) >> 8, 0x01_8000);
        // Walk the capability list and collect cfg_types.
        let mut kinds = vec![];
        let mut p = (c.read(13) & 0xff) as usize;
        while p != 0 {
            let dw = c.read(p / 4);
            assert_eq!(dw & 0xff, 0x09, "vendor-specific capability");
            kinds.push(((dw >> 24) & 0xff) as u8);
            p = ((dw >> 8) & 0xff) as usize;
        }
        assert_eq!(kinds, vec![CAP_COMMON, CAP_ISR, CAP_DEVICE, CAP_NOTIFY]);
    }

    /// The Linux driver's sequence, through BAR0, ending in a real disk read.
    #[test]
    fn driver_handshake_and_block_read() {
        let (mut d, mem, _f) = setup();
        w(&mut d, 0x14, 1 | 2, 1); // ACKNOWLEDGE | DRIVER
        w(&mut d, 0x00, 1, 4);
        assert_eq!(r(&mut d, 0x04, 4) & 1, 1, "VERSION_1 offered");
        w(&mut d, 0x08, 1, 4);
        w(&mut d, 0x0c, 1, 4);
        w(&mut d, 0x14, 1 | 2 | 8, 1);
        assert_eq!(r(&mut d, 0x14, 1) & 8, 8, "FEATURES_OK");
        assert_eq!(r(&mut d, 0x12, 2), 1, "one queue");
        w(&mut d, 0x16, 0, 2);
        assert_eq!(r(&mut d, 0x1a, 2), NO_VECTOR as u64);
        w(&mut d, 0x18, 16, 2);
        w(&mut d, 0x20, DESC, 8);
        w(&mut d, 0x28, AVAIL, 4);
        w(&mut d, 0x2c, 0, 4);
        w(&mut d, 0x30, USED, 8);
        assert_eq!(r(&mut d, 0x20, 4), DESC);
        w(&mut d, 0x1c, 1, 2);
        let notify_off = r(&mut d, 0x1e, 2);
        w(&mut d, 0x14, 1 | 2 | 8 | 4, 1);

        // Read sector 1: header, data, status.
        let mut hdr = [0u8; 16];
        hdr[8..16].copy_from_slice(&1u64.to_le_bytes());
        mem.write_slice(&hdr, GuestAddress(0x4000)).unwrap();
        let desc = |i: u64, addr: u64, len: u32, flags: u16, next: u16| {
            let b = GuestAddress(DESC + i * 16);
            mem.write_obj(addr, b).unwrap();
            mem.write_obj(len, GuestAddress(b.0 + 8)).unwrap();
            mem.write_obj(flags, GuestAddress(b.0 + 12)).unwrap();
            mem.write_obj(next, GuestAddress(b.0 + 14)).unwrap();
        };
        desc(0, 0x4000, 16, 1, 1);
        desc(1, 0x5000, 512, 1 | 2, 2);
        desc(2, 0x6000, 1, 2, 0);
        mem.write_obj(0u16, GuestAddress(AVAIL + 4)).unwrap();
        mem.write_obj(1u16, GuestAddress(AVAIL + 2)).unwrap();
        w(&mut d, NOTIFY + notify_off * NOTIFY_MULTIPLIER as u64, 0, 2);

        let mut got = [0u8; 4];
        mem.read_slice(&mut got, GuestAddress(0x5000)).unwrap();
        assert_eq!(&got, b"PCI!");
        assert_eq!(
            mem.read_obj::<u8>(GuestAddress(0x6000)).unwrap(),
            0,
            "status OK"
        );
        assert!(d.interrupt_pending());
        assert_eq!(r(&mut d, ISR, 1), 1, "used-ring interrupt");
        assert!(!d.interrupt_pending(), "ISR read clears it");
        assert_eq!(r(&mut d, ISR, 1), 0);
    }

    #[test]
    fn device_config_is_the_block_capacity() {
        let (mut d, _, _) = setup();
        assert_eq!(r(&mut d, DEVICE_CFG, 8), 8);
    }

    #[test]
    fn status_zero_resets() {
        let (mut d, _, _) = setup();
        w(&mut d, 0x14, 1 | 2, 1);
        w(&mut d, 0x14, 0, 1);
        assert_eq!(r(&mut d, 0x14, 1), 0);
    }
}
