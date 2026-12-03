//! Port-IO and MMIO buses: map address ranges to devices.
//!
//! A `Bus` is a cheap handle; clones share the same map, so a PCI BAR moved
//! by the guest is seen by every vCPU straight away.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

/// A device that answers reads and writes within its range.
/// `offset` is relative to the start of the range it was registered at.
pub trait BusDevice: Send {
    fn read(&mut self, offset: u64, data: &mut [u8]);
    fn write(&mut self, offset: u64, data: &[u8]);
}

pub type SharedDevice = Arc<Mutex<dyn BusDevice>>;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BusError {
    #[error("range {0:#x}+{1:#x} overlaps an existing device")]
    Overlap(u64, u64),
    #[error("zero-length range")]
    Empty,
}

type Map = BTreeMap<u64, (u64, SharedDevice)>;

#[derive(Default, Clone)]
pub struct Bus {
    devices: Arc<RwLock<Map>>,
}

impl Bus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, device: SharedDevice, base: u64, len: u64) -> Result<(), BusError> {
        if len == 0 {
            return Err(BusError::Empty);
        }
        let end = base.checked_add(len).ok_or(BusError::Overlap(base, len))?;
        let mut map = self.devices.write().unwrap();
        // Previous range must end before `base`; next range must start after `end`.
        if let Some((b, (l, _))) = map.range(..=base).next_back() {
            if b + l > base {
                return Err(BusError::Overlap(base, len));
            }
        }
        if let Some((b, _)) = map.range(base..).next() {
            if *b < end {
                return Err(BusError::Overlap(base, len));
            }
        }
        map.insert(base, (len, device));
        Ok(())
    }

    /// Remove whatever is registered at exactly `base`.
    pub fn remove(&self, base: u64) -> Option<SharedDevice> {
        self.devices.write().unwrap().remove(&base).map(|(_, d)| d)
    }

    fn find(&self, addr: u64) -> Option<(u64, SharedDevice)> {
        let map = self.devices.read().unwrap();
        let (base, (len, dev)) = map.range(..=addr).next_back()?;
        (addr < base + len).then(|| (addr - base, dev.clone()))
    }

    /// Returns false if nothing is mapped at `addr`.
    pub fn read(&self, addr: u64, data: &mut [u8]) -> bool {
        match self.find(addr) {
            Some((off, dev)) => {
                dev.lock().unwrap().read(off, data);
                true
            }
            None => false,
        }
    }

    pub fn write(&self, addr: u64, data: &[u8]) -> bool {
        match self.find(addr) {
            Some((off, dev)) => {
                dev.lock().unwrap().write(off, data);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo(Vec<(u64, Vec<u8>)>);
    impl BusDevice for Echo {
        fn read(&mut self, offset: u64, data: &mut [u8]) {
            data.fill(offset as u8);
        }
        fn write(&mut self, offset: u64, data: &[u8]) {
            self.0.push((offset, data.to_vec()));
        }
    }

    #[test]
    fn routes_by_range_with_relative_offsets() {
        let dev = Arc::new(Mutex::new(Echo(vec![])));
        let bus = Bus::new();
        bus.insert(dev.clone(), 0x3f8, 8).unwrap();
        let mut b = [0u8; 1];
        assert!(bus.read(0x3fd, &mut b));
        assert_eq!(b[0], 5);
        assert!(bus.write(0x3f8, &[0x41]));
        assert_eq!(dev.lock().unwrap().0, vec![(0, vec![0x41])]);
        assert!(!bus.read(0x400, &mut b));
        assert!(!bus.read(0x3f7, &mut b));
    }

    #[test]
    fn overlaps_are_rejected() {
        let bus = Bus::new();
        let d = || Arc::new(Mutex::new(Echo(vec![]))) as SharedDevice;
        bus.insert(d(), 0x100, 0x10).unwrap();
        assert!(bus.insert(d(), 0x108, 0x10).is_err());
        assert!(bus.insert(d(), 0xf8, 0x10).is_err());
        assert!(bus.insert(d(), 0x100, 1).is_err());
        assert!(bus.insert(d(), 0x110, 0x10).is_ok());
        assert!(bus.insert(d(), 0xf0, 0x10).is_ok());
        assert_eq!(bus.insert(d(), 0x200, 0), Err(BusError::Empty));
    }

    #[test]
    fn clones_share_the_map_and_remove_works() {
        let bus = Bus::new();
        let view = bus.clone();
        bus.insert(Arc::new(Mutex::new(Echo(vec![]))), 0x1000, 0x100)
            .unwrap();
        let mut b = [0u8; 1];
        assert!(view.read(0x1010, &mut b), "clone sees the insert");
        assert!(bus.remove(0x1000).is_some());
        assert!(!view.read(0x1010, &mut b), "clone sees the removal");
        assert!(bus.remove(0x1000).is_none());
    }
}
