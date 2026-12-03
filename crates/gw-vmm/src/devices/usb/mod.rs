//! USB: a PIIX3 UHCI host controller and the devices that plug into it.

pub mod tablet;
pub mod uhci;

/// Token PIDs as they appear in a UHCI transfer descriptor.
pub const PID_SETUP: u8 = 0x2d;
pub const PID_IN: u8 = 0x69;
pub const PID_OUT: u8 = 0xe1;

/// What a device made of one transaction.
#[derive(Debug, PartialEq, Eq)]
pub enum UsbResult {
    /// Done; for IN, this many bytes were written to the buffer.
    Ok(usize),
    /// Nothing to say yet; the controller tries again next time.
    Nak,
    /// The request isn't supported (or the endpoint is halted).
    Stall,
}

/// A full-speed USB device as the controller sees it.
pub trait UsbDevice: Send {
    /// Its address on the bus (0 until SET_ADDRESS completes).
    fn address(&self) -> u8;
    /// A port reset: back to the default state, address 0.
    fn reset(&mut self);
    /// One transaction. `data` holds what an OUT/SETUP carries, or is the
    /// buffer (of the TD's maximum length) for an IN.
    fn transfer(&mut self, pid: u8, endpoint: u8, data: &mut [u8]) -> UsbResult;
}

/// The control-endpoint plumbing every device shares: SETUP, a data stage
/// in one direction, then a zero-length status stage the other way.
#[derive(Default)]
pub struct Control {
    /// The request being handled: (bmRequestType, bRequest, wValue, wIndex, wLength).
    pub setup: Option<Setup>,
    /// Data still to send to the host (device-to-host requests).
    pub reply: Vec<u8>,
    pub sent: usize,
    /// Data received from the host (host-to-device requests).
    pub received: Vec<u8>,
    /// The request was refused: stall until the next SETUP.
    pub stalled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    pub fn parse(b: &[u8]) -> Option<Self> {
        (b.len() >= 8).then(|| Self {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        })
    }

    pub fn device_to_host(&self) -> bool {
        self.request_type & 0x80 != 0
    }
}

// Standard requests.
pub const GET_STATUS: u8 = 0x00;
pub const CLEAR_FEATURE: u8 = 0x01;
pub const SET_FEATURE: u8 = 0x03;
pub const SET_ADDRESS: u8 = 0x05;
pub const GET_DESCRIPTOR: u8 = 0x06;
pub const GET_CONFIGURATION: u8 = 0x08;
pub const SET_CONFIGURATION: u8 = 0x09;
pub const GET_INTERFACE: u8 = 0x0a;
pub const SET_INTERFACE: u8 = 0x0b;

/// A USB string descriptor for `s`.
pub fn string_descriptor(s: &str) -> Vec<u8> {
    let units: Vec<u16> = s.encode_utf16().collect();
    let mut v = vec![(2 + units.len() * 2) as u8, 3];
    for u in units {
        v.extend_from_slice(&u.to_le_bytes());
    }
    v
}
