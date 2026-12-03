//! Legacy PC devices: 16550 UART, i8042 reset line, CMOS RTC.

use std::io::Write;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use vm_superio::{Serial, Trigger};
use vmm_sys_util::eventfd::EventFd;

use super::bus::BusDevice;
use super::irq::LevelIrq;

/// Fires an eventfd that KVM has registered as an irqfd.
pub struct IrqTrigger(pub EventFd);

impl Trigger for IrqTrigger {
    type E = std::io::Error;
    fn trigger(&self) -> std::io::Result<()> {
        self.0.write(1)
    }
}

impl IrqTrigger {
    pub fn try_clone(&self) -> std::io::Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }
}

/// COM1. Output goes to any writer (stdout by default); input arrives via
/// `enqueue`.
pub struct SerialPort<W: Write + Send> {
    inner: Serial<IrqTrigger, vm_superio::serial::NoEvents, W>,
}

impl<W: Write + Send> SerialPort<W> {
    pub fn new(irq: IrqTrigger, out: W) -> Self {
        Self {
            inner: Serial::new(irq, out),
        }
    }

    pub fn enqueue(&mut self, bytes: &[u8]) {
        // A full FIFO drops input, as real hardware would.
        let _ = self.inner.enqueue_raw_bytes(bytes);
    }

    pub fn fifo_capacity(&self) -> usize {
        self.inner.fifo_capacity()
    }
}

impl<W: Write + Send> BusDevice for SerialPort<W> {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if data.len() == 1 {
            data[0] = self.inner.read(offset as u8);
        }
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        if data.len() == 1 {
            let _ = self.inner.write(offset as u8, data[0]);
        }
    }
}

/// Source of wall-clock time, swappable for tests.
pub trait Clock: Send {
    /// (seconds, minutes, hours, day-of-week 1-7, day, month, full year), UTC.
    fn now(&self) -> (u8, u8, u8, u8, u8, u8, u16);
}

pub struct HostClock;

impl Clock for HostClock {
    fn now(&self) -> (u8, u8, u8, u8, u8, u8, u16) {
        // SAFETY: time() and gmtime_r() with valid pointers.
        unsafe {
            let t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            libc::gmtime_r(&t, &mut tm);
            (
                tm.tm_sec as u8,
                tm.tm_min as u8,
                tm.tm_hour as u8,
                (tm.tm_wday + 1) as u8,
                tm.tm_mday as u8,
                (tm.tm_mon + 1) as u8,
                (tm.tm_year + 1900) as u16,
            )
        }
    }
}

/// MC146818 CMOS/RTC at ports 0x70-0x71: BCD, 24-hour, always valid, never
/// mid-update. Also carries the memory-size bytes firmware reads.
pub struct Cmos {
    index: u8,
    nvram: [u8; 128],
    clock: Box<dyn Clock>,
    rtc: Arc<RtcState>,
}

// Status register bits.
const REG_A_RATE: u8 = 0x0f;
const REG_B_SET: u8 = 0x80;
const REG_B_PIE: u8 = 0x40;
const REG_B_UIE: u8 = 0x10;
const REG_B_BINARY: u8 = 0x04;
const REG_C_IRQF: u8 = 0x80;
const REG_C_PF: u8 = 0x40;
const REG_C_UF: u8 = 0x10;

/// The RTC's interrupt side: periodic (IRQ 8 at the Register A rate) and
/// once-a-second update-ended interrupts. Windows uses the periodic one as
/// its clock tick when there's no HPET.
#[derive(Default)]
pub struct RtcState {
    reg_a: std::sync::atomic::AtomicU8,
    reg_b: std::sync::atomic::AtomicU8,
    flags: std::sync::atomic::AtomicU8,
    irq: Mutex<Option<Arc<LevelIrq>>>,
}

impl RtcState {
    fn new() -> Self {
        let s = Self::default();
        s.reg_a.store(0x26, Ordering::SeqCst); // 32.768 kHz base, 1024 Hz
        s.reg_b.store(0x02, Ordering::SeqCst); // 24-hour, BCD, no interrupts
        s
    }

    /// Periodic interrupt rate in Hz, if enabled.
    pub fn periodic_hz(&self) -> Option<u32> {
        if self.reg_b.load(Ordering::SeqCst) & REG_B_PIE == 0 {
            return None;
        }
        match self.reg_a.load(Ordering::SeqCst) & REG_A_RATE {
            0 => None,
            1 => Some(256),
            2 => Some(128),
            r => Some(32768 >> (r - 1)),
        }
    }

    /// Set interrupt flags; raise IRQ 8 if this is a new, enabled interrupt.
    fn fire(&self, flag: u8, enable: u8) {
        let b = self.reg_b.load(Ordering::SeqCst);
        let mut new = flag;
        if b & enable != 0 {
            new |= REG_C_IRQF;
        }
        let old = self.flags.fetch_or(new, Ordering::SeqCst);
        // The line stays high until Register C is read: only a fresh IRQF
        // makes an edge.
        if new & REG_C_IRQF != 0 && old & REG_C_IRQF == 0 {
            if let Some(irq) = self.irq.lock().unwrap().as_ref() {
                irq.raise();
            }
        }
    }

    pub fn periodic_tick(&self) {
        self.fire(REG_C_PF, REG_B_PIE);
    }

    pub fn update_tick(&self) {
        self.fire(REG_C_UF, REG_B_UIE);
    }

    /// Reading Register C returns and clears the flags.
    fn take_flags(&self) -> u8 {
        self.flags.swap(0, Ordering::SeqCst)
    }
}

/// Run the RTC's interrupt clock on its own thread.
pub fn spawn_rtc_timer(
    rtc: Arc<RtcState>,
    irq: Arc<LevelIrq>,
    control: Arc<crate::VmControl>,
) -> std::io::Result<()> {
    *rtc.irq.lock().unwrap() = Some(irq);
    std::thread::Builder::new()
        .name("rtc".into())
        .spawn(move || {
            use std::time::{Duration, Instant};
            let mut next = Instant::now();
            let mut next_second = Instant::now() + Duration::from_secs(1);
            while !control.should_exit() {
                let now = Instant::now();
                if now >= next_second {
                    rtc.update_tick();
                    next_second += Duration::from_secs(1);
                }
                match rtc.periodic_hz() {
                    Some(hz) => {
                        let period = Duration::from_nanos(1_000_000_000 / hz as u64);
                        if now >= next {
                            rtc.periodic_tick();
                            next += period;
                            // Don't try to catch up after a long stall.
                            if Instant::now() > next + period * 4 {
                                next = Instant::now() + period;
                            }
                        }
                        std::thread::sleep(
                            next.saturating_duration_since(Instant::now())
                                .min(Duration::from_millis(10)),
                        );
                    }
                    None => {
                        next = Instant::now();
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        })?;
    Ok(())
}

fn bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

impl Cmos {
    pub fn new(mem_bytes: u64, clock: Box<dyn Clock>) -> Self {
        let mut nvram = [0u8; 128];
        // Extended memory between 1 MiB and 16 MiB in KiB (0x30/0x31), and
        // memory above 16 MiB (below 4 GiB) in 64 KiB units (0x34/0x35).
        let low = mem_bytes.min(crate::layout::MMIO_HOLE_START);
        let ext_kib = ((low.saturating_sub(1 << 20)) >> 10).min(0xffff) as u16;
        nvram[0x30..0x32].copy_from_slice(&ext_kib.to_le_bytes());
        nvram[0x17..0x19].copy_from_slice(&ext_kib.to_le_bytes());
        let above16 = ((low.saturating_sub(16 << 20)) >> 16).min(0xffff) as u16;
        nvram[0x34..0x36].copy_from_slice(&above16.to_le_bytes());
        // Memory above 4 GiB in 64 KiB units (0x5b..0x5d).
        let high = (mem_bytes.saturating_sub(crate::layout::MMIO_HOLE_START)) >> 16;
        nvram[0x5b] = high as u8;
        nvram[0x5c] = (high >> 8) as u8;
        nvram[0x5d] = (high >> 16) as u8;
        Self {
            index: 0,
            nvram,
            clock,
            rtc: Arc::new(RtcState::new()),
        }
    }

    /// The interrupt side, for `spawn_rtc_timer`.
    pub fn rtc(&self) -> Arc<RtcState> {
        self.rtc.clone()
    }

    fn register(&self, idx: u8) -> u8 {
        let (s, m, h, dow, d, mo, y) = self.clock.now();
        let b = self.rtc.reg_b.load(Ordering::SeqCst);
        // BCD unless the guest asked for binary (Register B, DM bit).
        let enc = |v: u8| if b & REG_B_BINARY != 0 { v } else { bcd(v) };
        match idx {
            0x00 => enc(s),
            0x02 => enc(m),
            0x04 => enc(h),
            0x06 => enc(dow),
            0x07 => enc(d),
            0x08 => enc(mo),
            0x09 => enc((y % 100) as u8),
            0x32 => enc((y / 100) as u8),
            0x0a => self.rtc.reg_a.load(Ordering::SeqCst) & 0x7f, // UIP always clear
            0x0b => b,
            0x0c => self.rtc.take_flags(),
            0x0d => 0x80, // RAM and time valid
            i => self.nvram[i as usize & 0x7f],
        }
    }
}

impl BusDevice for Cmos {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if data.len() != 1 {
            return;
        }
        data[0] = match offset {
            0 => self.index,
            1 => self.register(self.index),
            _ => 0xff,
        };
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        if data.len() != 1 {
            return;
        }
        match offset {
            // Bit 7 is the NMI mask; ignore it.
            0 => self.index = data[0] & 0x7f,
            1 => {
                let i = self.index as usize;
                match i {
                    0x0a => self.rtc.reg_a.store(data[0] & 0x7f, Ordering::SeqCst),
                    // Keep 24-hour mode; SET just pauses updates, which we don't model.
                    0x0b => self
                        .rtc
                        .reg_b
                        .store((data[0] & !REG_B_SET) | 0x02, Ordering::SeqCst),
                    // Clock registers are read-only from the guest's point of view.
                    _ if i > 0x0d && i != 0x32 => self.nvram[i] = data[0],
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Fixed;
    impl Clock for Fixed {
        fn now(&self) -> (u8, u8, u8, u8, u8, u8, u16) {
            (59, 35, 14, 2, 30, 11, 2026)
        }
    }

    fn read(c: &mut Cmos, idx: u8) -> u8 {
        c.write(0, &[idx]);
        let mut b = [0u8];
        c.read(1, &mut b);
        b[0]
    }

    #[test]
    fn rtc_reports_bcd_time() {
        let mut c = Cmos::new(1 << 30, Box::new(Fixed));
        assert_eq!(read(&mut c, 0x00), 0x59);
        assert_eq!(read(&mut c, 0x02), 0x35);
        assert_eq!(read(&mut c, 0x04), 0x14);
        assert_eq!(read(&mut c, 0x07), 0x30);
        assert_eq!(read(&mut c, 0x08), 0x11);
        assert_eq!(read(&mut c, 0x09), 0x26);
        assert_eq!(read(&mut c, 0x32), 0x20);
        assert_eq!(read(&mut c, 0x0d), 0x80);
    }

    #[test]
    fn nmi_bit_is_masked_and_nvram_is_writable() {
        let mut c = Cmos::new(1 << 30, Box::new(Fixed));
        c.write(0, &[0x80 | 0x40]);
        c.write(1, &[0xab]);
        assert_eq!(read(&mut c, 0x40), 0xab);
        // Clock registers ignore writes.
        c.write(0, &[0x00]);
        c.write(1, &[0x00]);
        assert_eq!(read(&mut c, 0x00), 0x59);
    }

    #[test]
    fn memory_size_bytes() {
        let mut c = Cmos::new(6 << 30, Box::new(Fixed));
        let above16 = u16::from_le_bytes([read(&mut c, 0x34), read(&mut c, 0x35)]) as u64;
        assert_eq!((above16 << 16) + (16 << 20), crate::layout::MMIO_HOLE_START);
        let high = read(&mut c, 0x5b) as u64
            | (read(&mut c, 0x5c) as u64) << 8
            | (read(&mut c, 0x5d) as u64) << 16;
        assert_eq!(high << 16, (6u64 << 30) - crate::layout::MMIO_HOLE_START);
    }

    #[test]
    fn periodic_interrupt_rate_and_flags() {
        let mut c = Cmos::new(1 << 30, Box::new(Fixed));
        assert_eq!(c.rtc.periodic_hz(), None, "off until PIE is set");
        // Rate 6 (1024 Hz), then enable PIE.
        c.write(0, &[0x0a]);
        c.write(1, &[0x26]);
        c.write(0, &[0x0b]);
        c.write(1, &[0x42]);
        assert_eq!(c.rtc.periodic_hz(), Some(1024));
        c.write(0, &[0x0a]);
        c.write(1, &[0x2f]);
        assert_eq!(c.rtc.periodic_hz(), Some(2));

        c.rtc.periodic_tick();
        assert_eq!(read(&mut c, 0x0c), REG_C_IRQF | REG_C_PF);
        assert_eq!(read(&mut c, 0x0c), 0, "reading C clears it");

        // Update interrupt flag is set even when UIE is off, but no IRQF.
        c.rtc.update_tick();
        assert_eq!(read(&mut c, 0x0c), REG_C_UF);
    }

    #[test]
    fn binary_mode_is_honoured() {
        let mut c = Cmos::new(1 << 30, Box::new(Fixed));
        c.write(0, &[0x0b]);
        c.write(1, &[0x06]);
        assert_eq!(read(&mut c, 0x00), 59);
        assert_eq!(read(&mut c, 0x09), 26);
        assert_eq!(read(&mut c, 0x0b) & 0x02, 0x02, "still 24-hour");
    }

    #[test]
    fn timer_thread_raises_ticks() {
        let c = Cmos::new(1 << 30, Box::new(Fixed));
        let rtc = c.rtc();
        rtc.reg_b.store(0x42, Ordering::SeqCst);
        rtc.reg_a.store(0x26, Ordering::SeqCst);
        let control = Arc::new(crate::VmControl::new().unwrap());
        spawn_rtc_timer(
            rtc.clone(),
            Arc::new(LevelIrq::disconnected()),
            control.clone(),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_ne!(rtc.take_flags() & REG_C_PF, 0);
        control.request_stop();
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn serial_transmits_and_receives() {
        let sink = Sink::default();
        let irq = IrqTrigger(EventFd::new(libc::EFD_NONBLOCK).unwrap());
        let mut s = SerialPort::new(irq, sink.clone());
        for b in b"hi" {
            s.write(0, &[*b]);
        }
        assert_eq!(&*sink.0.lock().unwrap(), b"hi");

        s.enqueue(b"x");
        let mut lsr = [0u8];
        s.read(5, &mut lsr);
        assert_eq!(lsr[0] & 1, 1, "data ready");
        let mut rbr = [0u8];
        s.read(0, &mut rbr);
        assert_eq!(rbr[0], b'x');
    }
}
