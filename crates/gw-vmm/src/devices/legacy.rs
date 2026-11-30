//! Legacy PC devices: 16550 UART, i8042 reset line, CMOS RTC.

use std::io::Write;
use std::sync::Arc;

use vm_superio::{Serial, Trigger};
use vmm_sys_util::eventfd::EventFd;

use super::bus::BusDevice;
use crate::VmControl;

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

/// Port 0x60-0x64. We only implement the CPU reset command (0xFE to 0x64),
/// which Linux uses for `reboot=k`. Keyboard input arrives in phase 2.
pub struct I8042 {
    control: Arc<VmControl>,
}

impl I8042 {
    pub fn new(control: Arc<VmControl>) -> Self {
        Self { control }
    }
}

impl BusDevice for I8042 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        // Status register (0x64): output buffer empty, input buffer empty.
        let _ = offset;
        data.fill(0);
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        if offset == 4 && data.first() == Some(&0xfe) {
            log::info!("guest requested reset via i8042");
            self.control.request_reset();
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
        }
    }

    fn register(&self, idx: u8) -> u8 {
        let (s, m, h, dow, d, mo, y) = self.clock.now();
        match idx {
            0x00 => bcd(s),
            0x02 => bcd(m),
            0x04 => bcd(h),
            0x06 => bcd(dow),
            0x07 => bcd(d),
            0x08 => bcd(mo),
            0x09 => bcd((y % 100) as u8),
            0x32 => bcd((y / 100) as u8),
            0x0a => 0x26, // 32.768 kHz, 1024 Hz, UIP clear
            0x0b => 0x02, // 24-hour, BCD
            0x0c => 0x00,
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
                // Clock registers are read-only from the guest's point of view.
                if i > 0x0d && i != 0x32 {
                    self.nvram[i] = data[0];
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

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
    fn i8042_reset_requests_reset() {
        let control = Arc::new(VmControl::new().unwrap());
        let mut k = I8042::new(control.clone());
        k.write(4, &[0xfe]);
        assert!(control.reset_requested());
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
