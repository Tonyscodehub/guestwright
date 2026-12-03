//! virtio-mmio transport, version 2 (modern).

use std::sync::Arc;

use virtio_queue::{Queue, QueueT};
use vm_memory::GuestMemoryMmap;

use super::{Interrupt, VirtioDevice};
use crate::devices::bus::BusDevice;

const MAGIC: u32 = 0x7472_6976; // "virt"
const VERSION: u32 = 2;
const VENDOR: u32 = 0x4757_5249; // "GWRI"

const STATUS_ACKNOWLEDGE: u32 = 1;
const STATUS_DRIVER: u32 = 2;
const STATUS_DRIVER_OK: u32 = 4;
const STATUS_FEATURES_OK: u32 = 8;
const STATUS_FAILED: u32 = 0x80;

pub struct MmioTransport {
    device: Box<dyn VirtioDevice>,
    mem: GuestMemoryMmap,
    interrupt: Arc<Interrupt>,
    queues: Vec<Queue>,
    queue_select: u32,
    device_features_select: u32,
    driver_features_select: u32,
    driver_features: u64,
    status: u32,
    config_generation: u32,
    activated: bool,
}

impl MmioTransport {
    pub fn new(
        device: Box<dyn VirtioDevice>,
        mem: GuestMemoryMmap,
        interrupt: Arc<Interrupt>,
    ) -> Self {
        let queues = device
            .queue_max_sizes()
            .iter()
            .map(|s| Queue::new(*s).expect("valid queue size"))
            .collect();
        Self {
            device,
            mem,
            interrupt,
            queues,
            queue_select: 0,
            device_features_select: 0,
            driver_features_select: 0,
            driver_features: 0,
            status: 0,
            config_generation: 0,
            activated: false,
        }
    }

    fn queue(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_select as usize)
    }

    fn reset(&mut self) {
        for q in &mut self.queues {
            q.reset();
        }
        self.queue_select = 0;
        self.driver_features = 0;
        self.status = 0;
        self.activated = false;
        self.interrupt.ack(u32::MAX);
        self.device.reset();
    }

    fn set_status(&mut self, value: u32) {
        if value == 0 {
            self.reset();
            return;
        }
        // Accept FEATURES_OK only if the driver asked for a subset of what we offered.
        let mut value = value;
        if value & STATUS_FEATURES_OK != 0 && self.status & STATUS_FEATURES_OK == 0 {
            let offered = self.device.features();
            if self.driver_features & !offered != 0
                || self.driver_features & super::VIRTIO_F_VERSION_1 == 0
            {
                log::warn!("virtio driver negotiated unsupported features");
                value &= !STATUS_FEATURES_OK;
            } else {
                self.device.ack_features(self.driver_features);
            }
        }
        self.status = value;

        let ready = STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK;
        if !self.activated && self.status & ready == ready && self.status & STATUS_FAILED == 0 {
            self.activated = true;
            for q in &mut self.queues {
                q.set_event_idx(false);
            }
            self.device
                .activate(self.mem.clone(), self.interrupt.clone());
        }
    }

    fn read_u32(&mut self, offset: u64) -> u32 {
        match offset {
            0x000 => MAGIC,
            0x004 => VERSION,
            0x008 => self.device.device_type(),
            0x00c => VENDOR,
            0x010 => {
                let f = self.device.features();
                match self.device_features_select {
                    0 => f as u32,
                    1 => (f >> 32) as u32,
                    _ => 0,
                }
            }
            0x034 => self.queue().map(|q| q.max_size() as u32).unwrap_or(0),
            0x044 => self.queue().map(|q| q.ready() as u32).unwrap_or(0),
            0x060 => self
                .interrupt
                .status
                .load(std::sync::atomic::Ordering::SeqCst),
            0x070 => self.status,
            0x0fc => self.config_generation,
            _ => 0,
        }
    }

    fn write_u32(&mut self, offset: u64, v: u32) {
        let lo = Some(v);
        match offset {
            0x014 => self.device_features_select = v,
            0x020 => match self.driver_features_select {
                0 => self.driver_features = (self.driver_features & !0xffff_ffff) | v as u64,
                1 => self.driver_features = (self.driver_features & 0xffff_ffff) | (v as u64) << 32,
                _ => {}
            },
            0x024 => self.driver_features_select = v,
            0x030 => self.queue_select = v,
            0x038 => {
                if let Some(q) = self.queue() {
                    q.set_size(v as u16)
                }
            }
            0x044 => {
                if let Some(q) = self.queue() {
                    q.set_ready(v == 1)
                }
            }
            0x050 => self.notify(v as usize),
            0x064 => self.interrupt.ack(v),
            0x070 => self.set_status(v),
            0x080 => self
                .queue()
                .map(|q| q.set_desc_table_address(lo, None))
                .unwrap_or(()),
            0x084 => self
                .queue()
                .map(|q| q.set_desc_table_address(None, lo))
                .unwrap_or(()),
            0x090 => self
                .queue()
                .map(|q| q.set_avail_ring_address(lo, None))
                .unwrap_or(()),
            0x094 => self
                .queue()
                .map(|q| q.set_avail_ring_address(None, lo))
                .unwrap_or(()),
            0x0a0 => self
                .queue()
                .map(|q| q.set_used_ring_address(lo, None))
                .unwrap_or(()),
            0x0a4 => self
                .queue()
                .map(|q| q.set_used_ring_address(None, lo))
                .unwrap_or(()),
            _ => log::debug!("virtio-mmio: ignored write {offset:#x} = {v:#x}"),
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

impl BusDevice for MmioTransport {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if offset >= 0x100 {
            self.device.read_config(offset - 0x100, data);
        } else if data.len() == 4 {
            data.copy_from_slice(&self.read_u32(offset).to_le_bytes());
        } else {
            data.fill(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if offset >= 0x100 {
            self.device.write_config(offset - 0x100, data);
            self.config_generation = self.config_generation.wrapping_add(1);
        } else if data.len() == 4 {
            let v = u32::from_le_bytes(data.try_into().unwrap());
            self.write_u32(offset, v);
        }
    }
}
