//! An Intel 82540EM gigabit network card (8086:100E), the "e1000".
//!
//! Windows (every version up to 11) and Linux have drivers for it built in,
//! so a guest gets a network connection during setup with nothing extra to
//! install. Frames go to and from a `NetBackend` (passt, normally).
//!
//! BAR0 (128 KiB memory): registers. BAR1 (64 bytes I/O): IOADDR/IODATA,
//! an indirect window onto the same registers.

use std::collections::VecDeque;
use std::sync::Arc;

use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use super::{ConfigSpace, PciDevice};
use crate::devices::irq::LevelIrq;

pub const MMIO_SIZE: u32 = 0x20000;
const IO_SIZE: u32 = 0x40;

// Registers (byte offsets in BAR0).
const CTRL: usize = 0x0000;
const STATUS: usize = 0x0008;
const EECD: usize = 0x0010;
const EERD: usize = 0x0014;
const MDIC: usize = 0x0020;
const VET: usize = 0x0038;
const ICR: usize = 0x00c0;
const ICS: usize = 0x00c8;
const IMS: usize = 0x00d0;
const IMC: usize = 0x00d8;
const RCTL: usize = 0x0100;
const TCTL: usize = 0x0400;
const LEDCTL: usize = 0x0e00;
const PBA: usize = 0x1000;
const RDBAL: usize = 0x2800;
const RDBAH: usize = 0x2804;
const RDLEN: usize = 0x2808;
const RDH: usize = 0x2810;
const RDT: usize = 0x2818;
const TDBAL: usize = 0x3800;
const TDBAH: usize = 0x3804;
const TDLEN: usize = 0x3808;
const TDH: usize = 0x3810;
const TDT: usize = 0x3818;
const STATS_START: usize = 0x4000;
const STATS_END: usize = 0x4100;
const GPRC: usize = 0x4074;
const GPTC: usize = 0x4080;
const GORCL: usize = 0x4088;
const GOTCL: usize = 0x4090;
const TPR: usize = 0x40d0;
const TPT: usize = 0x40d4;
const RA: usize = 0x5400;

const CTRL_SLU: u32 = 1 << 6;
const CTRL_RST: u32 = 1 << 26;
const CTRL_VME: u32 = 1 << 30;
const CTRL_PHY_RST: u32 = 1 << 31;

const STATUS_FD: u32 = 1 << 0;
const STATUS_LU: u32 = 1 << 1;
const STATUS_BASE: u32 = 0x8008_0780; // 1000 Mb/s, GIO master enabled, …

const EECD_SK: u32 = 1 << 0;
const EECD_CS: u32 = 1 << 1;
const EECD_DI: u32 = 1 << 2;
const EECD_DO: u32 = 1 << 3;
const EECD_FWE: u32 = 3 << 4;
const EECD_REQ: u32 = 1 << 6;
const EECD_GNT: u32 = 1 << 7;
const EECD_PRES: u32 = 1 << 8;

const EERD_START: u32 = 1 << 0;
const EERD_DONE: u32 = 1 << 4;

const MDIC_OP_WRITE: u32 = 1 << 26;
const MDIC_OP_READ: u32 = 2 << 26;
const MDIC_READY: u32 = 1 << 28;
const MDIC_INT: u32 = 1 << 29;
const MDIC_ERROR: u32 = 1 << 30;

// Interrupt causes.
const ICR_TXDW: u32 = 1 << 0;
const ICR_TXQE: u32 = 1 << 1;
const ICR_LSC: u32 = 1 << 2;
const ICR_RXDMT0: u32 = 1 << 4;
const ICR_RXO: u32 = 1 << 6;
const ICR_RXT0: u32 = 1 << 7;
const ICR_MDAC: u32 = 1 << 9;
const ICR_ASSERTED: u32 = 1 << 31;

const RCTL_EN: u32 = 1 << 1;
const RCTL_UPE: u32 = 1 << 3;
const RCTL_MPE: u32 = 1 << 4;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_BSEX: u32 = 1 << 25;
const RCTL_SECRC: u32 = 1 << 26;

const TCTL_EN: u32 = 1 << 1;

// Receive descriptor status.
const RXD_DD: u8 = 1 << 0;
const RXD_EOP: u8 = 1 << 1;
const RXD_IXSM: u8 = 1 << 2;
const RXD_VP: u8 = 1 << 3;

// Transmit descriptor bits, in the second dword.
const TXD_DEXT: u32 = 1 << 29;
const TXD_DTYP_DATA: u32 = 1 << 20;
const TXD_DTYP_MASK: u32 = 0xf << 20;
const TXD_EOP: u32 = 1 << 24;
const TXD_IC: u32 = 1 << 26; // legacy: insert checksum
const TXD_TSE: u32 = 1 << 26; // extended: TCP segmentation
const TXD_RS: u32 = 1 << 27;
const TXD_VLE: u32 = 1 << 30;
const TXD_CTX_TCP: u32 = 1 << 24;
const TXD_CTX_IP: u32 = 1 << 25;
const POPTS_IXSM: u8 = 1 << 0;
const POPTS_TXSM: u8 = 1 << 1;

/// The largest packet we'll assemble for transmission (TSO sends up to 64 KiB).
const MAX_TX: usize = 0x40000;
/// Received frames we'll hold while the guest has no buffers for them.
const MAX_RX_QUEUE: usize = 1024;

/// Where frames go: passt, or nowhere.
pub trait NetBackend: Send {
    fn send(&mut self, frame: &[u8]);
}

/// The 82540EM's EEPROM layout, as QEMU and real cards have it. Words 0–2
/// are the MAC address; word 0x3f makes the sum 0xbaba.
const EEPROM_TEMPLATE: [u16; 64] = [
    0x0000, 0x0000, 0x0000, 0x0000, 0xffff, 0x0000, 0x0000, 0x0000, //
    0x3000, 0x1000, 0x6403, 0x100e, 0x8086, 0x100e, 0x8086, 0x3040, //
    0x0008, 0x2000, 0x7e14, 0x0048, 0x1000, 0x00d8, 0x0000, 0x2700, //
    0x6cc9, 0x3150, 0x0722, 0x040b, 0x0984, 0x0000, 0xc000, 0x0706, //
    0x1008, 0x0000, 0x0f04, 0x7fff, 0x4d01, 0xffff, 0xffff, 0xffff, //
    0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, //
    0x0100, 0x4000, 0x121c, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, //
    0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0x0000, //
];

fn eeprom(mac: [u8; 6]) -> [u16; 64] {
    let mut e = EEPROM_TEMPLATE;
    for i in 0..3 {
        e[i] = u16::from_le_bytes([mac[2 * i], mac[2 * i + 1]]);
    }
    let sum = e[..63].iter().fold(0u16, |a, w| a.wrapping_add(*w));
    e[63] = 0xbabau16.wrapping_sub(sum);
    e
}

// The M88E1011 PHY.
const PHY_BMCR: usize = 0;
const PHY_BMSR: usize = 1;
const BMSR_LINK: u16 = 1 << 2;
const BMSR_AN_DONE: u16 = 1 << 5;

fn phy_defaults() -> [u16; 32] {
    let mut p = [0u16; 32];
    p[0] = 0x1140; // 1000 Mb/s, full duplex, autonegotiation on
    p[1] = 0x7949 | BMSR_LINK | BMSR_AN_DONE;
    p[2] = 0x0141; // Marvell
    p[3] = 0x0c20; // 88E1011
    p[4] = 0x0de1; // advertise 10/100 half and full, pause
    p[5] = 0x45e1; // partner: the same, acknowledged
    p[6] = 0x0001; // partner can autonegotiate
    p[9] = 0x0e00; // advertise 1000 half and full
    p[10] = 0x3c00; // partner 1000 half and full, receivers OK
    p[15] = 0x3000; // 1000 full and half capable
    p[16] = 0x0360;
    p[17] = 0xac00; // 1000 Mb/s, full duplex, resolved, link up
    p[20] = 0x0d60;
    p
}

/// The context for checksum offload or segmentation, from a context descriptor.
#[derive(Clone, Copy, Default, Debug)]
struct TxContext {
    ipcss: usize,
    ipcso: usize,
    ipcse: usize,
    tucss: usize,
    tucso: usize,
    tucse: usize,
    hdr_len: usize,
    mss: usize,
    ip: bool,
    tcp: bool,
}

/// A packet being gathered from transmit descriptors.
#[derive(Default)]
struct TxPacket {
    data: Vec<u8>,
    /// Checksums to insert (POPTS), set by the first data descriptor.
    popts: u8,
    tse: bool,
    vlan: Option<u16>,
    /// Legacy checksum insertion: (offset to put it, offset to start).
    legacy_sum: Option<(usize, usize)>,
    started: bool,
}

#[derive(Default)]
struct EepromState {
    old: u32,
    val_in: u32,
    bits_in: u32,
    bit_out: u32,
    reading: bool,
}

pub struct E1000 {
    config: ConfigSpace,
    mem: GuestMemoryMmap,
    line: Arc<LevelIrq>,
    regs: Vec<u32>,
    mac: [u8; 6],
    eeprom: [u16; 64],
    ee: EepromState,
    phy: [u16; 32],
    link: bool,
    io_addr: u32,
    ctx_sum: TxContext,
    ctx_tso: TxContext,
    tx: TxPacket,
    rx_queue: VecDeque<Vec<u8>>,
    backend: Option<Box<dyn NetBackend>>,
    raised: bool,
    /// Counts for the health log.
    pub stats: NetStats,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct NetStats {
    pub rx_frames: u64,
    pub tx_frames: u64,
    pub rx_dropped: u64,
    pub interrupts: u64,
}

impl E1000 {
    pub fn new(mac: [u8; 6], mem: GuestMemoryMmap, line: Arc<LevelIrq>) -> Self {
        let mut config = ConfigSpace::new(0x8086, 0x100e, 0x02_0000, 0x03, (0x8086, 0x001e));
        config.add_mem_bar(0, MMIO_SIZE);
        config.add_io_bar(1, IO_SIZE);
        let mut d = Self {
            config,
            mem,
            line,
            regs: vec![0; MMIO_SIZE as usize / 4],
            mac,
            eeprom: eeprom(mac),
            ee: EepromState::default(),
            phy: phy_defaults(),
            link: false,
            io_addr: 0,
            ctx_sum: TxContext::default(),
            ctx_tso: TxContext::default(),
            tx: TxPacket::default(),
            rx_queue: VecDeque::new(),
            backend: None,
            raised: false,
            stats: NetStats::default(),
        };
        d.reset();
        d
    }

    /// Connect the cable: frames now go to `backend`.
    pub fn connect(&mut self, backend: Box<dyn NetBackend>) {
        self.backend = Some(backend);
        self.set_link(true);
    }

    pub fn set_link(&mut self, up: bool) {
        if self.link == up {
            return;
        }
        self.link = up;
        if up {
            self.phy[PHY_BMSR] |= BMSR_LINK | BMSR_AN_DONE;
        } else {
            self.phy[PHY_BMSR] &= !BMSR_LINK;
        }
        self.cause(ICR_LSC);
    }

    fn reset(&mut self) {
        self.regs.fill(0);
        self.set(CTRL, 0x0014_0240 | CTRL_SLU);
        self.set(EECD, EECD_PRES | EECD_GNT);
        self.set(VET, 0x8100);
        self.set(LEDCTL, 0x0007_0602);
        self.set(PBA, 0x0010_0030);
        let m = self.mac;
        self.set(RA, u32::from_le_bytes([m[0], m[1], m[2], m[3]]));
        self.set(RA + 4, u32::from_le_bytes([m[4], m[5], 0, 0]) | 1 << 31);
        self.phy = phy_defaults();
        if !self.link {
            self.phy[PHY_BMSR] &= !BMSR_LINK;
        }
        self.ee = EepromState::default();
        self.tx = TxPacket::default();
        self.update_irq();
    }

    fn get(&self, r: usize) -> u32 {
        self.regs[r / 4]
    }

    fn set(&mut self, r: usize, v: u32) {
        self.regs[r / 4] = v;
    }

    /// Does the card want its INTx line asserted?
    pub fn interrupt_pending(&self) -> bool {
        self.get(ICR) & self.get(IMS) != 0
    }

    fn update_irq(&mut self) {
        let pending = self.interrupt_pending();
        if pending && !self.raised {
            self.stats.interrupts += 1;
            self.line.raise();
        }
        self.raised = pending;
    }

    fn cause(&mut self, bits: u32) {
        let mut icr = self.get(ICR) | bits;
        if icr & self.get(IMS) != 0 {
            icr |= ICR_ASSERTED;
        }
        self.set(ICR, icr);
        self.update_irq();
    }

    fn read_reg(&mut self, r: usize) -> u32 {
        match r {
            CTRL => self.get(CTRL) & !(CTRL_RST | CTRL_PHY_RST),
            STATUS => STATUS_BASE | STATUS_FD | if self.link { STATUS_LU } else { 0 },
            EECD => {
                let e = &self.ee;
                let mut v = EECD_PRES | EECD_GNT | e.old;
                let bit = (self.eeprom[((e.bit_out >> 4) & 0x3f) as usize]
                    >> ((e.bit_out & 0xf) ^ 0xf))
                    & 1;
                if !e.reading || bit != 0 {
                    v |= EECD_DO;
                }
                v
            }
            EERD => {
                let v = self.get(EERD);
                if v & EERD_START == 0 {
                    return v;
                }
                let addr = (v >> 8) & 0xff;
                let r = v & !EERD_START & 0xffff;
                match self.eeprom.get(addr as usize) {
                    Some(w) => (*w as u32) << 16 | EERD_DONE | r,
                    None => EERD_DONE | r,
                }
            }
            ICR => {
                let v = self.get(ICR);
                self.set(ICR, 0);
                self.update_irq();
                v
            }
            ICS => self.get(ICR),
            IMC => 0,
            STATS_START..STATS_END => {
                let v = self.get(r);
                self.set(r, 0);
                // The high half of a 64-bit counter goes with its low half.
                v
            }
            _ => self.get(r),
        }
    }

    fn write_reg(&mut self, r: usize, v: u32) {
        match r {
            CTRL => {
                if v & CTRL_RST != 0 {
                    self.reset();
                    return;
                }
                if v & CTRL_PHY_RST != 0 {
                    self.phy = phy_defaults();
                }
                self.set(CTRL, v & !(CTRL_RST | CTRL_PHY_RST));
            }
            STATUS => {}
            EECD => self.write_eecd(v),
            MDIC => self.write_mdic(v),
            ICR => {
                self.set(ICR, self.get(ICR) & !v);
                self.update_irq();
            }
            ICS => self.cause(v),
            IMS => {
                self.set(IMS, self.get(IMS) | v);
                self.cause(0);
            }
            IMC => {
                self.set(IMS, self.get(IMS) & !v);
                self.update_irq();
            }
            RCTL => {
                self.set(RCTL, v);
                self.flush_rx();
            }
            RDBAL | TDBAL => self.set(r, v & !0xf),
            RDLEN | TDLEN => self.set(r, v & 0xfff80),
            RDH | TDH => self.set(r, v & 0xffff),
            RDT => {
                self.set(RDT, v & 0xffff);
                self.flush_rx();
            }
            TDT => {
                self.set(TDT, v & 0xffff);
                self.transmit();
            }
            TCTL => {
                self.set(TCTL, v);
                self.transmit();
            }
            STATS_START..STATS_END => {}
            _ => self.set(r, v),
        }
    }

    /// The Microwire EEPROM, bit-banged through EECD.
    fn write_eecd(&mut self, v: u32) {
        let e = &mut self.ee;
        let old = e.old;
        e.old = v & (EECD_SK | EECD_CS | EECD_DI | EECD_FWE | EECD_REQ);
        if v & EECD_CS == 0 {
            return;
        }
        if (v ^ old) & EECD_CS != 0 {
            // Chip select rising: a new command.
            e.val_in = 0;
            e.bits_in = 0;
            e.bit_out = 0;
            e.reading = false;
        }
        if (v ^ old) & EECD_SK == 0 {
            return;
        }
        if v & EECD_SK == 0 {
            // Falling clock: next output bit.
            e.bit_out = e.bit_out.wrapping_add(1);
            return;
        }
        e.val_in = e.val_in << 1 | (v & EECD_DI != 0) as u32;
        e.bits_in += 1;
        if e.bits_in == 9 && !e.reading {
            // Start bit, 2-bit opcode (10 = read), 6-bit address.
            e.bit_out = ((e.val_in & 0x3f) << 4).wrapping_sub(1);
            e.reading = (e.val_in >> 6) & 7 == 6;
        }
    }

    fn write_mdic(&mut self, v: u32) {
        let reg = ((v >> 16) & 0x1f) as usize;
        let phy = (v >> 21) & 0x1f;
        let mut out = v & !(MDIC_READY | MDIC_ERROR);
        if phy != 1 {
            out |= MDIC_ERROR;
        } else if v & (3 << 26) == MDIC_OP_READ {
            out = (out & !0xffff) | self.phy[reg] as u32;
        } else if v & (3 << 26) == MDIC_OP_WRITE {
            let mut d = (v & 0xffff) as u16;
            if reg == PHY_BMCR {
                // Reset and "restart autonegotiation" finish at once.
                d &= !(1 << 15 | 1 << 9);
                if self.link {
                    self.phy[PHY_BMSR] |= BMSR_AN_DONE;
                }
            }
            if !matches!(reg, 1 | 2 | 3 | 5 | 6 | 10 | 15 | 17) {
                self.phy[reg] = d;
            }
        }
        self.set(MDIC, out | MDIC_READY);
        if v & MDIC_INT != 0 {
            self.cause(ICR_MDAC);
        }
    }

    // ---- Receive ------------------------------------------------------

    fn rx_buffer_size(&self) -> usize {
        let rctl = self.get(RCTL);
        let bsex = rctl & RCTL_BSEX != 0;
        match ((rctl >> 16) & 3, bsex) {
            (0, _) => 2048,
            (1, false) => 1024,
            (2, false) => 512,
            (3, false) => 256,
            (1, true) => 16384,
            (2, true) => 8192,
            _ => 4096,
        }
    }

    fn accepts(&self, frame: &[u8]) -> bool {
        if frame.len() < 14 {
            return false;
        }
        let rctl = self.get(RCTL);
        let dst = &frame[..6];
        if dst == [0xff; 6] {
            return rctl & RCTL_BAM != 0 || rctl & RCTL_MPE != 0;
        }
        if dst[0] & 1 != 0 {
            // Multicast: let the guest's stack sort it out.
            return true;
        }
        if rctl & RCTL_UPE != 0 {
            return true;
        }
        (0..16).any(|i| {
            let lo = self.get(RA + i * 8).to_le_bytes();
            let hi = self.get(RA + i * 8 + 4);
            hi & 1 << 31 != 0 && dst[..4] == lo && dst[4..] == hi.to_le_bytes()[..2]
        })
    }

    /// A frame from the network.
    pub fn receive(&mut self, frame: &[u8]) {
        if !self.accepts(frame) {
            return;
        }
        if self.rx_queue.len() >= MAX_RX_QUEUE {
            self.rx_queue.pop_front();
            self.stats.rx_dropped += 1;
            self.cause(ICR_RXO);
        }
        self.rx_queue.push_back(frame.to_vec());
        self.flush_rx();
    }

    /// Deliver queued frames while the guest has buffers for them.
    fn flush_rx(&mut self) {
        let mut delivered = false;
        while self.get(RCTL) & RCTL_EN != 0 {
            let Some(frame) = self.rx_queue.front() else {
                break;
            };
            let frame = frame.clone();
            if !self.deliver(&frame) {
                break;
            }
            self.rx_queue.pop_front();
            delivered = true;
        }
        if delivered {
            let mut causes = ICR_RXT0;
            let n = (self.get(RDLEN) / 16) as usize;
            if n > 0 {
                let free = (self.get(RDT) as usize + n - self.get(RDH) as usize) % n;
                let threshold = match (self.get(RCTL) >> 8) & 3 {
                    0 => n / 2,
                    1 => n / 4,
                    _ => n / 8,
                };
                if free <= threshold {
                    causes |= ICR_RXDMT0;
                }
            }
            self.cause(causes);
        }
    }

    /// Write one frame into the receive ring. False if there's no room.
    fn deliver(&mut self, frame: &[u8]) -> bool {
        let n = (self.get(RDLEN) / 16) as usize;
        if n == 0 {
            return false;
        }
        let base = (self.get(RDBAH) as u64) << 32 | self.get(RDBAL) as u64;
        let (mut head, tail) = (self.get(RDH) as usize % n, self.get(RDT) as usize % n);
        let free = (tail + n - head) % n;

        let mut data = frame.to_vec();
        // Strip an 802.1Q tag into the descriptor if VLAN mode is on.
        let mut vlan = None;
        if self.get(CTRL) & CTRL_VME != 0
            && data.len() >= 18
            && u16::from_be_bytes([data[12], data[13]]) as u32 == self.get(VET) & 0xffff
        {
            vlan = Some(u16::from_be_bytes([data[14], data[15]]));
            data.drain(12..16);
        }
        if data.len() < 60 {
            data.resize(60, 0);
        }
        if self.get(RCTL) & RCTL_SECRC == 0 {
            data.extend_from_slice(&crc32(&data).to_le_bytes());
        }
        let bsize = self.rx_buffer_size();
        let needed = data.len().div_ceil(bsize);
        if free < needed {
            return false;
        }
        let chunks: Vec<&[u8]> = data.chunks(bsize).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let desc = base + (head as u64) * 16;
            let Ok(buf) = self.mem.read_obj::<u64>(GuestAddress(desc)) else {
                return false;
            };
            if buf != 0 {
                let _ = self.mem.write_slice(chunk, GuestAddress(buf));
            }
            let last = i + 1 == chunks.len();
            let mut status = RXD_DD | RXD_IXSM;
            if last {
                status |= RXD_EOP;
                if vlan.is_some() {
                    status |= RXD_VP;
                }
            }
            let mut wb = [0u8; 8];
            wb[..2].copy_from_slice(&(chunk.len() as u16).to_le_bytes());
            wb[4] = status;
            if last {
                wb[6..8].copy_from_slice(&vlan.unwrap_or(0).to_le_bytes());
            }
            let _ = self.mem.write_slice(&wb, GuestAddress(desc + 8));
            head = (head + 1) % n;
        }
        self.set(RDH, head as u32);
        self.stats.rx_frames += 1;
        self.count(GPRC, TPR, GORCL, data.len());
        true
    }

    fn count(&mut self, packets: usize, total: usize, octets: usize, len: usize) {
        self.set(packets, self.get(packets).wrapping_add(1));
        self.set(total, self.get(total).wrapping_add(1));
        let o = (self.get(octets) as u64 | (self.get(octets + 4) as u64) << 32)
            .wrapping_add(len as u64);
        self.set(octets, o as u32);
        self.set(octets + 4, (o >> 32) as u32);
    }

    // ---- Transmit -----------------------------------------------------

    fn transmit(&mut self) {
        if self.get(TCTL) & TCTL_EN == 0 {
            return;
        }
        let n = (self.get(TDLEN) / 16) as usize;
        if n == 0 {
            return;
        }
        let base = (self.get(TDBAH) as u64) << 32 | self.get(TDBAL) as u64;
        let mut head = self.get(TDH) as usize % n;
        let tail = self.get(TDT) as usize % n;
        let mut done = false;
        let mut guard = 0;
        while head != tail && guard < n {
            guard += 1;
            let addr = base + head as u64 * 16;
            let mut d = [0u8; 16];
            if self.mem.read_slice(&mut d, GuestAddress(addr)).is_err() {
                break;
            }
            let lower = u32::from_le_bytes(d[8..12].try_into().unwrap());
            self.tx_descriptor(&d);
            if lower & TXD_RS != 0 {
                // Write back "descriptor done".
                let _ = self.mem.write_obj(d[12] | 1, GuestAddress(addr + 12));
            }
            head = (head + 1) % n;
            done = true;
        }
        self.set(TDH, head as u32);
        if done {
            self.cause(ICR_TXDW | ICR_TXQE);
        }
    }

    fn tx_descriptor(&mut self, d: &[u8; 16]) {
        let buf = u64::from_le_bytes(d[..8].try_into().unwrap());
        let lower = u32::from_le_bytes(d[8..12].try_into().unwrap());
        let upper = u32::from_le_bytes(d[12..16].try_into().unwrap());
        let ext = lower & TXD_DEXT != 0;
        if ext && lower & TXD_DTYP_MASK == 0 {
            // Context descriptor.
            let ctx = TxContext {
                ipcss: d[0] as usize,
                ipcso: d[1] as usize,
                ipcse: u16::from_le_bytes([d[2], d[3]]) as usize,
                tucss: d[4] as usize,
                tucso: d[5] as usize,
                tucse: u16::from_le_bytes([d[6], d[7]]) as usize,
                hdr_len: d[13] as usize,
                mss: u16::from_le_bytes([d[14], d[15]]) as usize,
                ip: lower & TXD_CTX_IP != 0,
                tcp: lower & TXD_CTX_TCP != 0,
            };
            if lower & TXD_TSE != 0 {
                self.ctx_tso = ctx;
            } else {
                self.ctx_sum = ctx;
            }
            return;
        }
        let (len, vle) = if ext && lower & TXD_DTYP_MASK == TXD_DTYP_DATA {
            if !self.tx.started {
                self.tx.popts = (upper >> 8) as u8;
                self.tx.tse = lower & TXD_TSE != 0;
            }
            ((lower & 0xfffff) as usize, lower & TXD_VLE != 0)
        } else {
            if !self.tx.started && lower & TXD_IC != 0 {
                let cso = ((lower >> 16) & 0xff) as usize;
                let css = ((upper >> 8) & 0xff) as usize;
                self.tx.legacy_sum = Some((cso, css));
            }
            ((lower & 0xffff) as usize, lower & TXD_VLE != 0)
        };
        if !self.tx.started && vle && self.get(CTRL) & CTRL_VME != 0 {
            self.tx.vlan = Some((upper >> 16) as u16);
        }
        self.tx.started = true;
        if len > 0 && self.tx.data.len() + len <= MAX_TX {
            let start = self.tx.data.len();
            self.tx.data.resize(start + len, 0);
            if self
                .mem
                .read_slice(&mut self.tx.data[start..], GuestAddress(buf))
                .is_err()
            {
                self.tx.data.truncate(start);
            }
        }
        if lower & TXD_EOP != 0 {
            let p = std::mem::take(&mut self.tx);
            self.send_packet(p);
        }
    }

    fn send_packet(&mut self, p: TxPacket) {
        let mut frames = vec![];
        if p.tse
            && self.ctx_tso.mss > 0
            && self.ctx_tso.hdr_len > 0
            && p.data.len() > self.ctx_tso.hdr_len
        {
            frames = segment(&p.data, &self.ctx_tso, p.popts);
        } else {
            let mut f = p.data;
            if let Some((cso, css)) = p.legacy_sum {
                put_sum(&mut f, cso, css, 0);
            } else {
                let c = self.ctx_sum;
                if p.popts & POPTS_TXSM != 0 {
                    put_sum(&mut f, c.tucso, c.tucss, c.tucse);
                }
                if p.popts & POPTS_IXSM != 0 {
                    ip_sum(&mut f, &c);
                }
            }
            frames.push(f);
        }
        for mut f in frames {
            if f.len() < 14 {
                continue;
            }
            if let Some(tag) = p.vlan {
                let vet = (self.get(VET) as u16).to_be_bytes();
                let t = tag.to_be_bytes();
                f.splice(12..12, [vet[0], vet[1], t[0], t[1]]);
            }
            self.stats.tx_frames += 1;
            self.count(GPTC, TPT, GOTCL, f.len());
            if let Some(b) = &mut self.backend {
                b.send(&f);
            }
        }
    }
}

/// The Ethernet frame check sequence.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn sum16(data: &[u8]) -> u32 {
    let mut s = 0u32;
    let mut it = data.chunks_exact(2);
    for w in &mut it {
        s += u16::from_be_bytes([w[0], w[1]]) as u32;
    }
    if let [b] = it.remainder() {
        s += (*b as u32) << 8;
    }
    s
}

fn fold(mut s: u32) -> u16 {
    while s >> 16 != 0 {
        s = (s & 0xffff) + (s >> 16);
    }
    s as u16
}

/// Insert a ones'-complement checksum of `f[css..=cse]` (to the end if `cse`
/// is 0) at `sloc`. Whatever is already at `sloc` (a pseudo-header sum the
/// driver put there) is included.
fn put_sum(f: &mut [u8], sloc: usize, css: usize, cse: usize) {
    let end = if cse != 0 && cse < f.len() {
        cse + 1
    } else {
        f.len()
    };
    if css >= end || sloc + 2 > end {
        return;
    }
    let mut c = !fold(sum16(&f[css..end]));
    if c == 0 {
        c = 0xffff;
    }
    f[sloc..sloc + 2].copy_from_slice(&c.to_be_bytes());
}

/// The IPv4 header checksum, computed from scratch.
fn ip_sum(f: &mut [u8], c: &TxContext) {
    if c.ipcso + 2 > f.len() {
        return;
    }
    f[c.ipcso] = 0;
    f[c.ipcso + 1] = 0;
    // The header's own length beats the descriptor's end offset (which
    // some drivers leave at 0, meaning "to the end of the packet").
    let end = match f.get(c.ipcss) {
        Some(v) if v >> 4 == 4 => c.ipcss + (v & 0xf) as usize * 4 - 1,
        _ => c.ipcse,
    };
    put_sum(f, c.ipcso, c.ipcss, end);
}

fn get16(f: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([f[o], f[o + 1]])
}

fn put16(f: &mut [u8], o: usize, v: u16) {
    f[o..o + 2].copy_from_slice(&v.to_be_bytes());
}

/// TCP segmentation offload: cut `data` (headers then payload) into frames
/// of at most `mss` payload each, fixing up lengths, IDs, sequence numbers
/// and checksums the way the card does.
fn segment(data: &[u8], c: &TxContext, popts: u8) -> Vec<Vec<u8>> {
    let hdr = &data[..c.hdr_len];
    let payload = &data[c.hdr_len..];
    let ok = |o: usize| o + 2 <= c.hdr_len;
    if !(ok(c.ipcss + 4) && ok(c.tucss + 6) && ok(c.tucso)) {
        return vec![data.to_vec()];
    }
    let ip_id = if c.ip { get16(hdr, c.ipcss + 4) } else { 0 };
    let seq = if c.tcp && c.tucss + 8 <= c.hdr_len {
        u32::from_be_bytes(hdr[c.tucss + 4..c.tucss + 8].try_into().unwrap())
    } else {
        0
    };
    let seed = get16(hdr, c.tucso);
    let count = payload.len().div_ceil(c.mss).max(1);
    let mut out = Vec::with_capacity(count);
    for (i, chunk) in payload.chunks(c.mss).enumerate() {
        let mut f = Vec::with_capacity(c.hdr_len + chunk.len());
        f.extend_from_slice(hdr);
        f.extend_from_slice(chunk);
        let last = i + 1 == count;
        let flen = f.len();
        if c.ip {
            put16(&mut f, c.ipcss + 2, (flen - c.ipcss) as u16);
            put16(&mut f, c.ipcss + 4, ip_id.wrapping_add(i as u16));
        } else if c.ipcss + 6 <= c.hdr_len {
            // IPv6: payload length after the 40-byte header.
            put16(
                &mut f,
                c.ipcss + 4,
                (flen - c.ipcss).saturating_sub(40) as u16,
            );
        }
        let l4_len = f.len() - c.tucss;
        if c.tcp {
            if c.tucss + 14 <= c.hdr_len {
                let s = seq.wrapping_add((i * c.mss) as u32);
                f[c.tucss + 4..c.tucss + 8].copy_from_slice(&s.to_be_bytes());
                if !last {
                    f[c.tucss + 13] &= !(0x01 | 0x08); // FIN, PSH only on the last
                }
            }
        } else {
            put16(&mut f, c.tucss + 4, l4_len as u16);
        }
        if popts & POPTS_TXSM != 0 {
            // The driver's pseudo-header sum leaves out the length: add it.
            put16(&mut f, c.tucso, fold(seed as u32 + l4_len as u32));
            put_sum(&mut f, c.tucso, c.tucss, c.tucse);
        }
        if popts & POPTS_IXSM != 0 && c.ip {
            ip_sum(&mut f, c);
        }
        out.push(f);
    }
    out
}

impl PciDevice for E1000 {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }
    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        let v = match bar {
            0 if (offset as usize) < MMIO_SIZE as usize => self.read_reg(offset as usize & !3),
            1 => match offset & !3 {
                0 => self.io_addr,
                4 => self.read_reg(self.io_addr as usize & (MMIO_SIZE as usize - 4)),
                _ => 0,
            },
            _ => 0,
        };
        let b = v.to_le_bytes();
        let s = (offset & 3) as usize;
        for (i, out) in data.iter_mut().enumerate() {
            *out = b.get(s + i).copied().unwrap_or(0);
        }
    }
    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
        let mut b = [0u8; 4];
        let s = (offset & 3) as usize;
        let n = data.len().min(4 - s);
        let reg = offset as usize & !3;
        // Sub-dword writes merge with the register (drivers use dwords).
        if n < 4 {
            let cur = match bar {
                0 => self.get(reg.min(MMIO_SIZE as usize - 4)),
                _ => self.io_addr,
            };
            b = cur.to_le_bytes();
        }
        b[s..s + n].copy_from_slice(&data[..n]);
        let v = u32::from_le_bytes(b);
        match bar {
            0 if reg < MMIO_SIZE as usize => self.write_reg(reg, v),
            1 => match reg {
                0 => self.io_addr = v,
                4 => self.write_reg(self.io_addr as usize & (MMIO_SIZE as usize - 4), v),
                _ => {}
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    const RX_RING: u64 = 0x10000;
    const TX_RING: u64 = 0x20000;
    const RX_BUF: u64 = 0x30000;
    const TX_BUF: u64 = 0x40000;

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<Vec<u8>>>>);
    impl NetBackend for Sink {
        fn send(&mut self, frame: &[u8]) {
            self.0.lock().unwrap().push(frame.to_vec());
        }
    }

    fn card() -> (E1000, GuestMemoryMmap, Sink) {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x100000)]).unwrap();
        let mut c = E1000::new(MAC, mem.clone(), Arc::new(LevelIrq::disconnected()));
        let sink = Sink::default();
        c.connect(Box::new(sink.clone()));
        (c, mem, sink)
    }

    fn w(c: &mut E1000, r: usize, v: u32) {
        c.bar_write(0, r as u64, &v.to_le_bytes());
    }

    fn r(c: &mut E1000, reg: usize) -> u32 {
        let mut b = [0; 4];
        c.bar_read(0, reg as u64, &mut b);
        u32::from_le_bytes(b)
    }

    /// Read EEPROM word `addr` the way the Linux and Windows drivers do.
    fn microwire_read(c: &mut E1000, addr: u32) -> u16 {
        let mut eecd = EECD_REQ;
        w(c, EECD, eecd);
        eecd |= EECD_CS;
        w(c, EECD, eecd);
        let shift_out = |c: &mut E1000, data: u32, bits: u32| {
            for i in (0..bits).rev() {
                let di = if data >> i & 1 != 0 { EECD_DI } else { 0 };
                w(c, EECD, eecd | di);
                w(c, EECD, eecd | di | EECD_SK);
                w(c, EECD, eecd | di);
            }
        };
        shift_out(c, 0b110, 3);
        shift_out(c, addr, 6);
        let mut v = 0u16;
        for _ in 0..16 {
            w(c, EECD, eecd | EECD_SK);
            v = v << 1 | (r(c, EECD) & EECD_DO != 0) as u16;
            w(c, EECD, eecd);
        }
        w(c, EECD, EECD_REQ);
        v
    }

    #[test]
    fn eeprom_holds_the_mac_and_a_good_checksum() {
        let (mut c, _, _) = card();
        assert_eq!(c.config().read(0), 0x100e_8086);
        let words: Vec<u16> = (0..64).map(|a| microwire_read(&mut c, a)).collect();
        assert_eq!(words[0], 0x5452);
        assert_eq!(words[2], 0x5634);
        assert_eq!(words.iter().fold(0u16, |a, w| a.wrapping_add(*w)), 0xbaba);
        // EERD gives the same.
        w(&mut c, EERD, 1 << 8 | EERD_START);
        assert_eq!(r(&mut c, EERD) >> 16, words[1] as u32);
        assert_ne!(r(&mut c, EERD) & EERD_DONE, 0);
    }

    #[test]
    fn phy_and_link() {
        let (mut c, _, _) = card();
        assert_ne!(r(&mut c, STATUS) & STATUS_LU, 0);
        w(&mut c, MDIC, MDIC_OP_READ | 1 << 21 | 2 << 16);
        let m = r(&mut c, MDIC);
        assert_ne!(m & MDIC_READY, 0);
        assert_eq!(m & 0xffff, 0x0141);
        w(&mut c, MDIC, MDIC_OP_READ | 1 << 21 | 1 << 16);
        assert_ne!(r(&mut c, MDIC) & BMSR_LINK as u32, 0);
        // Another PHY address: error.
        w(&mut c, MDIC, MDIC_OP_READ | 2 << 21);
        assert_ne!(r(&mut c, MDIC) & MDIC_ERROR, 0);
    }

    #[test]
    fn interrupts_mask_and_clear_on_read() {
        let (mut c, _, _) = card();
        r(&mut c, ICR);
        w(&mut c, ICS, ICR_LSC);
        assert!(!c.interrupt_pending());
        w(&mut c, IMS, ICR_LSC);
        assert!(c.interrupt_pending());
        assert_eq!(r(&mut c, ICR), ICR_LSC | ICR_ASSERTED);
        assert!(!c.interrupt_pending());
        assert_eq!(r(&mut c, ICR), 0);
    }

    /// A ring of 8 descriptors (the length must be a multiple of 128 bytes)
    /// with `free` of them handed to the card.
    fn setup_rx(c: &mut E1000, mem: &GuestMemoryMmap, free: u64) {
        let n = 8;
        for i in 0..n {
            mem.write_obj(RX_BUF + i * 2048, GuestAddress(RX_RING + i * 16))
                .unwrap();
        }
        w(c, RDBAL, RX_RING as u32);
        w(c, RDLEN, (n * 16) as u32);
        w(c, RDH, 0);
        w(c, RDT, free as u32);
        w(c, IMS, ICR_RXT0);
        w(c, RCTL, RCTL_EN | RCTL_BAM | RCTL_SECRC);
    }

    #[test]
    fn receive_into_the_ring() {
        let (mut c, mem, _) = card();
        setup_rx(&mut c, &mem, 7);
        let mut frame = MAC.to_vec();
        frame.extend_from_slice(&[0x02, 0, 0, 0, 0, 1, 0x08, 0x00]);
        frame.extend_from_slice(&[0xab; 100]);
        c.receive(&frame);
        let len: u16 = mem.read_obj(GuestAddress(RX_RING + 8)).unwrap();
        let status: u8 = mem.read_obj(GuestAddress(RX_RING + 12)).unwrap();
        assert_eq!(len as usize, frame.len());
        assert_eq!(status & (RXD_DD | RXD_EOP), RXD_DD | RXD_EOP);
        let mut got = vec![0u8; frame.len()];
        mem.read_slice(&mut got, GuestAddress(RX_BUF)).unwrap();
        assert_eq!(got, frame);
        assert_eq!(r(&mut c, RDH), 1);
        assert!(c.interrupt_pending());
        // Not for us: dropped.
        let mut other = frame.clone();
        other[5] = 0x99;
        c.receive(&other);
        assert_eq!(r(&mut c, RDH), 1);
        // Short frames are padded to 60 bytes.
        let mut short = vec![0xff; 6];
        short.extend_from_slice(&[0x02, 0, 0, 0, 0, 1, 0x08, 0x06, 1, 2]);
        c.receive(&short);
        let len: u16 = mem.read_obj(GuestAddress(RX_RING + 16 + 8)).unwrap();
        assert_eq!(len, 60);
    }

    #[test]
    fn frames_wait_for_buffers() {
        let (mut c, mem, _) = card();
        setup_rx(&mut c, &mem, 1); // one usable buffer (head 0, tail 1)
        let mut frame = vec![0xff; 6];
        frame.extend_from_slice(&[0x02, 0, 0, 0, 0, 1, 0x08, 0x06]);
        frame.resize(64, 0);
        c.receive(&frame);
        c.receive(&frame);
        assert_eq!(r(&mut c, RDH), 1);
        assert_eq!(c.rx_queue.len(), 1);
        // The guest hands the buffer back: the second frame goes in.
        w(&mut c, RDT, 2);
        assert_eq!(r(&mut c, RDH), 2);
        assert!(c.rx_queue.is_empty());
    }

    fn tx_setup(c: &mut E1000) {
        w(c, TDBAL, TX_RING as u32);
        w(c, TDLEN, 16 * 16);
        w(c, TDH, 0);
        w(c, TDT, 0);
        w(c, TCTL, TCTL_EN);
    }

    fn put_desc(mem: &GuestMemoryMmap, i: u64, d: [u8; 16]) {
        mem.write_slice(&d, GuestAddress(TX_RING + i * 16)).unwrap();
    }

    fn data_desc(buf: u64, len: u32, cmd: u32, popts: u8) -> [u8; 16] {
        let mut d = [0u8; 16];
        d[..8].copy_from_slice(&buf.to_le_bytes());
        d[8..12].copy_from_slice(&(len | TXD_DEXT | TXD_DTYP_DATA | cmd).to_le_bytes());
        d[13] = popts;
        d
    }

    #[allow(clippy::too_many_arguments)]
    fn ctx_desc(
        ipcss: u8,
        ipcso: u8,
        tucss: u8,
        tucso: u8,
        paylen: u32,
        cmd: u32,
        hdr: u8,
        mss: u16,
    ) -> [u8; 16] {
        let mut d = [0u8; 16];
        d[0] = ipcss;
        d[1] = ipcso;
        d[4] = tucss;
        d[5] = tucso;
        d[8..12].copy_from_slice(&(paylen | TXD_DEXT | cmd).to_le_bytes());
        d[13] = hdr;
        d[14..16].copy_from_slice(&mss.to_le_bytes());
        d
    }

    /// An Ethernet + IPv4 + TCP packet with `payload` bytes, its TCP checksum
    /// field seeded with the pseudo-header sum (without length if `tso`).
    fn tcp_packet(payload: usize, tso: bool) -> Vec<u8> {
        let mut p = vec![0x02, 0, 0, 0, 0, 1];
        p.extend_from_slice(&MAC);
        p.extend_from_slice(&[0x08, 0x00]);
        let total = 20 + 20 + payload;
        let mut ip = vec![
            0x45,
            0,
            (total >> 8) as u8,
            total as u8,
            0x12,
            0x34,
            0x40,
            0,
            64,
            6,
            0,
            0,
            10,
            0,
            2,
            15,
            10,
            0,
            2,
            2,
        ];
        if tso {
            ip[2] = 0;
            ip[3] = 0;
        }
        p.extend_from_slice(&ip);
        let mut tcp = vec![0u8; 20];
        tcp[0..2].copy_from_slice(&1234u16.to_be_bytes());
        tcp[2..4].copy_from_slice(&80u16.to_be_bytes());
        tcp[4..8].copy_from_slice(&1000u32.to_be_bytes());
        tcp[12] = 5 << 4;
        tcp[13] = 0x18; // PSH, ACK
        let pseudo = sum16(&ip[12..20]) + 6 + if tso { 0 } else { (20 + payload) as u32 };
        tcp[16..18].copy_from_slice(&fold(pseudo).to_be_bytes());
        p.extend_from_slice(&tcp);
        p.extend((0..payload).map(|i| i as u8));
        p
    }

    fn tcp_checksum_ok(f: &[u8]) -> bool {
        let ip = &f[14..34];
        let tcp = &f[34..];
        let pseudo = sum16(&ip[12..20]) + 6 + tcp.len() as u32;
        fold(pseudo + sum16(tcp)) == 0xffff
    }

    fn ip_checksum_ok(f: &[u8]) -> bool {
        fold(sum16(&f[14..34])) == 0xffff
    }

    #[test]
    fn transmit_with_checksum_offload() {
        let (mut c, mem, sink) = card();
        tx_setup(&mut c);
        let pkt = tcp_packet(100, false);
        mem.write_slice(&pkt, GuestAddress(TX_BUF)).unwrap();
        put_desc(
            &mem,
            0,
            ctx_desc(14, 24, 34, 50, 0, TXD_CTX_IP | TXD_CTX_TCP, 0, 0),
        );
        put_desc(
            &mem,
            1,
            data_desc(
                TX_BUF,
                pkt.len() as u32,
                TXD_EOP | TXD_RS,
                POPTS_IXSM | POPTS_TXSM,
            ),
        );
        w(&mut c, IMS, ICR_TXDW);
        w(&mut c, TDT, 2);
        let sent = sink.0.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(tcp_checksum_ok(&sent[0]));
        assert!(ip_checksum_ok(&sent[0]));
        assert_eq!(r(&mut c, TDH), 2);
        let status: u8 = mem.read_obj(GuestAddress(TX_RING + 16 + 12)).unwrap();
        assert_eq!(status & 1, 1);
        assert!(c.interrupt_pending());
    }

    #[test]
    fn tcp_segmentation() {
        let (mut c, mem, sink) = card();
        tx_setup(&mut c);
        let pkt = tcp_packet(3000, true);
        // Headers and payload in separate buffers, as drivers do.
        mem.write_slice(&pkt[..54], GuestAddress(TX_BUF)).unwrap();
        mem.write_slice(&pkt[54..], GuestAddress(TX_BUF + 0x1000))
            .unwrap();
        put_desc(
            &mem,
            0,
            ctx_desc(
                14,
                24,
                34,
                50,
                3000,
                TXD_CTX_IP | TXD_CTX_TCP | TXD_TSE,
                54,
                1460,
            ),
        );
        put_desc(
            &mem,
            1,
            data_desc(TX_BUF, 54, TXD_TSE, POPTS_IXSM | POPTS_TXSM),
        );
        put_desc(
            &mem,
            2,
            data_desc(TX_BUF + 0x1000, 3000, TXD_TSE | TXD_EOP | TXD_RS, 0),
        );
        w(&mut c, TDT, 3);
        let sent = sink.0.lock().unwrap();
        assert_eq!(sent.len(), 3);
        let mut seq = 1000u32;
        for (i, f) in sent.iter().enumerate() {
            let payload = f.len() - 54;
            assert_eq!(payload, [1460, 1460, 80][i]);
            assert_eq!(get16(f, 16) as usize, f.len() - 14, "IP total length");
            assert_eq!(get16(f, 18), 0x1234 + i as u16, "IP ID");
            assert_eq!(u32::from_be_bytes(f[38..42].try_into().unwrap()), seq);
            assert_eq!(f[47] & 0x08 != 0, i == 2, "PSH only on the last");
            assert!(ip_checksum_ok(f), "IP checksum of segment {i}");
            assert!(tcp_checksum_ok(f), "TCP checksum of segment {i}");
            assert_eq!(&f[54..], &pkt[54 + i * 1460..54 + i * 1460 + payload]);
            seq += payload as u32;
        }
    }

    #[test]
    fn legacy_descriptor_and_reset() {
        let (mut c, mem, sink) = card();
        tx_setup(&mut c);
        let mut d = [0u8; 16];
        d[..8].copy_from_slice(&TX_BUF.to_le_bytes());
        d[8..12].copy_from_slice(&(60 | TXD_EOP | TXD_RS).to_le_bytes());
        mem.write_slice(&[0xffu8; 60], GuestAddress(TX_BUF))
            .unwrap();
        put_desc(&mem, 0, d);
        w(&mut c, TDT, 1);
        assert_eq!(sink.0.lock().unwrap().len(), 1);
        w(&mut c, CTRL, CTRL_RST);
        assert_eq!(r(&mut c, CTRL) & CTRL_RST, 0);
        assert_eq!(r(&mut c, TCTL), 0);
        assert_eq!(r(&mut c, RA + 4), 0x8000_5634);
    }

    #[test]
    fn io_window_reaches_the_registers() {
        let (mut c, _, _) = card();
        c.bar_write(1, 0, &(STATUS as u32).to_le_bytes());
        let mut b = [0u8; 4];
        c.bar_read(1, 4, &mut b);
        assert_ne!(u32::from_le_bytes(b) & STATUS_LU, 0);
    }

    #[test]
    fn crc_matches_the_standard() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }
}
