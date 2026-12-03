//! A USB HID tablet: an absolute pointer, so the guest's cursor sits exactly
//! where the host's is and nothing has to be captured. Windows and Linux
//! both drive it with their inbox HID drivers.
//!
//! Reports are 6 bytes: buttons, X (0–32767, LE), Y (0–32767, LE), wheel.

use std::sync::{Arc, Mutex};

use super::*;

pub const TABLET_MAX: u16 = 0x7fff;
/// How often (in ms) the host polls for a report.
const POLL_INTERVAL: u8 = 4;
const MAX_PACKET0: u8 = 8;
const REPORT_LEN: usize = 6;

const DEVICE: [u8; 18] = [
    18,
    1, // bLength, DEVICE
    0x10,
    0x01, // USB 1.1
    0,
    0,
    0,           // class from the interface
    MAX_PACKET0, // ep0 max packet
    0x09,
    0x12, // VID 0x1209 (pid.codes)
    0x01,
    0x00, // PID 0x0001
    0x00,
    0x01, // device release 1.00
    1,
    2,
    3, // manufacturer, product, serial strings
    1, // one configuration
];

const REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xa1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xa1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Button)
    0x19, 0x01, //     Usage Minimum (1)
    0x29, 0x03, //     Usage Maximum (3)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, 0x03, //     Report Count (3)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x95, 0x01, //     Report Count (1)
    0x75, 0x05, //     Report Size (5)
    0x81, 0x01, //     Input (Constant)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x15, 0x00, //     Logical Minimum (0)
    0x26, 0xff, 0x7f, // Logical Maximum (32767)
    0x35, 0x00, //     Physical Minimum (0)
    0x46, 0xff, 0x7f, // Physical Maximum (32767)
    0x75, 0x10, //     Report Size (16)
    0x95, 0x02, //     Report Count (2)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x38, //     Usage (Wheel)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7f, //     Logical Maximum (127)
    0x35, 0x00, //     Physical Minimum (same as logical)
    0x45, 0x00, //     Physical Maximum (same as logical)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x06, //     Input (Data, Variable, Relative)
    0xc0, //   End Collection
    0xc0, // End Collection
];

fn hid_descriptor() -> [u8; 9] {
    let len = (REPORT_DESCRIPTOR.len() as u16).to_le_bytes();
    [9, 0x21, 0x11, 0x01, 0, 1, 0x22, len[0], len[1]]
}

fn configuration() -> Vec<u8> {
    let mut v = vec![
        9, 2, 34, 0, // CONFIGURATION, total length 34
        1, 1, 0,    // one interface, configuration 1, no string
        0x80, // bus powered, no remote wakeup (so Windows never suspends it)
        50,   // 100 mA
        9, 4, 0, 0, 1, // INTERFACE 0, alt 0, one endpoint
        3, 0, 0, 0, // HID, no boot subclass, no protocol, no string
    ];
    v.extend_from_slice(&hid_descriptor());
    v.extend_from_slice(&[7, 5, 0x81, 3, REPORT_LEN as u8 + 2, 0, POLL_INTERVAL]);
    debug_assert_eq!(v.len(), 34);
    v
}

/// Where the host's pointer is. The Manager updates it; the guest polls it.
#[derive(Default)]
pub struct TabletState {
    x: u16,
    y: u16,
    buttons: u8,
    wheel: i32,
    dirty: bool,
    /// When the guest last asked for a report (configured devices only).
    last_poll: Option<std::time::Instant>,
}

impl TabletState {
    /// The pointer is at (`x`, `y`), each 0–32767, with `buttons` (bit 0
    /// left, 1 right, 2 middle) down; `wheel` is clicks since the last call.
    pub fn update(&mut self, x: u16, y: u16, buttons: u8, wheel: i8) {
        let (x, y, buttons) = (x.min(TABLET_MAX), y.min(TABLET_MAX), buttons & 7);
        if (x, y, buttons) != (self.x, self.y, self.buttons) || wheel != 0 {
            self.dirty = true;
        }
        (self.x, self.y, self.buttons) = (x, y, buttons);
        self.wheel += wheel as i32;
    }

    /// Is the guest reading the tablet? (Its driver polls continuously.)
    pub fn in_use(&self) -> bool {
        self.last_poll
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(500))
    }

    fn report(&mut self) -> [u8; REPORT_LEN] {
        let wheel = self.wheel.clamp(-127, 127);
        self.wheel -= wheel;
        self.dirty = self.wheel != 0;
        let (x, y) = (self.x.to_le_bytes(), self.y.to_le_bytes());
        [self.buttons, x[0], x[1], y[0], y[1], wheel as i8 as u8]
    }
}

pub type SharedTablet = Arc<Mutex<TabletState>>;

pub struct Tablet {
    state: SharedTablet,
    address: u8,
    pending_address: Option<u8>,
    configuration: u8,
    idle: u8,
    protocol: u8,
    control: Control,
    /// Reports sent, for the health log.
    pub reports: u64,
}

impl Tablet {
    pub fn new(state: SharedTablet) -> Self {
        Self {
            state,
            address: 0,
            pending_address: None,
            configuration: 0,
            idle: 0,
            protocol: 1,
            control: Control::default(),
            reports: 0,
        }
    }

    pub fn configured(&self) -> bool {
        self.configuration != 0
    }

    /// Work out the answer to a request. `None` means stall.
    fn request(&mut self, s: &Setup) -> Option<Vec<u8>> {
        let class = (s.request_type >> 5) & 3 == 1;
        let reply = match (class, s.request_type & 0x80 != 0, s.request) {
            (false, true, GET_DESCRIPTOR) => match (s.value >> 8) as u8 {
                1 => DEVICE.to_vec(),
                2 => configuration(),
                3 => match s.value & 0xff {
                    0 => vec![4, 3, 0x09, 0x04], // English (UK and US alike read 0x0409)
                    1 => string_descriptor("Guestwright"),
                    2 => string_descriptor("Guestwright USB Tablet"),
                    3 => string_descriptor("GW-TABLET-1"),
                    _ => return None,
                },
                0x21 => hid_descriptor().to_vec(),
                0x22 => REPORT_DESCRIPTOR.to_vec(),
                _ => return None,
            },
            (false, true, GET_STATUS) => vec![0, 0],
            (false, true, GET_CONFIGURATION) => vec![self.configuration],
            (false, true, GET_INTERFACE) => vec![0],
            (false, false, SET_ADDRESS) => {
                self.pending_address = Some((s.value & 0x7f) as u8);
                vec![]
            }
            (false, false, SET_CONFIGURATION) => {
                self.configuration = (s.value & 0xff) as u8;
                vec![]
            }
            (false, false, SET_INTERFACE | CLEAR_FEATURE | SET_FEATURE) => vec![],
            // HID class requests.
            (true, true, 0x01) => self.state.lock().unwrap().report().to_vec(), // GET_REPORT
            (true, true, 0x02) => vec![self.idle],                              // GET_IDLE
            (true, true, 0x03) => vec![self.protocol],                          // GET_PROTOCOL
            (true, false, 0x09) => vec![],                                      // SET_REPORT
            (true, false, 0x0a) => {
                self.idle = (s.value >> 8) as u8; // SET_IDLE
                vec![]
            }
            (true, false, 0x0b) => {
                self.protocol = (s.value & 0xff) as u8; // SET_PROTOCOL
                vec![]
            }
            _ => return None,
        };
        Some(reply)
    }

    fn control(&mut self, pid: u8, data: &mut [u8]) -> UsbResult {
        if pid == PID_SETUP {
            self.control = Control::default();
            let Some(s) = Setup::parse(data) else {
                return UsbResult::Stall;
            };
            self.control.setup = Some(s);
            if s.device_to_host() {
                match self.request(&s) {
                    Some(mut r) => {
                        r.truncate(s.length as usize);
                        self.control.reply = r;
                    }
                    None => self.control.stalled = true,
                }
            }
            // Host-to-device requests run at the status stage, once any data is in.
            return UsbResult::Ok(0);
        }
        if self.control.stalled {
            return UsbResult::Stall;
        }
        let Some(s) = self.control.setup else {
            return UsbResult::Stall;
        };
        match (s.device_to_host(), pid) {
            // Data stage in.
            (true, PID_IN) => {
                let rest = &self.control.reply[self.control.sent..];
                let n = rest.len().min(data.len());
                data[..n].copy_from_slice(&rest[..n]);
                self.control.sent += n;
                UsbResult::Ok(n)
            }
            // Status stage out.
            (true, PID_OUT) => {
                self.control.setup = None;
                UsbResult::Ok(0)
            }
            // Data stage out.
            (false, PID_OUT) => {
                self.control.received.extend_from_slice(data);
                UsbResult::Ok(data.len())
            }
            // Status stage in: carry the request out now.
            (false, PID_IN) => {
                self.control.setup = None;
                if self.request(&s).is_none() {
                    self.control.stalled = true;
                    return UsbResult::Stall;
                }
                if let Some(a) = self.pending_address.take() {
                    self.address = a;
                }
                UsbResult::Ok(0)
            }
            _ => UsbResult::Stall,
        }
    }
}

impl UsbDevice for Tablet {
    fn address(&self) -> u8 {
        self.address
    }

    fn reset(&mut self) {
        self.address = 0;
        self.pending_address = None;
        self.configuration = 0;
        self.idle = 0;
        self.protocol = 1;
        self.control = Control::default();
        // Report the current position once the guest is ready again.
        let mut st = self.state.lock().unwrap();
        st.dirty = true;
        st.last_poll = None;
    }

    fn transfer(&mut self, pid: u8, endpoint: u8, data: &mut [u8]) -> UsbResult {
        match endpoint {
            0 => self.control(pid, data),
            1 if pid == PID_IN && self.configured() => {
                let mut st = self.state.lock().unwrap();
                st.last_poll = Some(std::time::Instant::now());
                if !st.dirty {
                    return UsbResult::Nak;
                }
                let r = st.report();
                let n = r.len().min(data.len());
                data[..n].copy_from_slice(&r[..n]);
                self.reports += 1;
                UsbResult::Ok(n)
            }
            _ => UsbResult::Stall,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(t: &mut Tablet, bytes: [u8; 8]) -> UsbResult {
        let mut b = bytes;
        t.transfer(PID_SETUP, 0, &mut b)
    }

    fn read_in(t: &mut Tablet, max: usize) -> Vec<u8> {
        let mut out = vec![];
        loop {
            let mut buf = vec![0; max];
            match t.transfer(PID_IN, 0, &mut buf) {
                UsbResult::Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    if n < max {
                        break;
                    }
                }
                r => panic!("unexpected {r:?}"),
            }
        }
        assert_eq!(t.transfer(PID_OUT, 0, &mut []), UsbResult::Ok(0));
        out
    }

    fn tablet() -> (Tablet, SharedTablet) {
        let st = SharedTablet::default();
        (Tablet::new(st.clone()), st)
    }

    #[test]
    fn enumerates() {
        let (mut t, st) = tablet();
        // Device descriptor, 64 asked for, 8-byte packets.
        setup(&mut t, [0x80, 6, 0, 1, 0, 0, 64, 0]);
        let d = read_in(&mut t, 8);
        assert_eq!(d, DEVICE);
        // SET_ADDRESS applies after the status stage.
        setup(&mut t, [0x00, 5, 7, 0, 0, 0, 0, 0]);
        assert_eq!(t.address(), 0);
        assert_eq!(t.transfer(PID_IN, 0, &mut []), UsbResult::Ok(0));
        assert_eq!(t.address(), 7);
        // Configuration, truncated then whole.
        setup(&mut t, [0x80, 6, 0, 2, 0, 0, 9, 0]);
        assert_eq!(read_in(&mut t, 8).len(), 9);
        setup(&mut t, [0x80, 6, 0, 2, 0, 0, 255, 0]);
        let c = read_in(&mut t, 8);
        assert_eq!(c.len(), 34);
        assert_eq!(&c[18..27], &hid_descriptor());
        // Report descriptor via the interface.
        setup(&mut t, [0x81, 6, 0, 0x22, 0, 0, 255, 0]);
        assert_eq!(read_in(&mut t, 8), REPORT_DESCRIPTOR);
        // Nothing on the interrupt endpoint before SET_CONFIGURATION.
        assert_eq!(t.transfer(PID_IN, 1, &mut [0; 8]), UsbResult::Stall);
        setup(&mut t, [0x00, 9, 1, 0, 0, 0, 0, 0]);
        t.transfer(PID_IN, 0, &mut []);
        assert!(t.configured());
        // SET_IDLE 0, then NAK until the pointer moves.
        setup(&mut t, [0x21, 0x0a, 0, 0, 0, 0, 0, 0]);
        assert_eq!(t.transfer(PID_IN, 0, &mut []), UsbResult::Ok(0));
        st.lock().unwrap().dirty = false;
        assert_eq!(t.transfer(PID_IN, 1, &mut [0; 8]), UsbResult::Nak);
        st.lock().unwrap().update(0x1234, 0x7fff, 1, -1);
        let mut buf = [0; 8];
        assert_eq!(t.transfer(PID_IN, 1, &mut buf), UsbResult::Ok(6));
        assert_eq!(&buf[..6], &[1, 0x34, 0x12, 0xff, 0x7f, 0xff]);
        assert_eq!(t.transfer(PID_IN, 1, &mut buf), UsbResult::Nak);
        assert!(st.lock().unwrap().in_use());
        t.reset();
        assert!(!st.lock().unwrap().in_use());
    }

    #[test]
    fn unknown_requests_stall() {
        let (mut t, _) = tablet();
        setup(&mut t, [0x80, 6, 0, 6, 0, 0, 10, 0]); // device qualifier: full speed only
        assert_eq!(t.transfer(PID_IN, 0, &mut [0; 8]), UsbResult::Stall);
        // A new SETUP clears the stall.
        setup(&mut t, [0x80, 0, 0, 0, 0, 0, 2, 0]);
        assert_eq!(read_in(&mut t, 8), vec![0, 0]);
    }

    #[test]
    fn big_wheel_moves_are_split() {
        let st = SharedTablet::default();
        let mut s = st.lock().unwrap();
        s.update(0, 0, 0, 100);
        s.update(0, 0, 0, 100);
        assert_eq!(s.report()[5] as i8, 127);
        assert!(s.dirty);
        assert_eq!(s.report()[5] as i8, 73);
        assert!(!s.dirty);
    }

    #[test]
    fn reset_forgets_the_address() {
        let (mut t, _) = tablet();
        setup(&mut t, [0x00, 5, 3, 0, 0, 0, 0, 0]);
        t.transfer(PID_IN, 0, &mut []);
        assert_eq!(t.address(), 3);
        t.reset();
        assert_eq!(t.address(), 0);
    }
}
