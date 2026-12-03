//! An Intel PIIX3 UHCI USB 1.1 host controller (8086:7020) at 00:01.2,
//! where a real PIIX3 has it. OVMF, Windows (usbuhci) and Linux
//! (uhci-hcd) all drive it with built-in drivers.
//!
//! The schedule is walked once per 1 ms frame by `run_frame`, which the VMM
//! calls from a timer thread. Transfers complete synchronously.
//!
//! BAR4 (I/O, 32 bytes): USBCMD, USBSTS, USBINTR, FRNUM, FRBASEADD, SOFMOD,
//! then PORTSC1/2.

use std::collections::HashSet;
use std::sync::Arc;

use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use super::{UsbDevice, UsbResult, PID_IN, PID_OUT, PID_SETUP};
use crate::devices::irq::LevelIrq;
use crate::devices::pci::{ConfigSpace, PciDevice};

pub const NUM_PORTS: usize = 2;
const BAR: usize = 4;

const CMD_RS: u16 = 1 << 0;
const CMD_HCRESET: u16 = 1 << 1;
const CMD_GRESET: u16 = 1 << 2;

const STS_USBINT: u16 = 1 << 0;
const STS_ERROR: u16 = 1 << 1;
const STS_HSE: u16 = 1 << 3;
const STS_HCPE: u16 = 1 << 4;
const STS_HALTED: u16 = 1 << 5;

const INTR_TIMEOUT_CRC: u16 = 1 << 0;
const INTR_IOC: u16 = 1 << 2;
const INTR_SHORT: u16 = 1 << 3;

const PORT_CCS: u16 = 1 << 0;
const PORT_CSC: u16 = 1 << 1;
const PORT_EN: u16 = 1 << 2;
const PORT_ENC: u16 = 1 << 3;
const PORT_ALWAYS_ONE: u16 = 1 << 7;
const PORT_RESET: u16 = 1 << 9;
/// Bits the guest can't set directly.
const PORT_READ_ONLY: u16 = 0x01bb;
const PORT_WRITE_CLEAR: u16 = PORT_CSC | PORT_ENC;

// Link pointer bits.
const LINK_TERMINATE: u32 = 1 << 0;
const LINK_QH: u32 = 1 << 1;

// TD control/status.
const TD_ACTIVE: u32 = 1 << 23;
const TD_STALLED: u32 = 1 << 22;
const TD_NAK: u32 = 1 << 19;
const TD_TIMEOUT: u32 = 1 << 18;
const TD_IOC: u32 = 1 << 24;
const TD_SPD: u32 = 1 << 29;
const TD_CERR_MASK: u32 = 3 << 27;

// status2: why USBINT was raised.
const INT_IOC: u8 = 1 << 0;
const INT_SHORT: u8 = 1 << 1;

/// How much of the schedule to walk in one frame before giving up.
const MAX_STEPS: usize = 1024;

/// What happened to one TD.
#[derive(Debug, PartialEq, Eq)]
enum TdOutcome {
    /// Not active: skip it.
    Inactive,
    /// Done: a queue moves on to the next TD.
    Done,
    /// Done, but short with SPD set: the queue stays put.
    Short,
    /// The device NAKed: try again next frame.
    Nak,
    /// Stalled or nobody answered: the queue stays put for the driver.
    Error,
}

pub struct Uhci {
    config: ConfigSpace,
    mem: GuestMemoryMmap,
    line: Arc<LevelIrq>,
    cmd: u16,
    sts: u16,
    status2: u8,
    intr: u16,
    frnum: u16,
    flbase: u32,
    sof: u8,
    ports: [u16; NUM_PORTS],
    devices: [Option<Box<dyn UsbDevice>>; NUM_PORTS],
    raised: bool,
    /// Frames run and transfers completed, for the health log.
    pub frames: u64,
    pub completions: u64,
}

impl Uhci {
    pub fn new(mem: GuestMemoryMmap, line: Arc<LevelIrq>) -> Self {
        let mut config = ConfigSpace::new(0x8086, 0x7020, 0x0c_0300, 0x01, (0x1af4, 0x1100));
        config.add_io_bar(BAR, 32);
        // SBRN: USB 1.0 (what a PIIX3 reports).
        config.set_register(0x60 / 4, 0x10, 0);
        // LEGSUP: legacy keyboard emulation off, PIRQD routing on.
        config.set_register(0xc0 / 4, 0x2000, 0xffff);
        let mut u = Self {
            config,
            mem,
            line,
            cmd: 0,
            sts: STS_HALTED,
            status2: 0,
            intr: 0,
            frnum: 0,
            flbase: 0,
            sof: 0x40,
            ports: [PORT_ALWAYS_ONE; NUM_PORTS],
            devices: [None, None],
            raised: false,
            frames: 0,
            completions: 0,
        };
        u.reset_controller();
        u
    }

    /// Plug `dev` into `port` (0-based).
    pub fn attach(&mut self, port: usize, dev: Box<dyn UsbDevice>) {
        self.devices[port] = Some(dev);
        self.ports[port] |= PORT_CCS | PORT_CSC;
    }

    pub fn running(&self) -> bool {
        self.cmd & CMD_RS != 0
    }

    fn reset_controller(&mut self) {
        self.cmd = 0;
        self.sts = STS_HALTED;
        self.status2 = 0;
        self.intr = 0;
        self.frnum = 0;
        self.flbase = 0;
        self.sof = 0x40;
        for p in 0..NUM_PORTS {
            self.ports[p] = PORT_ALWAYS_ONE;
            if let Some(d) = &mut self.devices[p] {
                d.reset();
                self.ports[p] |= PORT_CCS | PORT_CSC;
            }
        }
        self.update_irq();
    }

    /// Does the controller want its INTx line asserted?
    pub fn interrupt_pending(&self) -> bool {
        (self.status2 & INT_IOC != 0 && self.intr & INTR_IOC != 0)
            || (self.status2 & INT_SHORT != 0 && self.intr & INTR_SHORT != 0)
            || (self.sts & STS_ERROR != 0 && self.intr & INTR_TIMEOUT_CRC != 0)
            || self.sts & (STS_HSE | STS_HCPE) != 0
    }

    fn update_irq(&mut self) {
        let pending = self.interrupt_pending();
        if pending && !self.raised {
            self.line.raise();
        }
        self.raised = pending;
    }

    fn read_reg(&self, off: u64) -> u16 {
        match off {
            0x00 => self.cmd,
            0x02 => self.sts,
            0x04 => self.intr,
            0x06 => self.frnum,
            0x08 => self.flbase as u16,
            0x0a => (self.flbase >> 16) as u16,
            0x0c => self.sof as u16,
            0x10 | 0x12 => self.ports[((off - 0x10) / 2) as usize],
            _ => 0xffff,
        }
    }

    fn write_reg(&mut self, off: u64, val: u16) {
        match off {
            0x00 => {
                if val & CMD_GRESET != 0 || val & CMD_HCRESET != 0 {
                    self.reset_controller();
                    // Global reset stays asserted for as long as the bit is set.
                    if val & CMD_GRESET != 0 {
                        self.cmd = CMD_GRESET;
                    }
                    return;
                }
                if val & CMD_RS != 0 {
                    self.sts &= !STS_HALTED;
                } else {
                    self.sts |= STS_HALTED;
                }
                self.cmd = val;
            }
            0x02 => {
                self.sts &= !val;
                if val & STS_USBINT != 0 {
                    self.status2 = 0;
                }
                self.update_irq();
            }
            0x04 => {
                self.intr = val & 0x0f;
                self.update_irq();
            }
            0x06 => {
                // Only writable while halted.
                if self.sts & STS_HALTED != 0 {
                    self.frnum = val & 0x7ff;
                }
            }
            0x08 => self.flbase = (self.flbase & 0xffff_0000) | (val & 0xf000) as u32,
            0x0a => self.flbase = (self.flbase & 0xffff) | (val as u32) << 16,
            0x0c => self.sof = (val & 0x7f) as u8,
            0x10 | 0x12 => self.write_port(((off - 0x10) / 2) as usize, val),
            _ => {}
        }
    }

    fn write_port(&mut self, p: usize, mut val: u16) {
        let mut ctrl = self.ports[p];
        // A rising edge on port reset resets the device behind it.
        if val & PORT_RESET != 0 && ctrl & PORT_RESET == 0 {
            if let Some(d) = &mut self.devices[p] {
                d.reset();
            }
        }
        ctrl &= PORT_READ_ONLY;
        if ctrl & PORT_CCS == 0 {
            val &= !PORT_EN;
        }
        ctrl |= val & !PORT_READ_ONLY;
        ctrl &= !(val & PORT_WRITE_CLEAR);
        self.ports[p] = ctrl | PORT_ALWAYS_ONE;
    }

    fn rd(&self, addr: u32) -> Option<u32> {
        self.mem.read_obj::<u32>(GuestAddress(addr as u64)).ok()
    }

    fn wr(&self, addr: u32, v: u32) {
        let _ = self.mem.write_obj(v, GuestAddress(addr as u64));
    }

    /// Run one 1 ms frame: walk this frame's schedule, then advance FRNUM.
    pub fn run_frame(&mut self) {
        if !self.running() {
            return;
        }
        self.frames += 1;
        let entry = self.flbase.wrapping_add(((self.frnum & 0x3ff) as u32) * 4);
        let mut ints = 0u8;
        match self.rd(entry) {
            Some(link) => self.walk(link, &mut ints),
            None => {
                // The frame list isn't in RAM: a host system error.
                self.sts |= STS_HSE | STS_HALTED;
                self.cmd &= !CMD_RS;
            }
        }
        self.frnum = (self.frnum + 1) & 0x7ff;
        if ints != 0 {
            self.status2 |= ints;
            self.sts |= STS_USBINT;
        }
        self.update_irq();
    }

    fn walk(&mut self, mut link: u32, ints: &mut u8) {
        let mut seen_qh = HashSet::new();
        let mut steps = 0;
        while link & LINK_TERMINATE == 0 && steps < MAX_STEPS {
            steps += 1;
            let addr = link & !0xf;
            if link & LINK_QH != 0 {
                // A queue head: horizontal link, then the element (TD) list.
                if !seen_qh.insert(addr) {
                    break; // already done this frame (a loop for bandwidth reclamation)
                }
                let (Some(next), Some(mut el)) = (self.rd(addr), self.rd(addr + 4)) else {
                    break;
                };
                while el & LINK_TERMINATE == 0 && el & LINK_QH == 0 && steps < MAX_STEPS {
                    steps += 1;
                    let td = el & !0xf;
                    match self.run_td(td, ints) {
                        TdOutcome::Done => {
                            el = self.rd(td).unwrap_or(LINK_TERMINATE);
                            self.wr(addr + 4, el);
                        }
                        // Inactive TD at the head of a queue: the driver is
                        // still filling it in, or it failed earlier.
                        TdOutcome::Inactive
                        | TdOutcome::Short
                        | TdOutcome::Nak
                        | TdOutcome::Error => break,
                    }
                }
                link = next;
            } else {
                // A lone TD (isochronous-style): run it and follow its link.
                self.run_td(addr, ints);
                link = self.rd(addr).unwrap_or(LINK_TERMINATE);
            }
        }
    }

    fn run_td(&mut self, td: u32, ints: &mut u8) -> TdOutcome {
        let (Some(ctrl), Some(token), Some(buffer)) =
            (self.rd(td + 4), self.rd(td + 8), self.rd(td + 12))
        else {
            return TdOutcome::Error;
        };
        if ctrl & TD_ACTIVE == 0 {
            return TdOutcome::Inactive;
        }
        let pid = token as u8;
        let address = ((token >> 8) & 0x7f) as u8;
        let endpoint = ((token >> 15) & 0xf) as u8;
        let max_len = (((token >> 21) + 1) & 0x7ff) as usize;

        let enabled = (0..NUM_PORTS).find(|&p| {
            self.ports[p] & PORT_EN != 0
                && self.devices[p]
                    .as_ref()
                    .is_some_and(|d| d.address() == address)
        });
        let Some(port) = enabled else {
            // Nobody answered: a timeout error.
            let ctrl = (ctrl & !(TD_ACTIVE | TD_CERR_MASK)) | TD_TIMEOUT;
            self.wr(td + 4, ctrl);
            self.sts |= STS_ERROR;
            if ctrl & TD_IOC != 0 {
                *ints |= INT_IOC;
            }
            return TdOutcome::Error;
        };

        let mut data = vec![0u8; max_len];
        if pid != PID_IN
            && max_len > 0
            && self
                .mem
                .read_slice(&mut data, GuestAddress(buffer as u64))
                .is_err()
        {
            self.sts |= STS_HSE;
            return TdOutcome::Error;
        }
        if !matches!(pid, PID_IN | PID_OUT | PID_SETUP) {
            let ctrl = (ctrl & !TD_ACTIVE) | TD_STALLED;
            self.wr(td + 4, ctrl);
            self.sts |= STS_ERROR;
            return TdOutcome::Error;
        }
        let dev = self.devices[port].as_mut().unwrap();
        match dev.transfer(pid, endpoint, &mut data) {
            UsbResult::Ok(n) => {
                let n = if pid == PID_IN {
                    n.min(max_len)
                } else {
                    max_len
                };
                if pid == PID_IN && n > 0 {
                    let _ = self
                        .mem
                        .write_slice(&data[..n], GuestAddress(buffer as u64));
                }
                // Actual length is encoded n-1 (0x7ff for none).
                let act = (n as u32).wrapping_sub(1) & 0x7ff;
                let ctrl = (ctrl & !(TD_ACTIVE | TD_NAK | 0x7ff)) | act;
                self.wr(td + 4, ctrl);
                self.completions += 1;
                if ctrl & TD_IOC != 0 {
                    *ints |= INT_IOC;
                }
                if pid == PID_IN && n < max_len && ctrl & TD_SPD != 0 {
                    *ints |= INT_SHORT;
                    return TdOutcome::Short;
                }
                TdOutcome::Done
            }
            UsbResult::Nak => {
                if ctrl & TD_NAK == 0 {
                    self.wr(td + 4, ctrl | TD_NAK);
                }
                TdOutcome::Nak
            }
            UsbResult::Stall => {
                let ctrl = (ctrl & !(TD_ACTIVE | 0x7ff)) | TD_STALLED | 0x7ff;
                self.wr(td + 4, ctrl);
                self.sts |= STS_ERROR;
                if ctrl & TD_IOC != 0 {
                    *ints |= INT_IOC;
                }
                TdOutcome::Error
            }
        }
    }
}

impl PciDevice for Uhci {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }
    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        if bar != BAR {
            data.fill(0xff);
            return;
        }
        // Registers are 16-bit (FRBASEADD is two halves, SOFMOD one byte).
        let mut bytes = Vec::with_capacity(8);
        let mut off = offset & !1;
        while bytes.len() < (offset - (offset & !1)) as usize + data.len() {
            bytes.extend_from_slice(&self.read_reg(off).to_le_bytes());
            off += 2;
        }
        let s = (offset & 1) as usize;
        data.copy_from_slice(&bytes[s..s + data.len()]);
    }
    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
        if bar != BAR {
            return;
        }
        match (offset, data.len()) {
            (0x0c, 1) => self.write_reg(0x0c, data[0] as u16),
            (o, 1) => {
                // A byte write to a 16-bit register: merge with what's there
                // (but don't echo write-1-to-clear bits back).
                let cur = self.read_reg(o & !1).to_le_bytes();
                let mut v = if (o & !1) == 0x02 || (o & !1) >= 0x10 {
                    [0, 0]
                } else {
                    cur
                };
                if (o & !1) >= 0x10 {
                    v = [cur[0] & !(PORT_WRITE_CLEAR as u8), cur[1]];
                }
                v[(o & 1) as usize] = data[0];
                self.write_reg(o & !1, u16::from_le_bytes(v));
            }
            (o, n) => {
                for (k, chunk) in data.chunks(2).enumerate().take(n.div_ceil(2)) {
                    let v = if chunk.len() == 2 {
                        u16::from_le_bytes([chunk[0], chunk[1]])
                    } else {
                        chunk[0] as u16
                    };
                    self.write_reg(o + 2 * k as u64, v);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tablet::{SharedTablet, Tablet};
    use super::*;

    const FL: u32 = 0x10000;
    const QH: u32 = 0x20000;
    const TD: u32 = 0x21000;
    const BUF: u32 = 0x22000;

    fn setup() -> (Uhci, GuestMemoryMmap, SharedTablet) {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x100000)]).unwrap();
        let mut u = Uhci::new(mem.clone(), Arc::new(LevelIrq::disconnected()));
        let st = SharedTablet::default();
        u.attach(0, Box::new(Tablet::new(st.clone())));
        (u, mem, st)
    }

    fn w16(u: &mut Uhci, off: u64, v: u16) {
        u.bar_write(BAR, off, &v.to_le_bytes());
    }

    fn r16(u: &mut Uhci, off: u64) -> u16 {
        let mut b = [0; 2];
        u.bar_read(BAR, off, &mut b);
        u16::from_le_bytes(b)
    }

    fn token(pid: u8, addr: u8, ep: u8, len: usize) -> u32 {
        let ml = (len as u32).wrapping_sub(1) & 0x7ff;
        pid as u32 | (addr as u32) << 8 | (ep as u32) << 15 | ml << 21
    }

    /// Point every frame at one QH holding `tds` (pid, len, data).
    fn schedule(mem: &GuestMemoryMmap, tds: &[(u8, usize, &[u8])]) {
        for i in 0..1024u32 {
            mem.write_obj(QH | LINK_QH, GuestAddress((FL + i * 4) as u64))
                .unwrap();
        }
        mem.write_obj(LINK_TERMINATE, GuestAddress(QH as u64))
            .unwrap();
        mem.write_obj(TD, GuestAddress((QH + 4) as u64)).unwrap();
        for (i, (pid, len, data)) in tds.iter().enumerate() {
            let td = TD + i as u32 * 16;
            let buf = BUF + i as u32 * 0x100;
            let next = if i + 1 == tds.len() {
                LINK_TERMINATE
            } else {
                td + 16
            };
            mem.write_obj(next, GuestAddress(td as u64)).unwrap();
            mem.write_obj(TD_ACTIVE | TD_IOC | 3 << 27, GuestAddress((td + 4) as u64))
                .unwrap();
            mem.write_obj(token(*pid, 0, 0, *len), GuestAddress((td + 8) as u64))
                .unwrap();
            mem.write_obj(buf, GuestAddress((td + 12) as u64)).unwrap();
            mem.write_slice(data, GuestAddress(buf as u64)).unwrap();
        }
    }

    fn start(u: &mut Uhci) {
        u.bar_write(BAR, 0x08, &FL.to_le_bytes());
        w16(u, 0x04, INTR_IOC | INTR_SHORT | INTR_TIMEOUT_CRC);
        w16(u, 0x00, CMD_RS);
    }

    #[test]
    fn registers_and_ports() {
        let (mut u, _, _) = setup();
        assert_eq!(u.config().read(0), 0x7020_8086);
        assert_eq!(r16(&mut u, 0x02) & STS_HALTED, STS_HALTED);
        assert_eq!(r16(&mut u, 0x10), PORT_ALWAYS_ONE | PORT_CCS | PORT_CSC);
        assert_eq!(r16(&mut u, 0x12), PORT_ALWAYS_ONE);
        // Clear the change bit, reset, then enable.
        w16(&mut u, 0x10, PORT_CSC);
        assert_eq!(r16(&mut u, 0x10), PORT_ALWAYS_ONE | PORT_CCS);
        w16(&mut u, 0x10, PORT_RESET);
        w16(&mut u, 0x10, 0);
        w16(&mut u, 0x10, PORT_EN);
        assert_eq!(r16(&mut u, 0x10), PORT_ALWAYS_ONE | PORT_CCS | PORT_EN);
        // No device on port 2: it can't be enabled.
        w16(&mut u, 0x12, PORT_EN);
        assert_eq!(r16(&mut u, 0x12) & PORT_EN, 0);
        // Run and halt.
        start(&mut u);
        assert_eq!(r16(&mut u, 0x02) & STS_HALTED, 0);
        w16(&mut u, 0x00, 0);
        assert_eq!(r16(&mut u, 0x02) & STS_HALTED, STS_HALTED);
        // Frame list base keeps only 4 KiB alignment.
        u.bar_write(BAR, 0x08, &0x1234_5678u32.to_le_bytes());
        let mut b = [0; 4];
        u.bar_read(BAR, 0x08, &mut b);
        assert_eq!(u32::from_le_bytes(b), 0x1234_5000);
    }

    #[test]
    fn control_transfer_through_the_schedule() {
        let (mut u, mem, _) = setup();
        w16(&mut u, 0x10, PORT_EN);
        // GET_DESCRIPTOR(device, 18) in 8-byte packets, then status out.
        schedule(
            &mem,
            &[
                (PID_SETUP, 8, &[0x80, 6, 0, 1, 0, 0, 18, 0]),
                (PID_IN, 8, &[]),
                (PID_IN, 8, &[]),
                (PID_IN, 8, &[]),
                (PID_OUT, 0, &[]),
            ],
        );
        start(&mut u);
        u.run_frame();
        let mut desc = [0u8; 18];
        for i in 0..3u32 {
            let n = if i == 2 { 2 } else { 8 };
            mem.read_slice(
                &mut desc[(i * 8) as usize..(i * 8) as usize + n],
                GuestAddress((BUF + (i + 1) * 0x100) as u64),
            )
            .unwrap();
        }
        assert_eq!(&desc[..4], &[18, 1, 0x10, 0x01]);
        // Every TD done; the short last IN reports 2 bytes (encoded 1).
        let ctrl: u32 = mem
            .read_obj(GuestAddress((TD + 3 * 16 + 4) as u64))
            .unwrap();
        assert_eq!(ctrl & TD_ACTIVE, 0);
        assert_eq!(ctrl & 0x7ff, 1);
        let status: u32 = mem
            .read_obj(GuestAddress((TD + 4 * 16 + 4) as u64))
            .unwrap();
        assert_eq!(status & 0x7ff, 0x7ff);
        // The queue ran dry and an interrupt is due.
        let el: u32 = mem.read_obj(GuestAddress((QH + 4) as u64)).unwrap();
        assert_eq!(el & LINK_TERMINATE, LINK_TERMINATE);
        assert!(u.interrupt_pending());
        assert_eq!(r16(&mut u, 0x02) & STS_USBINT, STS_USBINT);
        w16(&mut u, 0x02, STS_USBINT);
        assert!(!u.interrupt_pending());
        assert_eq!(r16(&mut u, 0x06), 1);
    }

    #[test]
    fn short_packet_with_spd_stops_the_queue() {
        let (mut u, mem, _) = setup();
        w16(&mut u, 0x10, PORT_EN);
        schedule(
            &mem,
            &[
                (PID_SETUP, 8, &[0x80, 0, 0, 0, 0, 0, 2, 0]),
                (PID_IN, 8, &[]),
                (PID_OUT, 0, &[]),
            ],
        );
        let ctrl: u32 = mem.read_obj(GuestAddress((TD + 16 + 4) as u64)).unwrap();
        mem.write_obj(ctrl | TD_SPD, GuestAddress((TD + 16 + 4) as u64))
            .unwrap();
        start(&mut u);
        u.run_frame();
        let el: u32 = mem.read_obj(GuestAddress((QH + 4) as u64)).unwrap();
        assert_eq!(el, TD + 16, "the queue stays on the short TD");
        let status: u32 = mem
            .read_obj(GuestAddress((TD + 2 * 16 + 4) as u64))
            .unwrap();
        assert_eq!(status & TD_ACTIVE, TD_ACTIVE, "the status stage didn't run");
        assert!(u.interrupt_pending());
    }

    #[test]
    fn nobody_at_the_address_times_out() {
        let (mut u, mem, _) = setup();
        // Port not enabled: nobody answers.
        schedule(&mem, &[(PID_SETUP, 8, &[0x80, 6, 0, 1, 0, 0, 18, 0])]);
        start(&mut u);
        u.run_frame();
        let ctrl: u32 = mem.read_obj(GuestAddress((TD + 4) as u64)).unwrap();
        assert_eq!(ctrl & (TD_ACTIVE | TD_TIMEOUT), TD_TIMEOUT);
        assert_eq!(r16(&mut u, 0x02) & STS_ERROR, STS_ERROR);
        assert!(u.interrupt_pending());
    }

    #[test]
    fn interrupt_endpoint_naks_until_the_pointer_moves() {
        let (mut u, mem, st) = setup();
        w16(&mut u, 0x10, PORT_EN);
        // Configure the tablet first.
        schedule(
            &mem,
            &[
                (PID_SETUP, 8, &[0x00, 9, 1, 0, 0, 0, 0, 0]),
                (PID_IN, 0, &[]),
            ],
        );
        start(&mut u);
        u.run_frame();
        w16(&mut u, 0x02, STS_USBINT);
        // Now an interrupt IN on endpoint 1.
        schedule(&mem, &[(PID_IN, 8, &[])]);
        mem.write_obj(token(PID_IN, 0, 1, 8), GuestAddress((TD + 8) as u64))
            .unwrap();
        st.lock().unwrap().update(0, 0, 0, 0);
        u.run_frame(); // the reset left a report due
        w16(&mut u, 0x02, STS_USBINT);
        schedule(&mem, &[(PID_IN, 8, &[])]);
        mem.write_obj(token(PID_IN, 0, 1, 8), GuestAddress((TD + 8) as u64))
            .unwrap();
        u.run_frame();
        let ctrl: u32 = mem.read_obj(GuestAddress((TD + 4) as u64)).unwrap();
        assert_eq!(ctrl & (TD_ACTIVE | TD_NAK), TD_ACTIVE | TD_NAK);
        assert!(!u.interrupt_pending());
        st.lock().unwrap().update(100, 200, 1, 0);
        u.run_frame();
        let ctrl: u32 = mem.read_obj(GuestAddress((TD + 4) as u64)).unwrap();
        assert_eq!(ctrl & TD_ACTIVE, 0);
        assert_eq!(ctrl & 0x7ff, 5);
        let mut rep = [0u8; 6];
        mem.read_slice(&mut rep, GuestAddress(BUF as u64)).unwrap();
        assert_eq!(rep, [1, 100, 0, 200, 0, 0]);
        assert!(u.interrupt_pending());
    }

    #[test]
    fn schedule_loops_are_cut() {
        let (mut u, mem, _) = setup();
        for i in 0..1024u32 {
            mem.write_obj(QH | LINK_QH, GuestAddress((FL + i * 4) as u64))
                .unwrap();
        }
        // QH links to itself, element list empty.
        mem.write_obj(QH | LINK_QH, GuestAddress(QH as u64))
            .unwrap();
        mem.write_obj(LINK_TERMINATE, GuestAddress((QH + 4) as u64))
            .unwrap();
        start(&mut u);
        u.run_frame();
        assert_eq!(r16(&mut u, 0x06), 1);
    }

    #[test]
    fn hcreset_restores_defaults() {
        let (mut u, _, _) = setup();
        start(&mut u);
        w16(&mut u, 0x10, PORT_EN);
        w16(&mut u, 0x00, CMD_HCRESET);
        assert_eq!(r16(&mut u, 0x00), 0);
        assert_eq!(r16(&mut u, 0x04), 0);
        assert_eq!(r16(&mut u, 0x02), STS_HALTED);
        assert_eq!(r16(&mut u, 0x10), PORT_ALWAYS_ONE | PORT_CCS | PORT_CSC);
        let mut b = [0u8; 1];
        u.bar_read(BAR, 0x0c, &mut b);
        assert_eq!(b[0], 0x40);
    }
}
