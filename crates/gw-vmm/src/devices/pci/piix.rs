//! The PIIX south bridge functions at 00:01: the ISA bridge (function 0) and
//! power management (function 3).
//!
//! OVMF finds the ACPI PM I/O block through the PIIX4 PM function's PMBA
//! register (0x40) and its enable bit PMREGMISC.PMIOSE (0x80). We start with
//! PMBA = PM_BASE and the block enabled, exactly as the FADT describes, so
//! firmware leaves it alone; if a guest does move it, the I/O window follows.

use super::{ConfigSpace, PciDevice};
use crate::devices::bus::{Bus, SharedDevice};
use crate::layout::PM_LEN;

const PMBA: usize = 0x40 / 4;
const PMREGMISC: usize = 0x80 / 4;
const PMBA_MASK: u32 = 0xffc0;
const PMIOSE: u32 = 1;

/// 00:01.0 – PIIX3 PCI-to-ISA bridge. Pure identity: the legacy devices
/// behind it (UART, RTC, PIC, PIT) are emulated elsewhere.
pub struct IsaBridge {
    config: ConfigSpace,
}

impl IsaBridge {
    pub fn new() -> Self {
        let mut config = ConfigSpace::new(0x8086, 0x7000, 0x06_0100, 0x00, (0x1af4, 0x1100));
        config.set_multifunction();
        Self { config }
    }
}

impl Default for IsaBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl PciDevice for IsaBridge {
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

/// 00:01.3 – PIIX4 power management.
pub struct PmFunction {
    config: ConfigSpace,
    io: Bus,
    pm: SharedDevice,
    mapped: Option<u16>,
}

impl PmFunction {
    /// `pm` is the ACPI PM register block; it's mapped at `base` on `io`.
    pub fn new(io: Bus, pm: SharedDevice, base: u16) -> Self {
        let mut config = ConfigSpace::new(0x8086, 0x7113, 0x06_8000, 0x03, (0x1af4, 0x1100));
        config.set_multifunction();
        // Bit 0 of PMBA reads 1: it's an I/O space base.
        config.set_register(PMBA, base as u32 | 1, PMBA_MASK);
        config.set_register(PMREGMISC, PMIOSE, PMIOSE);
        let mut f = Self {
            config,
            io,
            pm,
            mapped: None,
        };
        f.sync();
        f
    }

    /// Where the PM block should be, according to the registers.
    fn wanted(&self) -> Option<u16> {
        let enabled = self.config.read(PMREGMISC) & PMIOSE != 0;
        let base = (self.config.read(PMBA) & PMBA_MASK) as u16;
        (enabled && base != 0).then_some(base)
    }

    fn sync(&mut self) {
        let want = self.wanted();
        if want == self.mapped {
            return;
        }
        if let Some(old) = self.mapped.take() {
            self.io.remove(old as u64);
        }
        if let Some(base) = want {
            match self.io.insert(self.pm.clone(), base as u64, PM_LEN as u64) {
                Ok(()) => {
                    log::info!("ACPI PM block at I/O {base:#x}");
                    self.mapped = Some(base);
                }
                Err(e) => log::warn!("can't move the ACPI PM block to {base:#x}: {e}"),
            }
        }
    }

    pub fn base(&self) -> Option<u16> {
        self.mapped
    }
}

impl PciDevice for PmFunction {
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
    fn config_written(&mut self, reg: usize) {
        if reg == PMBA || reg == PMREGMISC {
            self.sync();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::bus::BusDevice;
    use std::sync::{Arc, Mutex};

    struct Marker;
    impl BusDevice for Marker {
        fn read(&mut self, _: u64, d: &mut [u8]) {
            d.fill(0x5a);
        }
        fn write(&mut self, _: u64, _: &[u8]) {}
    }

    #[test]
    fn starts_mapped_where_the_fadt_says() {
        let io = Bus::new();
        let f = PmFunction::new(io.clone(), Arc::new(Mutex::new(Marker)), 0x600);
        assert_eq!(f.base(), Some(0x600));
        assert_eq!(f.config().read(PMBA), 0x601);
        assert_eq!(
            f.config().read(PMREGMISC) & 1,
            1,
            "OVMF sees PMIOSE set and skips setup"
        );
        let mut b = [0u8];
        assert!(io.read(0x608, &mut b));
        assert_eq!(b[0], 0x5a);
    }

    #[test]
    fn follows_pmba_and_pmiose() {
        let io = Bus::new();
        let mut f = PmFunction::new(io.clone(), Arc::new(Mutex::new(Marker)), 0x600);
        f.config_mut().write(PMBA, 0, &0xb000u32.to_le_bytes());
        f.config_written(PMBA);
        assert_eq!(f.base(), Some(0xb000));
        assert_eq!(f.config().read(PMBA), 0xb001);
        let mut b = [0u8];
        assert!(!io.read(0x600, &mut b));
        assert!(io.read(0xb004, &mut b));

        f.config_mut().write(PMREGMISC, 0, &[0]);
        f.config_written(PMREGMISC);
        assert_eq!(f.base(), None);
        assert!(!io.read(0xb004, &mut b));
    }

    #[test]
    fn identities() {
        let isa = IsaBridge::new();
        assert_eq!(isa.config().read(0), 0x7000_8086);
        assert_eq!(isa.config().read(3) >> 16 & 0x80, 0x80, "multi-function");
        let pm = PmFunction::new(Bus::new(), Arc::new(Mutex::new(Marker)), 0x600);
        assert_eq!(pm.config().read(0), 0x7113_8086);
    }
}
