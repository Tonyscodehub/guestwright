//! The shared display file between the VMM and the Manager.
//!
//! Layout: the guest framebuffer (`FB_SIZE` bytes, exactly what the guest
//! writes into its display BAR), then one 4 KiB page of mode information.
//! The VMM maps it shared and hands the framebuffer part to KVM; the Manager
//! maps it read-only and draws it.

pub const FB_SIZE: usize = 16 << 20;
pub const HEADER_SIZE: usize = 4096;
pub const FILE_SIZE: usize = FB_SIZE + HEADER_SIZE;
pub const MAGIC: u32 = 0x4246_5747; // "GWFB"

/// Mode information, little-endian u32s at the start of the header page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mode {
    pub enabled: bool,
    pub width: u32,
    pub height: u32,
    /// Bits per pixel: 32 (BGRX) is what OVMF and Windows use.
    pub bpp: u32,
    /// Bytes per line.
    pub stride: u32,
    /// Bumped on every mode change.
    pub generation: u32,
}

const F_MAGIC: usize = 0;
const F_VERSION: usize = 1;
const F_ENABLED: usize = 2;
const F_WIDTH: usize = 3;
const F_HEIGHT: usize = 4;
const F_BPP: usize = 5;
const F_STRIDE: usize = 6;
const F_GENERATION: usize = 7;

impl Mode {
    pub fn encode(&self) -> [u8; 32] {
        let mut b = [0u8; 32];
        let f = [
            MAGIC,
            1,
            self.enabled as u32,
            self.width,
            self.height,
            self.bpp,
            self.stride,
            self.generation,
        ];
        for (i, v) in f.iter().enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        let f = |i: usize| u32::from_le_bytes(b.get(i * 4..i * 4 + 4)?.try_into().ok()?).into();
        let get = |i: usize| -> Option<u32> { f(i) };
        if get(F_MAGIC)? != MAGIC || get(F_VERSION)? != 1 {
            return None;
        }
        Some(Self {
            enabled: get(F_ENABLED)? != 0,
            width: get(F_WIDTH)?,
            height: get(F_HEIGHT)?,
            bpp: get(F_BPP)?,
            stride: get(F_STRIDE)?,
            generation: get(F_GENERATION)?,
        })
    }

    /// Is this a mode we can draw, entirely inside the framebuffer?
    pub fn drawable(&self) -> bool {
        self.enabled
            && self.bpp == 32
            && self.width > 0
            && self.height > 0
            && self.stride >= self.width * 4
            && (self.stride as usize) * (self.height as usize) <= FB_SIZE
    }
}

/// Where the Manager asks a VM's display file and control socket to live.
pub fn runtime_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

/// Messages on the control socket (Manager → VMM). Each is a type byte, a
/// length byte, then the payload.
pub mod control {
    pub const KEY: u8 = 1; // payload: PC scancode set 1 bytes
    pub const MOUSE: u8 = 2; // payload: dx i16, dy i16, wheel i8, buttons u8 (LE)
    pub const POWER_BUTTON: u8 = 3; // no payload

    pub fn encode(kind: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 256);
        let mut v = vec![kind, payload.len() as u8];
        v.extend_from_slice(payload);
        v
    }

    pub fn mouse(dx: i16, dy: i16, wheel: i8, buttons: u8) -> Vec<u8> {
        let mut p = vec![];
        p.extend_from_slice(&dx.to_le_bytes());
        p.extend_from_slice(&dy.to_le_bytes());
        p.push(wheel as u8);
        p.push(buttons);
        encode(MOUSE, &p)
    }

    /// Split a byte stream into (kind, payload) messages; leaves any partial
    /// message in `buf`.
    pub fn drain(buf: &mut Vec<u8>) -> Vec<(u8, Vec<u8>)> {
        let mut out = vec![];
        let mut i = 0;
        while i + 2 <= buf.len() {
            let len = buf[i + 1] as usize;
            if i + 2 + len > buf.len() {
                break;
            }
            out.push((buf[i], buf[i + 2..i + 2 + len].to_vec()));
            i += 2 + len;
        }
        buf.drain(..i);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_round_trip() {
        let m = Mode { enabled: true, width: 1280, height: 800, bpp: 32, stride: 5120, generation: 3 };
        assert_eq!(Mode::decode(&m.encode()), Some(m));
        assert!(m.drawable());
        assert!(Mode::decode(&[0u8; 32]).is_none(), "no magic, no mode");
    }

    #[test]
    fn undrawable_modes() {
        let ok = Mode { enabled: true, width: 800, height: 600, bpp: 32, stride: 3200, generation: 0 };
        assert!(!Mode { bpp: 16, ..ok }.drawable());
        assert!(!Mode { enabled: false, ..ok }.drawable());
        assert!(!Mode { stride: 100, ..ok }.drawable());
        assert!(!Mode { height: 10_000, ..ok }.drawable(), "would run past the framebuffer");
    }

    #[test]
    fn control_framing() {
        let mut buf = control::encode(control::KEY, &[0x1e]);
        buf.extend(control::mouse(-3, 5, 1, 0b101));
        buf.extend(control::encode(control::POWER_BUTTON, &[]));
        buf.push(control::KEY); // partial
        let msgs = control::drain(&mut buf);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0], (control::KEY, vec![0x1e]));
        let m = &msgs[1].1;
        assert_eq!(i16::from_le_bytes([m[0], m[1]]), -3);
        assert_eq!(i16::from_le_bytes([m[2], m[3]]), 5);
        assert_eq!(m[4] as i8, 1);
        assert_eq!(m[5], 0b101);
        assert_eq!(msgs[2], (control::POWER_BUTTON, vec![]));
        assert_eq!(buf, vec![control::KEY]);
    }
}
