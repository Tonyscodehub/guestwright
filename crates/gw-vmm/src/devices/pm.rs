//! ACPI fixed-hardware power management: PM1 event and control registers,
//! the PM timer, and the power button.
//!
//! Register block at `PM_BASE` (see the FADT):
//!   +0  PM1_STS  (16-bit, write 1 to clear)
//!   +2  PM1_EN   (16-bit)
//!   +4  PM1_CNT  (16-bit) – SCI_EN always set; SLP_TYP/SLP_EN for sleep and soft-off
//!   +8  PM_TMR   (32-bit read, 24 bits significant, 3.579545 MHz)

use std::sync::Arc;
use std::time::Instant;

use super::bus::BusDevice;
use super::irq::LevelIrq;
use crate::acpi::SLP_TYP_S5;
use crate::VmControl;

pub const PWRBTN: u16 = 1 << 8;
const SCI_EN: u16 = 1 << 0;
const SLP_EN: u16 = 1 << 13;
const PM_TIMER_HZ: u128 = 3_579_545;

pub struct PowerManagement {
    sts: u16,
    en: u16,
    cnt: u16,
    start: Instant,
    sci: Arc<LevelIrq>,
    control: Arc<VmControl>,
}

impl PowerManagement {
    pub fn new(sci: Arc<LevelIrq>, control: Arc<VmControl>) -> Self {
        Self {
            sts: 0,
            en: 0,
            cnt: SCI_EN,
            start: Instant::now(),
            sci,
            control,
        }
    }

    /// Is the SCI line still wanted?
    pub fn sci_pending(&self) -> bool {
        self.sts & self.en != 0
    }

    /// Press the virtual power button. The guest's ACPI driver sees it and,
    /// normally, shuts down cleanly. Returns false if the guest hasn't
    /// enabled the power button event (no ACPI driver listening yet).
    pub fn press_power_button(&mut self) -> bool {
        self.sts |= PWRBTN;
        if self.en & PWRBTN != 0 {
            self.sci.raise();
            true
        } else {
            false
        }
    }

    fn timer(&self) -> u32 {
        let ticks = self.start.elapsed().as_nanos() * PM_TIMER_HZ / 1_000_000_000;
        (ticks & 0x00ff_ffff) as u32
    }

    fn reg_byte(&self, off: u64) -> u8 {
        let w = |v: u16, i: u64| (v >> (8 * i)) as u8;
        match off {
            0 | 1 => w(self.sts, off),
            2 | 3 => w(self.en, off - 2),
            4 | 5 => w(self.cnt | SCI_EN, off - 4),
            8..=11 => (self.timer() >> (8 * (off - 8))) as u8,
            _ => 0,
        }
    }
}

impl BusDevice for PowerManagement {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        for (i, b) in data.iter_mut().enumerate() {
            *b = self.reg_byte(offset + i as u64);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        // Assemble per-register 16-bit values from whatever width was used.
        let mut sts_clear = 0u16;
        let mut en: Option<u16> = None;
        let mut cnt: Option<u16> = None;
        for (i, &b) in data.iter().enumerate() {
            let off = offset + i as u64;
            let shift = 8 * (off % 2);
            match off {
                0 | 1 => sts_clear |= (b as u16) << shift,
                2 | 3 => {
                    let v = en.unwrap_or(self.en);
                    en = Some((v & !(0xff << shift)) | ((b as u16) << shift));
                }
                4 | 5 => {
                    let v = cnt.unwrap_or(self.cnt);
                    cnt = Some((v & !(0xff << shift)) | ((b as u16) << shift));
                }
                _ => {}
            }
        }
        self.sts &= !sts_clear;
        if let Some(v) = en {
            self.en = v;
            if self.sci_pending() {
                self.sci.raise();
            }
        }
        if let Some(v) = cnt {
            let slp_typ = (v >> 10) & 7;
            if v & SLP_EN != 0 {
                if slp_typ == SLP_TYP_S5 {
                    log::info!("guest powered off (ACPI S5)");
                    self.control.request_stop();
                } else {
                    log::warn!("guest asked for unsupported sleep state SLP_TYP={slp_typ}");
                }
            }
            // SLP_EN is write-only.
            self.cnt = (v & !SLP_EN) | SCI_EN;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pm() -> (PowerManagement, Arc<VmControl>) {
        let control = Arc::new(VmControl::new().unwrap());
        (
            PowerManagement::new(Arc::new(LevelIrq::disconnected()), control.clone()),
            control,
        )
    }

    fn rd16(p: &mut PowerManagement, off: u64) -> u16 {
        let mut b = [0u8; 2];
        p.read(off, &mut b);
        u16::from_le_bytes(b)
    }

    #[test]
    fn poweroff_via_s5() {
        let (mut p, control) = pm();
        // Linux writes SLP_TYP first, then SLP_TYP|SLP_EN.
        p.write(4, &(SLP_TYP_S5 << 10).to_le_bytes());
        assert!(!control.should_exit());
        p.write(4, &((SLP_TYP_S5 << 10) | SLP_EN).to_le_bytes());
        assert!(control.stop_requested());
    }

    #[test]
    fn sci_en_always_reads_set() {
        let (mut p, _) = pm();
        assert_eq!(rd16(&mut p, 4) & SCI_EN, SCI_EN);
        p.write(4, &0u16.to_le_bytes());
        assert_eq!(rd16(&mut p, 4) & SCI_EN, SCI_EN);
    }

    #[test]
    fn power_button_needs_enable_and_clears_on_write() {
        let (mut p, _) = pm();
        assert!(!p.press_power_button(), "no driver has enabled it yet");
        assert_eq!(rd16(&mut p, 0) & PWRBTN, PWRBTN);
        p.write(0, &PWRBTN.to_le_bytes());
        assert_eq!(rd16(&mut p, 0) & PWRBTN, 0);

        p.write(2, &PWRBTN.to_le_bytes());
        assert!(p.press_power_button());
        assert!(p.sci_pending());
        p.write(0, &PWRBTN.to_le_bytes());
        assert!(!p.sci_pending());
    }

    #[test]
    fn dword_access_to_the_event_block() {
        let (mut p, _) = pm();
        // Enable via a 32-bit write covering STS (low) and EN (high).
        p.write(0, &((PWRBTN as u32) << 16).to_le_bytes());
        let mut b = [0u8; 4];
        p.read(0, &mut b);
        assert_eq!(u32::from_le_bytes(b) >> 16, PWRBTN as u32);
    }

    #[test]
    fn timer_advances_and_is_24_bit() {
        let (mut p, _) = pm();
        let mut a = [0u8; 4];
        p.read(8, &mut a);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let mut b = [0u8; 4];
        p.read(8, &mut b);
        let (a, b) = (u32::from_le_bytes(a), u32::from_le_bytes(b));
        assert!(
            b.wrapping_sub(a) & 0xff_ffff >= 17_000,
            "~3.58 MHz over 5 ms"
        );
        assert_eq!(b & 0xff00_0000, 0);
    }
}
