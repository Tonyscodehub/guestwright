//! The Q35 chipset: the MCH host bridge (00:00.0, 8086:29C0), the ICH9 LPC
//! bridge (00:1f.0, 8086:2918), the PCI Express configuration window
//! (MMCONFIG), and the ICH9's SMI registers (APM_CNT at 0xB2, SMI_EN in the
//! PM block).
//!
//! OVMF's Secure Boot build needs this chipset: it keeps its variable code
//! in SMRAM (TSEG, at the top of low memory), which the MCH hides from
//! everything but System Management Mode once firmware closes and locks it.

use std::sync::{Arc, Mutex};

use super::{ConfigSpace, PciDevice, PciRoot};
use crate::devices::bus::BusDevice;

/// Where OVMF puts MMCONFIG on Q35 (PcdPciExpressBaseAddress), 256 buses.
pub const ECAM_BASE: u64 = 0xe000_0000;
pub const ECAM_SIZE: u64 = 0x1000_0000;
/// TSEG size we offer through the "extended TSEG" register, as QEMU does.
pub const TSEG_MB: u16 = 16;

// MCH registers (byte offsets).
const EXT_TSEG_MB: usize = 0x50;
const EXT_TSEG_QUERY: u16 = 0xffff;
const PCIEXBAR: usize = 0x60;
const SMBASE_CTL: usize = 0x9c;
const SMRAM: usize = 0x9d;
const ESMRAMC: usize = 0x9e;

const SMRAM_D_OPEN: u8 = 1 << 6;
const SMRAM_D_LCK: u8 = 1 << 4;
const SMRAM_G_SMRAME: u8 = 1 << 3;
const SMRAM_DEFAULT: u8 = 0x02; // C_BASE_SEG: compatible SMRAM at 0xA0000
const ESMRAMC_H_SMRAME: u8 = 1 << 7;
/// SM_CACHE, SM_L1, SM_L2: hard-wired to 1, which is how OVMF knows the
/// chipset has SMRAM at all.
const ESMRAMC_FIXED: u8 = 0x38;
const ESMRAMC_TSEG_SZ: u8 = 3 << 1;
const ESMRAMC_T_EN: u8 = 1 << 0;

/// What the MCH says about TSEG, for the VMM to apply to guest memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmramState {
    /// T_EN: TSEG is visible only in SMM.
    pub tseg_closed: bool,
    /// D_LCK: the SMRAM registers can't change until reset.
    pub locked: bool,
    pub tseg_mb: u16,
}

pub type SmramHook = Box<dyn FnMut(SmramState) + Send>;

fn byte(c: &ConfigSpace, off: usize) -> u8 {
    (c.read(off / 4) >> (8 * (off % 4))) as u8
}

fn set_byte(c: &mut ConfigSpace, off: usize, v: u8, wmask_byte: u8, keep_wmask: bool) {
    let reg = off / 4;
    let shift = 8 * (off % 4);
    let val = (c.read(reg) & !(0xff << shift)) | (v as u32) << shift;
    let mut wm = c.wmask(reg);
    if !keep_wmask {
        wm = (wm & !(0xff << shift)) | (wmask_byte as u32) << shift;
    }
    c.set_register(reg, val, wm);
}

/// 00:00.0 – the Q35 memory controller hub.
pub struct Mch {
    config: ConfigSpace,
    hook: Option<SmramHook>,
    last: Option<SmramState>,
}

impl Mch {
    pub fn new() -> Self {
        let mut config = ConfigSpace::new(0x8086, 0x29c0, 0x06_0000, 0x00, (0x1af4, 0x1100));
        // EXT_TSEG_MB (QEMU's extended TSEG) and GGC share a dword.
        config.set_register(EXT_TSEG_MB / 4, TSEG_MB as u32, 0xffff_ffff);
        // PCIEXBAR (low, high).
        config.set_register(PCIEXBAR / 4, 0, 0xf000_0007);
        config.set_register(PCIEXBAR / 4 + 1, 0, 0x0000_000f);
        // PAM0–6 and friends: plain storage.
        config.set_register(0x90 / 4, 0, 0xffff_ffff);
        config.set_register(0x94 / 4, 0, 0x00ff_ffff);
        // SMBASE_CTL (no default-SMBASE feature: it reads back what was written),
        // SMRAM, ESMRAMC.
        config.set_register(
            SMBASE_CTL / 4,
            (SMRAM_DEFAULT as u32) << 8 | (ESMRAMC_FIXED as u32) << 16,
            0x0087_78ff,
        );
        // GBSM, BGSM, TSEGMB, TOLUD.
        for r in [0xa4, 0xa8, 0xac, 0xb0] {
            config.set_register(r / 4, 0, 0xffff_ffff);
        }
        Self {
            config,
            hook: None,
            last: None,
        }
    }

    /// Called whenever TSEG's visibility or lock changes.
    pub fn set_hook(&mut self, hook: SmramHook) {
        self.hook = Some(hook);
        self.last = None;
        self.update();
    }

    pub fn state(&self) -> SmramState {
        let esmramc = byte(&self.config, ESMRAMC);
        let tseg_mb = match (esmramc & ESMRAMC_TSEG_SZ) >> 1 {
            0 => 1,
            1 => 2,
            2 => 8,
            _ => self.config.read(EXT_TSEG_MB / 4) as u16,
        };
        SmramState {
            tseg_closed: esmramc & ESMRAMC_T_EN != 0,
            locked: byte(&self.config, SMRAM) & SMRAM_D_LCK != 0,
            tseg_mb,
        }
    }

    fn update(&mut self) {
        let s = self.state();
        if self.last != Some(s) {
            self.last = Some(s);
            if let Some(h) = &mut self.hook {
                h(s);
            }
        }
    }

    /// The PCIEXBAR register: (base, enabled).
    pub fn pciexbar(&self) -> (u64, bool) {
        let lo = self.config.read(PCIEXBAR / 4);
        let hi = self.config.read(PCIEXBAR / 4 + 1);
        (((hi as u64) << 32) | (lo & 0xf000_0000) as u64, lo & 1 != 0)
    }
}

impl Default for Mch {
    fn default() -> Self {
        Self::new()
    }
}

impl PciDevice for Mch {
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
        match reg {
            r if r == EXT_TSEG_MB / 4 => {
                // Writing the query value makes it read back the size.
                let v = self.config.read(r);
                if v as u16 == EXT_TSEG_QUERY {
                    let wm = self.config.wmask(r);
                    self.config
                        .set_register(r, (v & 0xffff_0000) | TSEG_MB as u32, wm);
                }
            }
            r if r == PCIEXBAR / 4 => {
                let (base, on) = self.pciexbar();
                if on && base != ECAM_BASE {
                    log::warn!(
                        "Q35: firmware put MMCONFIG at {base:#x}; only {ECAM_BASE:#x} is decoded"
                    );
                }
            }
            r if r == SMBASE_CTL / 4 => {
                // ESMRAMC's cache bits are hard-wired.
                let e = byte(&self.config, ESMRAMC) | ESMRAMC_FIXED;
                set_byte(&mut self.config, ESMRAMC, e, 0, true);
                let smram = byte(&self.config, SMRAM);
                // D_OPEN is meaningless for TSEG-only SMRAM; G_SMRAME gates the rest.
                if smram & SMRAM_D_LCK != 0 {
                    // Locked until reset: SMRAM's D_OPEN/D_LCK/G_SMRAME and all
                    // of ESMRAMC become read-only, and T_EN stays set.
                    let e = byte(&self.config, ESMRAMC) | ESMRAMC_T_EN;
                    set_byte(&mut self.config, ESMRAMC, e, 0, false);
                    let s = smram & !SMRAM_D_OPEN;
                    set_byte(
                        &mut self.config,
                        SMRAM,
                        s,
                        0x20, /* D_CLS only */
                        false,
                    );
                }
                let _ = (SMRAM_G_SMRAME, ESMRAMC_H_SMRAME);
                self.update();
            }
            _ => {}
        }
    }
}

// ICH9 LPC registers.
const PMBASE: usize = 0x40;
const ACPI_CNTL: usize = 0x44;
const PIRQ_A_D: usize = 0x60;
const PIRQ_E_H: usize = 0x68;
const GEN_PMCON_1: usize = 0xa0;
const RCBA: usize = 0xf0;

/// 00:1f.0 – the ICH9 LPC (ISA) bridge. The legacy devices behind it are
/// emulated elsewhere; the ACPI PM block stays at PM_BASE (where OVMF puts
/// it anyway).
pub struct Lpc {
    config: ConfigSpace,
    pm_base: u16,
    smi: Option<Arc<Mutex<SmiState>>>,
}

const GEN_PMCON_1_SMI_LOCK: u32 = 1 << 4;

impl Lpc {
    /// `smi`: the SMI registers that GEN_PMCON_1.SMI_LOCK protects.
    pub fn new(pm_base: u16, smi: Option<Arc<Mutex<SmiState>>>) -> Self {
        let mut config = ConfigSpace::new(0x8086, 0x2918, 0x06_0100, 0x02, (0x1af4, 0x1100));
        config.set_multifunction();
        config.set_register(PMBASE / 4, pm_base as u32 | 1, 0xff80);
        config.set_register(ACPI_CNTL / 4, 0x80, 0xff);
        config.set_register(PIRQ_A_D / 4, 0x8080_8080, 0x8f8f_8f8f);
        config.set_register(PIRQ_E_H / 4, 0x8080_8080, 0x8f8f_8f8f);
        config.set_register(GEN_PMCON_1 / 4, 0, 0xffff_ffff);
        config.set_register(RCBA / 4, 0, 0xffff_c001);
        Self {
            config,
            pm_base,
            smi,
        }
    }
}

impl PciDevice for Lpc {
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
        if reg == GEN_PMCON_1 / 4 {
            let v = self.config.read(reg);
            if v & GEN_PMCON_1_SMI_LOCK != 0 {
                // Sticky until reset, and it freezes GBL_SMI_EN.
                let wm = self.config.wmask(reg) & !GEN_PMCON_1_SMI_LOCK;
                self.config.set_register(reg, v, wm);
                if let Some(s) = &self.smi {
                    s.lock().unwrap().locked = true;
                }
            }
        }
        if reg == PMBASE / 4 {
            let base = (self.config.read(reg) & 0xff80) as u16;
            if base != self.pm_base {
                log::warn!(
                    "Q35: guest moved the PM block to {base:#x}; it stays at {:#x}",
                    self.pm_base
                );
            }
        }
    }
}

/// MMCONFIG: PCI configuration space as memory, 4 KiB per function.
pub struct Ecam {
    pub root: Arc<Mutex<PciRoot>>,
}

impl Ecam {
    fn split(offset: u64) -> (u8, u8, u8, usize) {
        let bus = (offset >> 20) as u8;
        let dev = ((offset >> 15) & 0x1f) as u8;
        let func = ((offset >> 12) & 7) as u8;
        (bus, dev, func, (offset & 0xfff) as usize)
    }
}

impl BusDevice for Ecam {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let (bus, dev, func, off) = Self::split(offset);
        self.root
            .lock()
            .unwrap()
            .config_read(bus, dev, func, off, data);
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        let (bus, dev, func, off) = Self::split(offset);
        self.root
            .lock()
            .unwrap()
            .config_write(bus, dev, func, off, data);
    }
}

// SMI.
const SMI_EN_GBL: u32 = 1 << 0;
const SMI_EN_APMC: u32 = 1 << 5;
const SMI_STS_APM: u32 = 1 << 5;

/// Raises an SMI on the vCPUs.
pub trait SmiSink: Send + Sync {
    fn raise_smi(&self);
}

/// The ICH9 SMI state: APM_CNT/APM_STS (I/O 0xB2–0xB3) and SMI_EN/SMI_STS
/// (PM block + 0x30). A write to APM_CNT with APM SMIs enabled is how
/// firmware (and the OS, through firmware) enters SMM.
pub struct SmiState {
    apm_cnt: u8,
    apm_sts: u8,
    smi_en: u32,
    smi_sts: u32,
    /// GEN_PMCON_1.SMI_LOCK: GBL_SMI_EN can no longer change. OVMF checks
    /// this and refuses to go on without it.
    locked: bool,
    sink: Arc<dyn SmiSink>,
    pub raised: u64,
}

impl SmiState {
    pub fn new(sink: Arc<dyn SmiSink>) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            apm_cnt: 0,
            apm_sts: 0,
            smi_en: 0,
            smi_sts: 0,
            locked: false,
            sink,
            raised: 0,
        }))
    }

    fn apm_written(&mut self) {
        let on = self.smi_en & (SMI_EN_GBL | SMI_EN_APMC) == SMI_EN_GBL | SMI_EN_APMC;
        if self.raised < 8 {
            log::info!(
                "SMM: APM_CNT {:#04x} written{}",
                self.apm_cnt,
                if on {
                    ", SMI raised"
                } else {
                    " (SMIs not enabled)"
                }
            );
        }
        if on {
            self.smi_sts |= SMI_STS_APM;
            self.raised += 1;
            self.sink.raise_smi();
        }
    }
}

/// I/O 0xB2–0xB3.
pub struct Apm(pub Arc<Mutex<SmiState>>);

impl BusDevice for Apm {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let s = self.0.lock().unwrap();
        for (i, b) in data.iter_mut().enumerate() {
            *b = match offset + i as u64 {
                0 => s.apm_cnt,
                1 => s.apm_sts,
                _ => 0xff,
            };
        }
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        let mut s = self.0.lock().unwrap();
        for (i, &b) in data.iter().enumerate() {
            match offset + i as u64 {
                0 => {
                    s.apm_cnt = b;
                    s.apm_written();
                }
                1 => s.apm_sts = b,
                _ => {}
            }
        }
    }
}

/// PM block + 0x30: SMI_EN (dword), SMI_STS (dword, write 1 to clear).
pub struct SmiRegs(pub Arc<Mutex<SmiState>>);

impl BusDevice for SmiRegs {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let s = self.0.lock().unwrap();
        let regs = [s.smi_en.to_le_bytes(), s.smi_sts.to_le_bytes()].concat();
        for (i, b) in data.iter_mut().enumerate() {
            *b = regs.get(offset as usize + i).copied().unwrap_or(0);
        }
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        let mut s = self.0.lock().unwrap();
        for (i, &b) in data.iter().enumerate() {
            let o = offset as usize + i;
            let shift = 8 * (o % 4);
            match o / 4 {
                0 => {
                    let old = s.smi_en;
                    s.smi_en = (s.smi_en & !(0xff << shift)) | (b as u32) << shift;
                    if s.locked {
                        s.smi_en = (s.smi_en & !SMI_EN_GBL) | (old & SMI_EN_GBL);
                    }
                    if s.smi_en != old {
                        log::info!("SMM: SMI_EN {:#x}", s.smi_en);
                    }
                }
                1 => s.smi_sts &= !((b as u32) << shift),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn cfg_write(d: &mut dyn PciDevice, off: usize, data: &[u8]) {
        d.config_mut().write(off / 4, off % 4, data);
        d.config_written(off / 4);
    }

    fn rd8(d: &dyn PciDevice, off: usize) -> u8 {
        byte(d.config(), off)
    }

    #[test]
    fn ovmf_finds_extended_tseg_and_smram() {
        let mut m = Mch::new();
        assert_eq!(m.config().read(0), 0x29c0_8086);
        cfg_write(&mut m, EXT_TSEG_MB, &EXT_TSEG_QUERY.to_le_bytes());
        assert_eq!(m.config().read(EXT_TSEG_MB / 4) as u16, TSEG_MB);
        assert_eq!(rd8(&m, ESMRAMC) & 0x38, 0x38, "SMRAM present");
        // The default-SMBASE query reads back unchanged: feature absent.
        cfg_write(&mut m, SMBASE_CTL, &[0xff]);
        assert_eq!(rd8(&m, SMBASE_CTL), 0xff);
    }

    #[test]
    fn tseg_close_and_lock() {
        let mut m = Mch::new();
        let seen = Arc::new(Mutex::new(vec![]));
        let s2 = seen.clone();
        m.set_hook(Box::new(move |s| s2.lock().unwrap().push(s)));
        // OVMF: TSEG size "extended", T_EN, then G_SMRAME.
        let e = rd8(&m, ESMRAMC) | ESMRAMC_TSEG_SZ | ESMRAMC_T_EN;
        cfg_write(&mut m, ESMRAMC, &[e]);
        let v = (rd8(&m, SMRAM) & !SMRAM_D_LCK) | SMRAM_G_SMRAME;
        cfg_write(&mut m, SMRAM, &[v]);
        assert_eq!(
            m.state(),
            SmramState {
                tseg_closed: true,
                locked: false,
                tseg_mb: 16
            }
        );
        // Open, then close again, then lock.
        let v = rd8(&m, ESMRAMC) & !ESMRAMC_T_EN;
        cfg_write(&mut m, ESMRAMC, &[v]);
        assert!(!m.state().tseg_closed);
        let v = rd8(&m, ESMRAMC) | ESMRAMC_T_EN;
        cfg_write(&mut m, ESMRAMC, &[v]);
        let v = rd8(&m, SMRAM) | SMRAM_D_LCK;
        cfg_write(&mut m, SMRAM, &[v]);
        assert!(m.state().locked);
        // Locked: clearing T_EN or D_LCK does nothing.
        let v = rd8(&m, ESMRAMC) & !ESMRAMC_T_EN;
        cfg_write(&mut m, ESMRAMC, &[v]);
        cfg_write(&mut m, SMRAM, &[0]);
        assert_eq!(
            m.state(),
            SmramState {
                tseg_closed: true,
                locked: true,
                tseg_mb: 16
            }
        );
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.first().map(|s| s.tseg_closed),
            Some(false),
            "reported at hook-up"
        );
        assert!(
            seen.iter().filter(|s| !s.tseg_closed).count() >= 2,
            "the open was reported"
        );
        assert_eq!(
            seen.last().copied(),
            Some(SmramState {
                tseg_closed: true,
                locked: true,
                tseg_mb: 16
            })
        );
    }

    #[test]
    fn pciexbar_and_lpc() {
        let mut m = Mch::new();
        cfg_write(&mut m, PCIEXBAR + 4, &0u32.to_le_bytes());
        cfg_write(&mut m, PCIEXBAR, &(ECAM_BASE as u32 | 1).to_le_bytes());
        assert_eq!(m.pciexbar(), (ECAM_BASE, true));
        let mut l = Lpc::new(0x600, None);
        assert_eq!(l.config().read(0), 0x2918_8086);
        assert_eq!(l.config().read(PMBASE / 4), 0x601);
        cfg_write(&mut l, PMBASE, &0x600u32.to_le_bytes());
        assert_eq!(
            l.config().read(PMBASE / 4) & 0xff81,
            0x601,
            "I/O space bit stays"
        );
        cfg_write(&mut l, RCBA, &0xfed1_c001u32.to_le_bytes());
        assert_eq!(l.config().read(RCBA / 4), 0xfed1_c001);
    }

    struct Count(AtomicU32);
    impl SmiSink for Count {
        fn raise_smi(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn apm_writes_raise_an_smi_once_enabled() {
        let sink = Arc::new(Count(AtomicU32::new(0)));
        let st = SmiState::new(sink.clone());
        let (mut apm, mut regs) = (Apm(st.clone()), SmiRegs(st.clone()));
        apm.write(0, &[0x01]);
        assert_eq!(sink.0.load(Ordering::SeqCst), 0, "SMIs not enabled yet");
        regs.write(0, &(SMI_EN_GBL | SMI_EN_APMC).to_le_bytes());
        apm.write(0, &[0x01]);
        assert_eq!(sink.0.load(Ordering::SeqCst), 1);
        let mut b = [0u8; 4];
        regs.read(4, &mut b);
        assert_eq!(u32::from_le_bytes(b) & SMI_STS_APM, SMI_STS_APM);
        regs.write(4, &SMI_STS_APM.to_le_bytes());
        regs.read(4, &mut b);
        assert_eq!(u32::from_le_bytes(b), 0);
        let mut c = [0u8];
        apm.read(0, &mut c);
        assert_eq!(c[0], 1);
    }

    /// OVMF's SmmControl2Dxe: set SMI_EN, lock, then check GBL_SMI_EN can't
    /// be cleared (it stops dead if it can).
    #[test]
    fn smi_lock_freezes_gbl_smi_en() {
        let st = SmiState::new(Arc::new(Count(AtomicU32::new(0))));
        let mut regs = SmiRegs(st.clone());
        let mut lpc = Lpc::new(0x600, Some(st.clone()));
        let en = SMI_EN_GBL | SMI_EN_APMC;
        regs.write(0, &en.to_le_bytes());
        cfg_write(
            &mut lpc,
            GEN_PMCON_1,
            &(GEN_PMCON_1_SMI_LOCK as u16).to_le_bytes(),
        );
        regs.write(0, &(en & !SMI_EN_GBL).to_le_bytes());
        let mut b = [0u8; 4];
        regs.read(0, &mut b);
        assert_eq!(u32::from_le_bytes(b), en);
        // The lock itself can't be undone.
        cfg_write(&mut lpc, GEN_PMCON_1, &[0, 0]);
        assert_ne!(lpc.config().read(GEN_PMCON_1 / 4) & GEN_PMCON_1_SMI_LOCK, 0);
    }
}
