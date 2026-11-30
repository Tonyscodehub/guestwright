//! PCI: configuration space, the host bridge, and the root bus behind
//! configuration mechanism #1 (ports 0xCF8–0xCFF).
//!
//! Bus 0 only, function 0 only, 32-bit memory BARs. That's enough for
//! virtio-pci now and NVMe and display devices in phase 2.

pub mod virtio;

use std::sync::{Arc, Mutex};

use super::bus::{Bus, BusDevice};
use crate::layout::{pci_intx_gsi, PCI_MMIO_END, PCI_MMIO_START, RESET_VALUE};
use crate::VmControl;

const CAP_LIST: u32 = 1 << 20; // status register bit 4, in dword 1
const FIRST_CAP: usize = 0x40;

/// A device's 256-byte type-0 configuration header plus capabilities.
pub struct ConfigSpace {
    regs: [u32; 64],
    wmask: [u32; 64],
    bar_sizes: [u32; 6],
    last_cap: Option<usize>,
    next_cap: usize,
}

impl ConfigSpace {
    pub fn new(vendor: u16, device: u16, class: u32, revision: u8, subsys: (u16, u16)) -> Self {
        let mut regs = [0u32; 64];
        let mut wmask = [0u32; 64];
        regs[0] = vendor as u32 | (device as u32) << 16;
        regs[2] = (class << 8) | revision as u32;
        regs[11] = subsys.0 as u32 | (subsys.1 as u32) << 16;
        // Command: I/O, memory, bus master, parity, SERR, INTx disable.
        wmask[1] = 0x0000_0547;
        // Cache line size and latency timer are scratch registers.
        wmask[3] = 0x0000_ffff;
        Self { regs, wmask, bar_sizes: [0; 6], last_cap: None, next_cap: FIRST_CAP }
    }

    /// A 32-bit non-prefetchable memory BAR. `size` must be a power of two ≥ 16.
    pub fn add_mem_bar(&mut self, index: usize, size: u32) {
        assert!(size.is_power_of_two() && size >= 16 && index < 6);
        self.bar_sizes[index] = size;
        self.wmask[4 + index] = !(size - 1) & !0xf;
    }

    pub fn bars(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.bar_sizes.iter().enumerate().filter(|(_, s)| **s != 0).map(|(i, s)| (i, *s))
    }

    pub fn bar_address(&self, index: usize) -> u64 {
        (self.regs[4 + index] & !0xf) as u64
    }

    pub fn set_bar_address(&mut self, index: usize, addr: u64) {
        self.regs[4 + index] = (addr as u32) & !0xf;
    }

    /// INTA#, and the interrupt line value firmware would have written.
    pub fn set_interrupt(&mut self, line: u8) {
        self.regs[15] = line as u32 | 1 << 8;
        self.wmask[15] = 0xff;
    }

    pub fn memory_enabled(&self) -> bool {
        self.regs[1] & 0x2 != 0
    }

    /// Append a capability (`bytes[0]` is the ID; byte 1, "next", is filled
    /// in). Returns its offset.
    pub fn add_capability(&mut self, bytes: &[u8]) -> usize {
        let off = self.next_cap;
        assert!(off + bytes.len() <= 256, "capabilities overflow config space");
        for (i, b) in bytes.iter().enumerate() {
            self.set_byte(off + i, *b);
        }
        self.set_byte(off + 1, 0);
        match self.last_cap {
            Some(prev) => self.set_byte(prev + 1, off as u8),
            None => {
                self.regs[13] = off as u32;
                self.regs[1] |= CAP_LIST;
            }
        }
        self.last_cap = Some(off);
        self.next_cap = (off + bytes.len() + 3) & !3;
        off
    }

    fn set_byte(&mut self, off: usize, b: u8) {
        let (r, s) = (off / 4, (off % 4) * 8);
        self.regs[r] = (self.regs[r] & !(0xff << s)) | (b as u32) << s;
    }

    pub fn read(&self, reg: usize) -> u32 {
        self.regs.get(reg).copied().unwrap_or(0)
    }

    /// Write `data` at byte `offset` within dword `reg`. Returns the BAR
    /// index if a BAR's address changed.
    pub fn write(&mut self, reg: usize, offset: usize, data: &[u8]) -> Option<usize> {
        if reg >= 64 || offset + data.len() > 4 {
            return None;
        }
        let old = self.regs[reg];
        let mut val = old;
        for (i, b) in data.iter().enumerate() {
            let s = (offset + i) * 8;
            val = (val & !(0xff << s)) | (*b as u32) << s;
        }
        // Only bytes actually written may change.
        let mut touched = 0u32;
        for i in 0..data.len() {
            touched |= 0xff << ((offset + i) * 8);
        }
        let mask = self.wmask[reg] & touched;
        self.regs[reg] = (old & !mask) | (val & mask);
        (4..10).contains(&reg).then(|| reg - 4).filter(|_| self.regs[reg] != old)
    }
}

/// A PCI function: configuration space plus its BARs.
pub trait PciDevice: Send {
    fn config(&self) -> &ConfigSpace;
    fn config_mut(&mut self) -> &mut ConfigSpace;
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]);
    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]);
}

pub type SharedPci = Arc<Mutex<dyn PciDevice>>;

/// The host bridge at 00:00.0.
pub struct HostBridge {
    config: ConfigSpace,
}

impl HostBridge {
    pub fn new() -> Self {
        // Red Hat's ID for a generic virtual host bridge; class 06/00/00.
        Self { config: ConfigSpace::new(0x1b36, 0x0008, 0x06_0000, 0, (0x1b36, 0x1100)) }
    }
}

impl Default for HostBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl PciDevice for HostBridge {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }
    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }
    fn bar_read(&mut self, _: usize, _: u64, data: &mut [u8]) {
        data.fill(0xff);
    }
    fn bar_write(&mut self, _: usize, _: u64, _: &[u8]) {}
}

/// Routes MMIO in one BAR to its device.
struct BarWindow {
    dev: SharedPci,
    bar: usize,
}

impl BusDevice for BarWindow {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        self.dev.lock().unwrap().bar_read(self.bar, offset, data);
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        self.dev.lock().unwrap().bar_write(self.bar, offset, data);
    }
}

struct Slot {
    dev: SharedPci,
    /// (bar, base currently mapped on the MMIO bus)
    mapped: Vec<(usize, u64)>,
}

/// Bus 0 behind ports 0xCF8–0xCFF. Also owns the reset control register at 0xCF9.
pub struct PciRoot {
    address: u32,
    slots: Vec<Option<Slot>>,
    mmio: Bus,
    next_mmio: u64,
    control: Arc<VmControl>,
}

#[derive(Debug, thiserror::Error)]
pub enum PciError {
    #[error("PCI slot {0} is taken or out of range")]
    Slot(u8),
    #[error("out of PCI memory space")]
    NoSpace,
}

impl PciRoot {
    pub fn new(mmio: Bus, slots: u8, control: Arc<VmControl>) -> Self {
        let mut root = Self {
            address: 0,
            slots: (0..slots).map(|_| None).collect(),
            mmio,
            next_mmio: PCI_MMIO_START,
            control,
        };
        root.add(0, Arc::new(Mutex::new(HostBridge::new()))).expect("slot 0 is free");
        root
    }

    /// Plug `dev` into `slot`: assign its BARs (as firmware would), map them,
    /// and wire INTA# to the slot's GSI. Returns that GSI.
    pub fn add(&mut self, slot: u8, dev: SharedPci) -> Result<u32, PciError> {
        let s = self.slots.get(slot as usize).ok_or(PciError::Slot(slot))?;
        if s.is_some() {
            return Err(PciError::Slot(slot));
        }
        let gsi = pci_intx_gsi(slot);
        let mut mapped = vec![];
        {
            let mut d = dev.lock().unwrap();
            let bars: Vec<(usize, u32)> = d.config().bars().collect();
            for (bar, size) in bars {
                let base = self.next_mmio.next_multiple_of(size as u64);
                if base + size as u64 > PCI_MMIO_END {
                    return Err(PciError::NoSpace);
                }
                self.next_mmio = base + size as u64;
                d.config_mut().set_bar_address(bar, base);
                mapped.push((bar, base));
            }
            if slot != 0 {
                d.config_mut().set_interrupt(gsi as u8);
            }
            // Firmware leaves memory decoding on.
            d.config_mut().write(1, 0, &[0x06]);
        }
        for (bar, base) in &mapped {
            let size = dev.lock().unwrap().config().bar_sizes[*bar] as u64;
            let window = Arc::new(Mutex::new(BarWindow { dev: dev.clone(), bar: *bar }));
            self.mmio.insert(window, *base, size).map_err(|_| PciError::NoSpace)?;
        }
        self.slots[slot as usize] = Some(Slot { dev, mapped });
        Ok(gsi)
    }

    /// The guest rewrote a BAR: move its MMIO window.
    fn remap(&mut self, slot: usize, bar: usize) {
        let Some(s) = self.slots[slot].as_mut() else { return };
        let (new, size) = {
            let d = s.dev.lock().unwrap();
            (d.config().bar_address(bar), d.config().bar_sizes[bar] as u64)
        };
        if let Some(i) = s.mapped.iter().position(|(b, _)| *b == bar) {
            let (_, old) = s.mapped.remove(i);
            self.mmio.remove(old);
        }
        // During BAR sizing the guest writes all ones; don't map that.
        let valid = new >= PCI_MMIO_START && new + size <= PCI_MMIO_END;
        if !valid {
            return;
        }
        let window = Arc::new(Mutex::new(BarWindow { dev: s.dev.clone(), bar }));
        match self.mmio.insert(window, new, size) {
            Ok(()) => s.mapped.push((bar, new)),
            Err(e) => log::warn!("PCI {slot:02x}.0 BAR{bar} at {new:#x}: {e}"),
        }
    }

    fn target(&self) -> Option<(usize, usize)> {
        let a = self.address;
        let enabled = a & 0x8000_0000 != 0;
        let bus = (a >> 16) & 0xff;
        let dev = ((a >> 11) & 0x1f) as usize;
        let func = (a >> 8) & 0x7;
        let reg = ((a >> 2) & 0x3f) as usize;
        (enabled && bus == 0 && func == 0 && dev < self.slots.len() && self.slots[dev].is_some())
            .then_some((dev, reg))
    }
}

impl BusDevice for PciRoot {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match offset {
            0..=3 if data.len() == 4 && offset == 0 => data.copy_from_slice(&self.address.to_le_bytes()),
            0..=3 => data.fill(0),
            _ => {
                let off = (offset - 4) as usize;
                let v = match self.target() {
                    Some((dev, reg)) => {
                        self.slots[dev].as_ref().unwrap().dev.lock().unwrap().config().read(reg)
                    }
                    None => 0xffff_ffff,
                };
                for (i, b) in data.iter_mut().enumerate() {
                    *b = (v >> (8 * ((off + i) % 4))) as u8;
                }
            }
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        match offset {
            0 if data.len() == 4 => self.address = u32::from_le_bytes(data.try_into().unwrap()),
            // 0xCF9: reset control register.
            1 if data.len() == 1 => {
                if data[0] & 0x04 != 0 || data[0] == RESET_VALUE {
                    log::info!("guest requested reset via 0xCF9");
                    self.control.request_reset();
                }
            }
            0..=3 => {}
            _ => {
                let off = (offset - 4) as usize;
                let Some((dev, reg)) = self.target() else { return };
                let changed = {
                    let slot = self.slots[dev].as_ref().unwrap();
                    let mut d = slot.dev.lock().unwrap();
                    d.config_mut().write(reg, off, data)
                };
                if let Some(bar) = changed {
                    self.remap(dev, bar);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dummy {
        config: ConfigSpace,
        last_write: Option<(usize, u64, Vec<u8>)>,
    }

    impl PciDevice for Dummy {
        fn config(&self) -> &ConfigSpace {
            &self.config
        }
        fn config_mut(&mut self) -> &mut ConfigSpace {
            &mut self.config
        }
        fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
            data.fill((bar as u8) << 4 | offset as u8);
        }
        fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
            self.last_write = Some((bar, offset, data.to_vec()));
        }
    }

    fn dummy() -> Arc<Mutex<Dummy>> {
        let mut config = ConfigSpace::new(0x1af4, 0x1042, 0x01_8000, 1, (0x1af4, 0x1100));
        config.add_mem_bar(0, 0x4000);
        Arc::new(Mutex::new(Dummy { config, last_write: None }))
    }

    fn cfg_read(root: &mut PciRoot, dev: u32, reg: u32) -> u32 {
        root.write(0, &(0x8000_0000 | dev << 11 | reg << 2).to_le_bytes());
        let mut b = [0u8; 4];
        root.read(4, &mut b);
        u32::from_le_bytes(b)
    }

    fn cfg_write(root: &mut PciRoot, dev: u32, reg: u32, v: u32) {
        root.write(0, &(0x8000_0000 | dev << 11 | reg << 2).to_le_bytes());
        root.write(4, &v.to_le_bytes());
    }

    fn root() -> (PciRoot, Bus, Arc<VmControl>) {
        let mmio = Bus::new();
        let control = Arc::new(VmControl::new().unwrap());
        (PciRoot::new(mmio.clone(), 8, control.clone()), mmio, control)
    }

    #[test]
    fn enumeration_sees_host_bridge_and_device_only() {
        let (mut r, _, _) = root();
        r.add(1, dummy()).unwrap();
        assert_eq!(cfg_read(&mut r, 0, 0), 0x0008_1b36);
        assert_eq!(cfg_read(&mut r, 0, 2) >> 8, 0x06_0000);
        assert_eq!(cfg_read(&mut r, 1, 0), 0x1042_1af4);
        assert_eq!(cfg_read(&mut r, 2, 0), 0xffff_ffff, "empty slot");
        // Function 1 doesn't exist.
        r.write(0, &(0x8000_0000u32 | 1 << 11 | 1 << 8).to_le_bytes());
        let mut b = [0u8; 4];
        r.read(4, &mut b);
        assert_eq!(u32::from_le_bytes(b), 0xffff_ffff);
    }

    #[test]
    fn interrupt_line_and_pin() {
        let (mut r, _, _) = root();
        let gsi = r.add(3, dummy()).unwrap();
        assert_eq!(gsi, pci_intx_gsi(3));
        let v = cfg_read(&mut r, 3, 15);
        assert_eq!(v & 0xff, gsi);
        assert_eq!((v >> 8) & 0xff, 1, "INTA#");
    }

    #[test]
    fn bar_sizing_and_relocation() {
        let (mut r, mmio, _) = root();
        let d = dummy();
        r.add(1, d.clone()).unwrap();
        let base = cfg_read(&mut r, 1, 4) as u64;
        assert_eq!(base, PCI_MMIO_START);
        let mut b = [0u8; 1];
        assert!(mmio.read(base + 0x10, &mut b));
        assert_eq!(b[0], 0x10);

        // Sizing probe.
        cfg_write(&mut r, 1, 4, 0xffff_ffff);
        assert_eq!(cfg_read(&mut r, 1, 4), !(0x4000 - 1) & !0xf);
        assert!(!mmio.read(base, &mut b), "unmapped while sizing");

        // Move it.
        let new = PCI_MMIO_START + 0x10_0000;
        cfg_write(&mut r, 1, 4, new as u32);
        assert_eq!(cfg_read(&mut r, 1, 4) as u64, new);
        assert!(!mmio.read(base, &mut b));
        assert!(mmio.write(new + 8, &[7]));
        assert_eq!(d.lock().unwrap().last_write, Some((0, 8, vec![7])));
    }

    #[test]
    fn read_only_fields_stay_put() {
        let (mut r, _, _) = root();
        r.add(1, dummy()).unwrap();
        cfg_write(&mut r, 1, 0, 0xdead_beef);
        assert_eq!(cfg_read(&mut r, 1, 0), 0x1042_1af4);
        // Byte write to the command register.
        r.write(0, &(0x8000_0000u32 | 1 << 11 | 1 << 2).to_le_bytes());
        r.write(4, &[0x07]);
        assert_eq!(cfg_read(&mut r, 1, 1) & 0xffff, 0x07);
    }

    #[test]
    fn capability_chain() {
        let mut c = ConfigSpace::new(1, 2, 0, 0, (0, 0));
        let a = c.add_capability(&[0x09, 0, 16, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let b = c.add_capability(&[0x09, 0, 20, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(c.read(13) & 0xff, a as u32);
        assert_ne!(c.read(1) & CAP_LIST, 0);
        assert_eq!((c.read(a / 4) >> 8) & 0xff, b as u32, "first points to second");
        assert_eq!((c.read(b / 4) >> 8) & 0xff, 0, "end of list");
    }

    #[test]
    fn reset_register() {
        let (mut r, _, control) = root();
        r.write(1, &[RESET_VALUE]);
        assert!(control.reset_requested());
    }
}
