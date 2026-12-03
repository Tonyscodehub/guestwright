//! PCI: configuration space, the host bridge, and the root bus behind
//! configuration mechanism #1 (ports 0xCF8–0xCFF).
//!
//! Bus 0 only, function 0 only, 32-bit memory BARs. That's enough for
//! virtio-pci now and NVMe and display devices in phase 2.

pub mod ahci;
pub mod e1000;
pub mod piix;
pub mod q35;
pub mod virtio;

use std::sync::{Arc, Mutex, RwLock};

use super::bus::{Bus, BusDevice};
use crate::layout::{pci_intx_gsi, RESET_VALUE};
use crate::VmControl;

const CAP_LIST: u32 = 1 << 20; // status register bit 4, in dword 1
const FIRST_CAP: usize = 0x40;

/// A device's 256-byte type-0 configuration header plus capabilities.
pub struct ConfigSpace {
    regs: [u32; 64],
    wmask: [u32; 64],
    bar_sizes: [u32; 6],
    /// Which BARs are I/O space rather than memory.
    io_bars: [bool; 6],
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
        Self {
            regs,
            wmask,
            bar_sizes: [0; 6],
            io_bars: [false; 6],
            last_cap: None,
            next_cap: FIRST_CAP,
        }
    }

    /// A 32-bit non-prefetchable memory BAR. `size` must be a power of two ≥ 16.
    pub fn add_mem_bar(&mut self, index: usize, size: u32) {
        assert!(size.is_power_of_two() && size >= 16 && index < 6);
        self.bar_sizes[index] = size;
        self.wmask[4 + index] = !(size - 1) & !0xf;
    }

    /// An I/O space BAR (16-bit ports). `size` must be a power of two ≥ 4.
    pub fn add_io_bar(&mut self, index: usize, size: u32) {
        assert!(size.is_power_of_two() && size >= 4 && index < 6);
        self.bar_sizes[index] = size;
        self.io_bars[index] = true;
        self.regs[4 + index] = 1;
        self.wmask[4 + index] = !(size - 1) & 0xfffc;
    }

    /// All BARs: (index, size).
    pub fn bars(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.bar_sizes
            .iter()
            .enumerate()
            .filter(|(_, s)| **s != 0)
            .map(|(i, s)| (i, *s))
    }

    pub fn mem_bars(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.bars().filter(|(i, _)| !self.io_bars[*i])
    }

    pub fn io_bars(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.bars().filter(|(i, _)| self.io_bars[*i])
    }

    pub fn is_io_bar(&self, index: usize) -> bool {
        self.io_bars[index]
    }

    pub fn bar_address(&self, index: usize) -> u64 {
        let mask = if self.io_bars[index] { !0x3 } else { !0xf };
        (self.regs[4 + index] & mask) as u64
    }

    pub fn io_enabled(&self) -> bool {
        self.regs[1] & 0x1 != 0
    }

    /// A 32-bit prefetchable memory BAR (framebuffers).
    pub fn add_prefetchable_bar(&mut self, index: usize, size: u32) {
        self.add_mem_bar(index, size);
        self.regs[4 + index] |= 0x8;
    }

    pub fn set_bar_address(&mut self, index: usize, addr: u64) {
        // The low bits are type flags, not address.
        let flags = if self.io_bars[index] { 0x3 } else { 0xf };
        self.regs[4 + index] = ((addr as u32) & !flags) | (self.regs[4 + index] & flags);
    }

    /// INTA#, and the interrupt line value firmware would have written.
    pub fn set_interrupt(&mut self, line: u8) {
        self.regs[15] = line as u32 | 1 << 8;
        self.wmask[15] = 0xff;
    }

    /// Mark this function as part of a multi-function device (header type bit 7).
    pub fn set_multifunction(&mut self) {
        self.regs[3] |= 0x80 << 16;
    }

    /// Set a device-specific register and which of its bits the guest may change.
    pub fn set_register(&mut self, reg: usize, value: u32, writable: u32) {
        self.regs[reg] = value;
        self.wmask[reg] = writable;
    }

    pub fn memory_enabled(&self) -> bool {
        self.regs[1] & 0x2 != 0
    }

    /// Append a capability (`bytes[0]` is the ID; byte 1, "next", is filled
    /// in). Returns its offset.
    pub fn add_capability(&mut self, bytes: &[u8]) -> usize {
        let off = self.next_cap;
        assert!(
            off + bytes.len() <= 256,
            "capabilities overflow config space"
        );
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

    /// Which bits of dword `reg` the guest may change.
    pub fn wmask(&self, reg: usize) -> u32 {
        self.wmask.get(reg).copied().unwrap_or(0)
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
        (4..10)
            .contains(&reg)
            .then(|| reg - 4)
            .filter(|_| self.regs[reg] != old)
    }
}

/// A PCI function: configuration space plus its BARs.
pub trait PciDevice: Send {
    fn config(&self) -> &ConfigSpace;
    fn config_mut(&mut self) -> &mut ConfigSpace;
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]);
    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]);
    /// Called after the guest writes configuration dword `reg`.
    fn config_written(&mut self, _reg: usize) {}
}

pub type SharedPci = Arc<Mutex<dyn PciDevice>>;

/// The host bridge at 00:00.0: an Intel 440FX, which is what OVMF (and
/// Windows) expect of a QEMU-style PC.
pub struct HostBridge {
    config: ConfigSpace,
}

impl HostBridge {
    pub fn new() -> Self {
        Self {
            config: ConfigSpace::new(0x8086, 0x1237, 0x06_0000, 0x02, (0x1af4, 0x1100)),
        }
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

/// Decodes the whole 32-bit PCI memory window: each access goes to the
/// function whose (enabled) BAR contains it, like real PCI devices decoding
/// their own addresses. Firmware can move BARs in any order, including
/// briefly overlapping, without anything going missing.
struct MemDecoder {
    functions: Arc<RwLock<Vec<SharedPci>>>,
    base: u64,
}

impl MemDecoder {
    fn find(&self, addr: u64) -> Option<(SharedPci, usize, u64)> {
        let fns = self.functions.read().unwrap();
        for f in fns.iter() {
            let d = f.lock().unwrap();
            let c = d.config();
            if !c.memory_enabled() {
                continue;
            }
            for (bar, size) in c.mem_bars() {
                let start = c.bar_address(bar);
                if start != 0 && addr >= start && addr < start + size as u64 {
                    return Some((f.clone(), bar, addr - start));
                }
            }
        }
        None
    }
}

impl BusDevice for MemDecoder {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match self.find(self.base + offset) {
            Some((dev, bar, off)) => dev.lock().unwrap().bar_read(bar, off, data),
            None => data.fill(0xff),
        }
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        if let Some((dev, bar, off)) = self.find(self.base + offset) {
            dev.lock().unwrap().bar_write(bar, off, data);
        }
    }
}

/// Decodes the PCI I/O port window the same way MemDecoder does memory.
struct IoDecoder {
    functions: Arc<RwLock<Vec<SharedPci>>>,
    base: u64,
}

impl IoDecoder {
    fn find(&self, port: u64) -> Option<(SharedPci, usize, u64)> {
        let fns = self.functions.read().unwrap();
        for f in fns.iter() {
            let d = f.lock().unwrap();
            let c = d.config();
            if !c.io_enabled() {
                continue;
            }
            for (bar, size) in c.io_bars() {
                let start = c.bar_address(bar);
                if start != 0 && port >= start && port < start + size as u64 {
                    return Some((f.clone(), bar, port - start));
                }
            }
        }
        None
    }
}

impl BusDevice for IoDecoder {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match self.find(self.base + offset) {
            Some((dev, bar, off)) => dev.lock().unwrap().bar_read(bar, off, data),
            None => data.fill(0xff),
        }
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        if let Some((dev, bar, off)) = self.find(self.base + offset) {
            dev.lock().unwrap().bar_write(bar, off, data);
        }
    }
}

/// Where PCI I/O BARs go: OVMF uses 0xC000 up on a PC and 0x6000 up on
/// Q35; this covers both.
pub const PCI_IO_WINDOW: (u64, u64) = (0x6000, 0x10000);

/// Bus 0 behind ports 0xCF8–0xCFF. Also owns the reset control register at 0xCF9.
pub struct PciRoot {
    address: u32,
    slots: Vec<[Option<SharedPci>; 8]>,
    functions: Arc<RwLock<Vec<SharedPci>>>,
    window: (u64, u64),
    next_mmio: u64,
    next_io: u64,
    control: Arc<VmControl>,
}

#[derive(Debug, thiserror::Error)]
pub enum PciError {
    #[error("PCI {0:02x}.{1} is taken or out of range")]
    Slot(u8, u8),
    #[error("out of PCI memory space")]
    NoSpace,
    #[error("PCI memory window: {0}")]
    Window(String),
}

impl PciRoot {
    /// `window` is the 32-bit memory range BARs may live in; it's claimed on
    /// `mmio` as a whole.
    pub fn new(
        mmio: Bus,
        slots: u8,
        window: (u64, u64),
        control: Arc<VmControl>,
    ) -> Result<Self, PciError> {
        Self::with_host(
            mmio,
            slots,
            window,
            control,
            Arc::new(Mutex::new(HostBridge::new())),
        )
    }

    /// As `new`, with `host` at 00:00.0 (the Q35 MCH, say) instead of the 440FX.
    pub fn with_host(
        mmio: Bus,
        slots: u8,
        window: (u64, u64),
        control: Arc<VmControl>,
        host: SharedPci,
    ) -> Result<Self, PciError> {
        let functions = Arc::new(RwLock::new(vec![]));
        let decoder = Arc::new(Mutex::new(MemDecoder {
            functions: functions.clone(),
            base: window.0,
        }));
        mmio.insert(decoder, window.0, window.1 - window.0)
            .map_err(|e| PciError::Window(e.to_string()))?;
        let mut root = Self {
            address: 0,
            slots: (0..slots).map(|_| Default::default()).collect(),
            functions,
            window,
            next_mmio: window.0,
            next_io: PCI_IO_WINDOW.0,
            control,
        };
        root.add(0, host)?;
        Ok(root)
    }

    /// Claim the PCI I/O window on `io` for devices with I/O BARs.
    pub fn attach_io(&self, io: &Bus) -> Result<(), PciError> {
        let decoder = Arc::new(Mutex::new(IoDecoder {
            functions: self.functions.clone(),
            base: PCI_IO_WINDOW.0,
        }));
        io.insert(decoder, PCI_IO_WINDOW.0, PCI_IO_WINDOW.1 - PCI_IO_WINDOW.0)
            .map_err(|e| PciError::Window(e.to_string()))
    }

    /// Plug `dev` into function 0 of `slot`. Returns its INTx GSI.
    pub fn add(&mut self, slot: u8, dev: SharedPci) -> Result<u32, PciError> {
        self.add_function(slot, 0, dev)
    }

    /// Plug `dev` in at `slot`.`func`: assign its BARs (as firmware would)
    /// and wire INTA# to the slot's GSI. Returns that GSI.
    pub fn add_function(&mut self, slot: u8, func: u8, dev: SharedPci) -> Result<u32, PciError> {
        let free = self
            .slots
            .get(slot as usize)
            .and_then(|s| s.get(func as usize))
            .is_some_and(|f| f.is_none());
        if !free {
            return Err(PciError::Slot(slot, func));
        }
        let gsi = pci_intx_gsi(slot);
        {
            let mut d = dev.lock().unwrap();
            let io_bars: Vec<(usize, u32)> = d.config().io_bars().collect();
            for (bar, size) in io_bars {
                let base = self.next_io.next_multiple_of(size as u64);
                if base + size as u64 > PCI_IO_WINDOW.1 {
                    return Err(PciError::NoSpace);
                }
                self.next_io = base + size as u64;
                d.config_mut().set_bar_address(bar, base);
            }
            let bars: Vec<(usize, u32)> = d.config().mem_bars().collect();
            for (bar, size) in bars {
                let base = self.next_mmio.next_multiple_of(size as u64);
                if base + size as u64 > self.window.1 {
                    return Err(PciError::NoSpace);
                }
                self.next_mmio = base + size as u64;
                d.config_mut().set_bar_address(bar, base);
            }
            // Devices with registers to service get INTA#; bridges get none.
            if slot != 0 && d.config().bars().count() > 0 {
                d.config_mut().set_interrupt(gsi as u8);
            }
            // Firmware leaves I/O and memory decoding and bus mastering on.
            d.config_mut().write(1, 0, &[0x07]);
            // Let the device react to its initial placement (e.g. map a framebuffer).
            d.config_written(1);
            d.config_written(4);
        }
        self.functions.write().unwrap().push(dev.clone());
        self.slots[slot as usize][func as usize] = Some(dev);
        Ok(gsi)
    }

    fn function(&self, bus: u8, dev: u8, func: u8) -> Option<&SharedPci> {
        if bus != 0 {
            return None;
        }
        self.slots.get(dev as usize)?.get(func as usize)?.as_ref()
    }

    /// Read configuration space at byte `offset` of 00:`dev`.`func` (for
    /// MMCONFIG; bytes past the 256 we have read as 0, so there are no
    /// extended capabilities).
    pub fn config_read(&self, bus: u8, dev: u8, func: u8, offset: usize, data: &mut [u8]) {
        let Some(f) = self.function(bus, dev, func) else {
            data.fill(0xff);
            return;
        };
        let f = f.lock().unwrap();
        for (i, b) in data.iter_mut().enumerate() {
            let o = offset + i;
            *b = if o < 256 {
                (f.config().read(o / 4) >> (8 * (o % 4))) as u8
            } else {
                0
            };
        }
    }

    pub fn config_write(&self, bus: u8, dev: u8, func: u8, offset: usize, data: &[u8]) {
        let Some(f) = self.function(bus, dev, func) else {
            return;
        };
        if offset >= 256 {
            return;
        }
        let mut f = f.lock().unwrap();
        // Split at dword boundaries.
        let mut done = 0;
        while done < data.len() {
            let o = offset + done;
            let n = (4 - o % 4).min(data.len() - done);
            let _ = f.config_mut().write(o / 4, o % 4, &data[done..done + n]);
            f.config_written(o / 4);
            done += n;
        }
    }

    fn target(&self) -> Option<(usize, usize, usize)> {
        let a = self.address;
        let enabled = a & 0x8000_0000 != 0;
        let bus = (a >> 16) & 0xff;
        let dev = ((a >> 11) & 0x1f) as usize;
        let func = ((a >> 8) & 0x7) as usize;
        let reg = ((a >> 2) & 0x3f) as usize;
        (enabled && bus == 0 && dev < self.slots.len() && self.slots[dev][func].is_some())
            .then_some((dev, func, reg))
    }
}

impl BusDevice for PciRoot {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match offset {
            0..=3 if data.len() == 4 && offset == 0 => {
                data.copy_from_slice(&self.address.to_le_bytes())
            }
            0..=3 => data.fill(0),
            _ => {
                let off = (offset - 4) as usize;
                let v = match self.target() {
                    Some((dev, func, reg)) => self.slots[dev][func]
                        .as_ref()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .config()
                        .read(reg),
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
                let Some((dev, func, reg)) = self.target() else {
                    return;
                };
                let mut d = self.slots[dev][func].as_ref().unwrap().lock().unwrap();
                // BAR moves need nothing more: the decoder reads BARs live.
                let _ = d.config_mut().write(reg, off, data);
                d.config_written(reg);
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
        Arc::new(Mutex::new(Dummy {
            config,
            last_write: None,
        }))
    }

    #[test]
    fn io_bars_are_placed_and_decoded() {
        let (mut root, _mmio, _control) = root();
        let io = Bus::new();
        // 00:01.2
        let addr = |reg: u32| (0x8000_0000u32 | 1 << 11 | 2 << 8 | reg << 2).to_le_bytes();
        let fn_read = |root: &mut PciRoot, reg: u32| {
            root.write(0, &addr(reg));
            let mut b = [0u8; 4];
            root.read(4, &mut b);
            u32::from_le_bytes(b)
        };
        let fn_write = |root: &mut PciRoot, reg: u32, v: u32| {
            root.write(0, &addr(reg));
            root.write(4, &v.to_le_bytes());
        };
        let mut config = ConfigSpace::new(0x8086, 0x7020, 0x0c_0300, 1, (0x1af4, 0x1100));
        config.add_io_bar(4, 32);
        let dev = Arc::new(Mutex::new(Dummy {
            config,
            last_write: None,
        }));
        root.add_function(1, 2, dev.clone()).unwrap();
        root.attach_io(&io).unwrap();
        // Placed at the bottom of the window, with the I/O flag kept.
        let bar = fn_read(&mut root, 4 + 4);
        assert_eq!(bar, PCI_IO_WINDOW.0 as u32 | 1);
        // Sizing: all ones reads back the size mask and the flag.
        fn_write(&mut root, 8, 0xffff_ffff);
        assert_eq!(fn_read(&mut root, 8), 0xffe1);
        // Firmware moves it; the decoder follows.
        fn_write(&mut root, 8, 0xd020);
        let mut b = [0u8; 1];
        assert!(io.read(0xd025, &mut b));
        assert_eq!(b[0], 4 << 4 | 5);
        io.write(0xd02c, &[9]);
        assert_eq!(dev.lock().unwrap().last_write, Some((4, 0xc, vec![9])));
        // Outside the BAR: nothing there.
        io.read(0xd040, &mut b);
        assert_eq!(b[0], 0xff);
        // I/O decoding off: gone.
        fn_write(&mut root, 1, 0x0006);
        io.read(0xd025, &mut b);
        assert_eq!(b[0], 0xff);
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

    const WIN: (u64, u64) = (0x8000_0000, 0xfec0_0000);

    fn root() -> (PciRoot, Bus, Arc<VmControl>) {
        let mmio = Bus::new();
        let control = Arc::new(VmControl::new().unwrap());
        (
            PciRoot::new(mmio.clone(), 8, WIN, control.clone()).unwrap(),
            mmio,
            control,
        )
    }

    #[test]
    fn enumeration_sees_host_bridge_and_device_only() {
        let (mut r, _, _) = root();
        r.add(1, dummy()).unwrap();
        assert_eq!(cfg_read(&mut r, 0, 0), 0x1237_8086, "i440FX");
        assert_eq!(cfg_read(&mut r, 0, 2) >> 8, 0x06_0000);
        assert_eq!(cfg_read(&mut r, 1, 0), 0x1042_1af4);
        assert_eq!(cfg_read(&mut r, 2, 0), 0xffff_ffff, "empty slot");
        // Function 1 doesn't exist.
        r.write(0, &(0x8000_0000u32 | 1 << 11 | 1 << 8).to_le_bytes());
        let mut b = [0u8; 4];
        r.read(4, &mut b);
        assert_eq!(u32::from_le_bytes(b), 0xffff_ffff);
        // But function 3 can be added.
        r.add_function(1, 3, dummy()).unwrap();
        r.write(0, &(0x8000_0000u32 | 1 << 11 | 3 << 8).to_le_bytes());
        r.read(4, &mut b);
        assert_eq!(u32::from_le_bytes(b), 0x1042_1af4);
        assert!(r.add_function(1, 3, dummy()).is_err());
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
        assert_eq!(base, WIN.0);
        let mut b = [0u8; 1];
        assert!(mmio.read(base + 0x10, &mut b));
        assert_eq!(b[0], 0x10);

        // Sizing probe.
        cfg_write(&mut r, 1, 4, 0xffff_ffff);
        assert_eq!(cfg_read(&mut r, 1, 4), !(0x4000 - 1) & !0xf);
        mmio.read(base, &mut b);
        assert_eq!(b[0], 0xff, "nothing decodes there while sizing");

        // Move it.
        let new = WIN.0 + 0x10_0000;
        cfg_write(&mut r, 1, 4, new as u32);
        assert_eq!(cfg_read(&mut r, 1, 4) as u64, new);
        mmio.read(base, &mut b);
        assert_eq!(b[0], 0xff);
        assert!(mmio.write(new + 8, &[7]));
        assert_eq!(d.lock().unwrap().last_write, Some((0, 8, vec![7])));
    }

    /// What OVMF did on Tony's machine: move device B onto device A's
    /// address first, then move A away. Both must end up reachable.
    #[test]
    fn transient_bar_overlap_resolves() {
        let (mut r, mmio, _) = root();
        let a = dummy();
        let b = dummy();
        r.add(3, a.clone()).unwrap();
        r.add(4, b.clone()).unwrap();
        let a_base = cfg_read(&mut r, 3, 4) as u64;
        cfg_write(&mut r, 4, 4, a_base as u32); // B onto A
        let elsewhere = WIN.0 + 0x20_0000;
        cfg_write(&mut r, 3, 4, elsewhere as u32); // A away
        mmio.write(a_base + 1, &[0xbb]);
        mmio.write(elsewhere + 1, &[0xaa]);
        assert_eq!(b.lock().unwrap().last_write, Some((0, 1, vec![0xbb])));
        assert_eq!(a.lock().unwrap().last_write, Some((0, 1, vec![0xaa])));
    }

    #[test]
    fn memory_decode_can_be_disabled() {
        let (mut r, mmio, _) = root();
        let d = dummy();
        r.add(3, d.clone()).unwrap();
        let base = cfg_read(&mut r, 3, 4) as u64;
        cfg_write(&mut r, 3, 1, 0); // command: memory off
        mmio.write(base, &[1]);
        assert_eq!(d.lock().unwrap().last_write, None);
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
    fn prefetchable_flag_survives_relocation() {
        let mut c = ConfigSpace::new(1, 2, 0, 0, (0, 0));
        c.add_prefetchable_bar(0, 1 << 24);
        c.set_bar_address(0, 0xc100_0000);
        assert_eq!(c.read(4), 0xc100_0008);
        c.write(4, 0, &0xffff_ffffu32.to_le_bytes());
        assert_eq!(c.read(4), 0xff00_0008, "size probe keeps the flag");
        assert_eq!(c.bar_address(0), 0xff00_0000);
    }

    #[test]
    fn capability_chain() {
        let mut c = ConfigSpace::new(1, 2, 0, 0, (0, 0));
        let a = c.add_capability(&[0x09, 0, 16, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let b = c.add_capability(&[
            0x09, 0, 20, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        assert_eq!(c.read(13) & 0xff, a as u32);
        assert_ne!(c.read(1) & CAP_LIST, 0);
        assert_eq!(
            (c.read(a / 4) >> 8) & 0xff,
            b as u32,
            "first points to second"
        );
        assert_eq!((c.read(b / 4) >> 8) & 0xff, 0, "end of list");
    }

    #[test]
    fn reset_register() {
        let (mut r, _, control) = root();
        r.write(1, &[RESET_VALUE]);
        assert!(control.reset_requested());
    }
}
