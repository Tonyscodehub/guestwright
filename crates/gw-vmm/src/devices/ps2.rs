//! Intel 8042 PS/2 controller with a keyboard and a mouse.
//!
//! Ports 0x60 (data) and 0x64 (status/command); IRQ 1 for the keyboard,
//! IRQ 12 for the mouse. OVMF, Windows (i8042prt) and Linux all drive it.
//!
//! Host input arrives as PC scancode set 1 (what the controller presents
//! when translation is on, as every modern OS leaves it) and as relative
//! mouse motion.

use std::collections::VecDeque;
use std::sync::Arc;

use super::bus::BusDevice;
use super::irq::LevelIrq;
use crate::VmControl;

const STATUS_OBF: u8 = 0x01;
const STATUS_SYS: u8 = 0x04;
const STATUS_CMD: u8 = 0x08;
const STATUS_UNLOCKED: u8 = 0x10;
const STATUS_AUX: u8 = 0x20;

const CCB_KBD_INT: u8 = 0x01;
const CCB_AUX_INT: u8 = 0x02;
const CCB_SYS: u8 = 0x04;
const CCB_KBD_DISABLE: u8 = 0x10;
const CCB_AUX_DISABLE: u8 = 0x20;
const CCB_XLAT: u8 = 0x40;

const ACK: u8 = 0xfa;
const QUEUE_LIMIT: usize = 256;

#[derive(Default)]
struct Keyboard {
    scanning: bool,
    /// Command waiting for its argument byte.
    pending: Option<u8>,
    set: u8,
}

#[derive(Default)]
struct Mouse {
    reporting: bool,
    pending: Option<u8>,
    /// Last three sample rates, to spot the IntelliMouse wheel unlock (200, 100, 80).
    rates: [u8; 3],
    wheel: bool,
    buttons: u8,
    sample_rate: u8,
    resolution: u8,
    /// Motion not yet sent: it's folded into one packet that goes out when
    /// the guest has read the previous one, so a slow reader never falls
    /// behind (stale motion would make the pointer lag for seconds).
    acc: (i32, i32, i32),
    /// Buttons changed since the last packet.
    buttons_dirty: bool,
}

pub struct I8042 {
    control: Arc<VmControl>,
    kbd_irq: Arc<LevelIrq>,
    aux_irq: Arc<LevelIrq>,
    /// Bytes waiting in the output buffer: (byte, from the mouse?)
    out: VecDeque<(u8, bool)>,
    last: u8,
    ccb: u8,
    pending: Option<u8>,
    last_was_cmd: bool,
    kbd: Keyboard,
    mouse: Mouse,
    /// A read happened since the last watchdog tick.
    read_since_tick: bool,
    /// Counters for the health log.
    stats: Ps2Stats,
}

#[derive(Default, Clone, Copy)]
pub struct Ps2Stats {
    pub key_bytes: u64,
    pub mouse_packets: u64,
    pub reads: u64,
    pub dropped: u64,
    pub rescued: u64,
}

impl I8042 {
    pub fn new(control: Arc<VmControl>, kbd_irq: Arc<LevelIrq>, aux_irq: Arc<LevelIrq>) -> Self {
        Self {
            control,
            kbd_irq,
            aux_irq,
            out: VecDeque::new(),
            last: 0,
            ccb: CCB_KBD_INT | CCB_SYS | CCB_XLAT,
            pending: None,
            last_was_cmd: false,
            kbd: Keyboard {
                scanning: true,
                set: 2,
                ..Default::default()
            },
            mouse: Mouse {
                sample_rate: 100,
                resolution: 2,
                ..Default::default()
            },
            read_since_tick: false,
            stats: Ps2Stats::default(),
        }
    }

    fn push(&mut self, b: u8, aux: bool) {
        if self.out.len() >= QUEUE_LIMIT {
            self.stats.dropped += 1;
            return;
        }
        let was_empty = self.out.is_empty();
        self.out.push_back((b, aux));
        if was_empty {
            self.notify();
        }
    }

    /// Raise the interrupt for whatever is at the head of the buffer.
    fn notify(&self) {
        match self.out.front() {
            Some((_, false)) if self.ccb & CCB_KBD_INT != 0 => self.kbd_irq.raise(),
            Some((_, true)) if self.ccb & CCB_AUX_INT != 0 => self.aux_irq.raise(),
            _ => {}
        }
    }

    // ---- host input ----

    /// Keys from the host, as scancode set 1 bytes (make or break codes).
    pub fn key(&mut self, set1: &[u8]) {
        if !self.kbd.scanning || self.ccb & CCB_KBD_DISABLE != 0 {
            return;
        }
        for &b in set1 {
            self.stats.key_bytes += 1;
            self.push(b, false);
        }
    }

    /// Relative mouse motion (dy positive = down, as on screen) and buttons
    /// (bit 0 left, 1 right, 2 middle).
    pub fn mouse(&mut self, dx: i32, dy: i32, wheel: i32, buttons: u8) {
        if !self.mouse.reporting || self.ccb & CCB_AUX_DISABLE != 0 {
            self.mouse.buttons = buttons;
            return;
        }
        if buttons != self.mouse.buttons {
            self.mouse.buttons_dirty = true;
        }
        self.mouse.buttons = buttons;
        // PS/2 counts up as positive.
        let a = &mut self.mouse.acc;
        a.0 = (a.0 + dx).clamp(-4096, 4096);
        a.1 = (a.1 - dy).clamp(-4096, 4096);
        a.2 = (a.2 + wheel).clamp(-8, 7);
        self.flush_mouse();
    }

    /// Send accumulated motion if no mouse packet is waiting to be read.
    fn flush_mouse(&mut self) {
        if self.out.iter().any(|(_, aux)| *aux) {
            return;
        }
        let (ax, ay, aw) = self.mouse.acc;
        if ax == 0 && ay == 0 && aw == 0 && !self.mouse.buttons_dirty {
            return;
        }
        let sx = ax.clamp(-255, 255);
        let sy = ay.clamp(-255, 255);
        self.mouse.acc = (ax - sx, ay - sy, 0);
        self.mouse.buttons_dirty = false;
        self.stats.mouse_packets += 1;
        self.mouse_packet(sx, sy, aw);
    }

    fn mouse_packet(&mut self, dx: i32, dy: i32, wheel: i32) {
        let mut b0 = 0x08 | (self.mouse.buttons & 0x07);
        if dx < 0 {
            b0 |= 0x10;
        }
        if dy < 0 {
            b0 |= 0x20;
        }
        self.push(b0, true);
        self.push(dx as u8, true);
        self.push(dy as u8, true);
        if self.mouse.wheel {
            self.push((wheel.clamp(-8, 7) as i8) as u8, true);
        }
    }

    // ---- guest-facing ----

    fn status(&self) -> u8 {
        let mut s = STATUS_UNLOCKED;
        if self.ccb & CCB_SYS != 0 {
            s |= STATUS_SYS;
        }
        if self.last_was_cmd {
            s |= STATUS_CMD;
        }
        if let Some((_, aux)) = self.out.front() {
            s |= STATUS_OBF;
            if *aux {
                s |= STATUS_AUX;
            }
        }
        s
    }

    fn read_data(&mut self) -> u8 {
        if let Some((b, _)) = self.out.pop_front() {
            self.last = b;
            self.stats.reads += 1;
            self.read_since_tick = true;
            self.flush_mouse();
            self.notify();
        }
        self.last
    }

    /// Called every few milliseconds. If data is waiting and the guest hasn't
    /// read anything since the last tick, signal again: an edge-triggered
    /// interrupt that arrived while the guest had the line masked is simply
    /// lost, and with it every byte queued behind it.
    pub fn tick(&mut self) {
        if !self.out.is_empty() && !self.read_since_tick {
            self.stats.rescued += 1;
            self.notify();
        }
        self.read_since_tick = false;
    }

    pub fn stats(&self) -> Ps2Stats {
        self.stats
    }

    fn controller_command(&mut self, cmd: u8) {
        match cmd {
            0x20 => self.push(self.ccb, false),
            0x60 | 0xd1 | 0xd2 | 0xd3 | 0xd4 => self.pending = Some(cmd),
            0xa7 => self.ccb |= CCB_AUX_DISABLE,
            0xa8 => self.ccb &= !CCB_AUX_DISABLE,
            0xa9 => self.push(0x00, false), // aux port test: OK
            0xaa => self.push(0x55, false), // self test: OK
            0xab => self.push(0x00, false), // keyboard port test: OK
            0xad => self.ccb |= CCB_KBD_DISABLE,
            0xae => self.ccb &= !CCB_KBD_DISABLE,
            0xc0 => self.push(0x80, false), // input port: keyboard not inhibited
            0xd0 => self.push(0x03, false), // output port: A20 on, not in reset
            0xfe => {
                log::info!("guest requested reset via the 8042");
                self.control.request_reset();
            }
            0xf0..=0xff => {} // other output-port pulses: nothing to do
            _ => log::debug!("i8042: unhandled command {cmd:#x}"),
        }
    }

    fn controller_data(&mut self, cmd: u8, b: u8) {
        match cmd {
            0x60 => self.ccb = b,
            0xd1 => {
                if b & 0x01 == 0 {
                    self.control.request_reset();
                }
            }
            0xd2 => self.push(b, false),
            0xd3 => self.push(b, true),
            0xd4 => self.mouse_command(b),
            _ => {}
        }
    }

    fn keyboard_command(&mut self, b: u8) {
        if let Some(cmd) = self.kbd.pending.take() {
            match cmd {
                0xf0 if b == 0 => {
                    self.push(ACK, false);
                    let set = self.kbd.set;
                    self.push(set, false);
                }
                0xf0 => {
                    self.kbd.set = b;
                    self.push(ACK, false);
                }
                _ => self.push(ACK, false), // 0xED LEDs, 0xF3 typematic
            }
            return;
        }
        match b {
            0xed | 0xf0 | 0xf3 => {
                self.kbd.pending = Some(b);
                self.push(ACK, false);
            }
            0xee => self.push(0xee, false),
            0xf2 => {
                for x in [ACK, 0xab, 0x83] {
                    self.push(x, false);
                }
            }
            0xf4 => {
                self.kbd.scanning = true;
                self.push(ACK, false);
            }
            0xf5 => {
                self.kbd.scanning = false;
                self.push(ACK, false);
            }
            0xf6 => {
                self.kbd.scanning = true;
                self.push(ACK, false);
            }
            0xff => {
                self.kbd.scanning = true;
                self.kbd.set = 2;
                self.push(ACK, false);
                self.push(0xaa, false); // self-test passed
            }
            _ => self.push(ACK, false),
        }
    }

    fn mouse_command(&mut self, b: u8) {
        if let Some(cmd) = self.mouse.pending.take() {
            match cmd {
                0xf3 => {
                    self.mouse.sample_rate = b;
                    self.mouse.rates = [self.mouse.rates[1], self.mouse.rates[2], b];
                    if self.mouse.rates == [200, 100, 80] {
                        self.mouse.wheel = true;
                    }
                }
                0xe8 => self.mouse.resolution = b,
                _ => {}
            }
            self.push(ACK, true);
            return;
        }
        match b {
            0xe8 | 0xf3 => {
                self.mouse.pending = Some(b);
                self.push(ACK, true);
            }
            0xe9 => {
                self.push(ACK, true);
                let st = (self.mouse.reporting as u8) << 5 | (self.mouse.buttons & 7);
                for x in [st, self.mouse.resolution, self.mouse.sample_rate] {
                    self.push(x, true);
                }
            }
            0xf2 => {
                self.push(ACK, true);
                self.push(if self.mouse.wheel { 0x03 } else { 0x00 }, true);
            }
            0xf4 => {
                self.mouse.reporting = true;
                self.push(ACK, true);
            }
            0xf5 => {
                self.mouse.reporting = false;
                self.mouse.acc = (0, 0, 0);
                self.push(ACK, true);
            }
            0xf6 => {
                self.mouse.reporting = false;
                self.mouse.sample_rate = 100;
                self.mouse.resolution = 2;
                self.push(ACK, true);
            }
            0xff => {
                self.mouse = Mouse {
                    sample_rate: 100,
                    resolution: 2,
                    ..Default::default()
                };
                for x in [ACK, 0xaa, 0x00] {
                    self.push(x, true);
                }
            }
            _ => self.push(ACK, true), // E6/E7 scaling, EA stream, F0 remote, …
        }
    }
}

impl BusDevice for I8042 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let v = match offset {
            0 => self.read_data(),
            4 => self.status(),
            _ => 0xff,
        };
        data.fill(v);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let Some(&b) = data.first() else { return };
        match offset {
            4 => {
                self.last_was_cmd = true;
                self.controller_command(b);
            }
            0 => {
                self.last_was_cmd = false;
                match self.pending.take() {
                    Some(cmd) => self.controller_data(cmd, b),
                    None => self.keyboard_command(b),
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev() -> (I8042, Arc<VmControl>) {
        let c = Arc::new(VmControl::new().unwrap());
        let d = I8042::new(
            c.clone(),
            Arc::new(LevelIrq::disconnected()),
            Arc::new(LevelIrq::disconnected()),
        );
        (d, c)
    }

    fn cmd(d: &mut I8042, b: u8) {
        d.write(4, &[b]);
    }
    fn out(d: &mut I8042, b: u8) {
        d.write(0, &[b]);
    }
    fn status(d: &mut I8042) -> u8 {
        let mut s = [0u8];
        d.read(4, &mut s);
        s[0]
    }
    fn drain(d: &mut I8042) -> Vec<u8> {
        let mut v = vec![];
        while status(d) & STATUS_OBF != 0 {
            let mut b = [0u8];
            d.read(0, &mut b);
            v.push(b[0]);
        }
        v
    }

    #[test]
    fn controller_self_tests() {
        let (mut d, _) = dev();
        cmd(&mut d, 0xaa);
        assert_eq!(drain(&mut d), vec![0x55]);
        cmd(&mut d, 0xab);
        cmd(&mut d, 0xa9);
        assert_eq!(drain(&mut d), vec![0x00, 0x00]);
    }

    #[test]
    fn config_byte_round_trip() {
        let (mut d, _) = dev();
        cmd(&mut d, 0x60);
        out(&mut d, 0x47);
        cmd(&mut d, 0x20);
        assert_eq!(drain(&mut d), vec![0x47]);
    }

    #[test]
    fn keyboard_reset_and_identify() {
        let (mut d, _) = dev();
        out(&mut d, 0xff);
        assert_eq!(drain(&mut d), vec![ACK, 0xaa]);
        out(&mut d, 0xf2);
        assert_eq!(drain(&mut d), vec![ACK, 0xab, 0x83]);
        out(&mut d, 0xed);
        out(&mut d, 0x02);
        assert_eq!(
            drain(&mut d),
            vec![ACK, ACK],
            "LED command and its argument"
        );
    }

    #[test]
    fn keys_flow_through_unless_disabled() {
        let (mut d, _) = dev();
        d.key(&[0x1e, 0x9e]); // 'A' make, break
        assert_eq!(drain(&mut d), vec![0x1e, 0x9e]);
        cmd(&mut d, 0xad);
        d.key(&[0x1e]);
        assert!(drain(&mut d).is_empty());
    }

    #[test]
    fn mouse_reset_enable_and_packets() {
        let (mut d, _) = dev();
        cmd(&mut d, 0xd4);
        out(&mut d, 0xff);
        assert_eq!(
            status(&mut d) & STATUS_AUX,
            STATUS_AUX,
            "mouse bytes flagged as aux"
        );
        assert_eq!(drain(&mut d), vec![ACK, 0xaa, 0x00]);
        d.mouse(5, 5, 0, 0);
        assert!(drain(&mut d).is_empty(), "not reporting yet");
        cmd(&mut d, 0xd4);
        out(&mut d, 0xf4);
        assert_eq!(drain(&mut d), vec![ACK]);
        d.mouse(10, 3, 0, 1); // right 10, down 3, left button
        assert_eq!(drain(&mut d), vec![0x08 | 0x01 | 0x20, 10, (-3i8) as u8]);
    }

    #[test]
    fn motion_is_merged_while_the_guest_is_behind() {
        let (mut d, _) = dev();
        cmd(&mut d, 0xd4);
        out(&mut d, 0xf4);
        drain(&mut d);
        // Ten moves before the guest reads anything: one packet queued, the
        // rest folded into the next.
        for _ in 0..10 {
            d.mouse(3, 0, 0, 0);
        }
        assert_eq!(d.out.len(), 3);
        let bytes = drain(&mut d);
        assert_eq!(bytes, vec![0x08, 3, 0, 0x08, 27, 0]);
    }

    #[test]
    fn watchdog_signals_again_when_the_guest_misses_one() {
        let (mut d, _) = dev();
        d.key(&[0x1e]);
        d.tick(); // nothing read since: signal again
        assert_eq!(d.stats().rescued, 1);
        drain(&mut d);
        d.key(&[0x1e]);
        d.read_since_tick = true;
        d.tick(); // the guest is reading: leave it be
        assert_eq!(d.stats().rescued, 1);
    }

    #[test]
    fn large_motion_splits_into_packets() {
        let (mut d, _) = dev();
        cmd(&mut d, 0xd4);
        out(&mut d, 0xf4);
        drain(&mut d);
        d.mouse(600, 0, 0, 0);
        assert_eq!(drain(&mut d).len(), 9, "255 + 255 + 90");
    }

    #[test]
    fn intellimouse_wheel_unlock() {
        let (mut d, _) = dev();
        for r in [200u8, 100, 80] {
            cmd(&mut d, 0xd4);
            out(&mut d, 0xf3);
            cmd(&mut d, 0xd4);
            out(&mut d, r);
        }
        cmd(&mut d, 0xd4);
        out(&mut d, 0xf2);
        assert_eq!(drain(&mut d).last(), Some(&0x03));
        cmd(&mut d, 0xd4);
        out(&mut d, 0xf4);
        drain(&mut d);
        d.mouse(0, 0, -1, 0);
        assert_eq!(drain(&mut d).len(), 4, "4-byte packets with a wheel");
    }

    #[test]
    fn resets() {
        let (mut d, c) = dev();
        cmd(&mut d, 0xfe);
        assert!(c.reset_requested());
        let (mut d, c) = dev();
        cmd(&mut d, 0xd1);
        out(&mut d, 0x00);
        assert!(c.reset_requested());
    }
}
