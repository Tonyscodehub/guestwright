//! The shared display file between the VMM and the Manager.
//!
//! Layout: the guest framebuffer (`FB_SIZE` bytes, exactly what the guest
//! writes into its display BAR), then one 4 KiB page of mode information.
//! The VMM maps it shared and hands the framebuffer part to KVM; the Manager
//! maps it read-only and draws it.

pub const FB_SIZE: usize = 32 << 20;
pub const HEADER_SIZE: usize = 4096;
pub const FILE_SIZE: usize = FB_SIZE + HEADER_SIZE;
/// The largest guest screen that fits the framebuffer, keeping its shape:
/// `want` scaled down if need be (and never below 640×480).
pub fn fit_screen(want: (u32, u32)) -> (u32, u32) {
    let (mut w, mut h) = (want.0.clamp(640, 8192), want.1.clamp(480, 8192));
    while (w as usize) * (h as usize) * 4 > FB_SIZE {
        w = w * 9 / 10;
        h = h * 9 / 10;
    }
    // Widths a multiple of 8 keep every mode happy.
    (w / 8 * 8, h)
}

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

/// Byte offset in the header page of the pointer flags (a LE u32).
pub const POINTER_FLAGS_OFFSET: usize = 64;
/// Pointer flag: the guest is reading the USB tablet, so the Manager can
/// send absolute positions instead of capturing the mouse.
pub const POINTER_ABSOLUTE: u32 = 1;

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
        .unwrap_or_else(private_temp_dir)
}

/// Without a runtime folder (no desktop login: ssh, sudo -u), a folder of our
/// own in the temp folder, that only we can get into, rather than the
/// shared temp folder itself, where other users could read a VM's screen.
fn private_temp_dir() -> std::path::PathBuf {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    // SAFETY: getuid(2) has no failure mode.
    let uid = unsafe { libc::getuid() };
    let dir = std::env::temp_dir().join(format!("guestwright-{uid}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    // Only if it's really ours (not a link or folder someone else planted).
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() && m.uid() == uid => {
            if m.mode() & 0o077 != 0 {
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
            dir
        }
        // Someone else's: use one in our home folder instead.
        _ => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
            let ours = home.join(".cache").join("guestwright").join("run");
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&ours);
            ours
        }
    }
}

/// Messages on the control socket (Manager → VMM). Each is a type byte, a
/// length byte, then the payload; a length byte of 255 means a u32 (LE)
/// length follows, for payloads of 255 bytes or more (up to `LONG_MAX`).
pub mod control {
    pub const KEY: u8 = 1; // payload: PC scancode set 1 bytes
    pub const MOUSE: u8 = 2; // payload: dx i16, dy i16, wheel i8, buttons u8 (LE)
    pub const POWER_BUTTON: u8 = 3; // no payload
    /// Absolute pointer (the USB tablet): x u16, y u16 (each 0–32767),
    /// buttons u8, wheel i8 (LE).
    pub const TABLET: u8 = 4;
    pub const TABLET_MAX: u16 = 0x7fff;
    /// Start a guest app: its id (UTF-8), then any files, NUL-separated.
    pub const LAUNCH_APP: u8 = 5;
    /// Ask the guest agent for its app list again.
    pub const LIST_APPS: u8 = 6;
    /// Change a DVD: SATA port u8, then the disc image's path (UTF-8),
    /// or nothing to eject.
    pub const MEDIA: u8 = 7;
    /// File sharing was set up or changed: have the guest map it again.
    pub const MAP_SHARE: u8 = 8;
    /// A guest agent message (postcard-encoded `gw_seamless` Message), for
    /// the agent. The VMM sends these back too, as `EVENT_AGENT`.
    pub const AGENT: u8 = 9;
    /// Send agent events (`EVENT_AGENT`) back on this connection. Payload:
    /// nothing (every window's pictures), or a window id (u64 LE: only
    /// that window's).
    pub const WATCH: u8 = 10;
    /// Restart the guest (like a reset button).
    pub const RESET: u8 = 11;

    /// VMM → Manager, on the same connection: an agent message (its Hello,
    /// and window lists).
    pub const EVENT_AGENT: u8 = 0x80;

    /// The largest payload either end accepts.
    pub const LONG_MAX: usize = 1 << 20;

    pub fn encode(kind: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= LONG_MAX);
        let mut v = vec![kind];
        if payload.len() < 255 {
            v.push(payload.len() as u8);
        } else {
            v.push(255);
            v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        }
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

    pub fn tablet(x: u16, y: u16, buttons: u8, wheel: i8) -> Vec<u8> {
        let mut p = vec![];
        p.extend_from_slice(&x.to_le_bytes());
        p.extend_from_slice(&y.to_le_bytes());
        p.push(buttons);
        p.push(wheel as u8);
        encode(TABLET, &p)
    }

    pub fn launch_app(id: &str, files: &[String]) -> Vec<u8> {
        let mut p = id.as_bytes().to_vec();
        for f in files {
            p.push(0);
            p.extend_from_slice(f.as_bytes());
        }
        encode(LAUNCH_APP, &p)
    }

    pub fn media(port: u8, disc: Option<&str>) -> Vec<u8> {
        let mut p = vec![port];
        p.extend_from_slice(disc.unwrap_or("").as_bytes());
        encode(MEDIA, &p)
    }

    pub fn list_apps() -> Vec<u8> {
        encode(LIST_APPS, &[])
    }

    /// Split a byte stream into (kind, payload) messages; leaves any partial
    /// message in `buf`.
    pub fn drain(buf: &mut Vec<u8>) -> Vec<(u8, Vec<u8>)> {
        let mut out = vec![];
        let mut i = 0;
        while i + 2 <= buf.len() {
            let (head, len) = match buf[i + 1] {
                255 => {
                    let Some(b) = buf.get(i + 2..i + 6) else { break };
                    (6, u32::from_le_bytes(b.try_into().unwrap()) as usize)
                }
                n => (2, n as usize),
            };
            if len > LONG_MAX {
                // Nonsense: drop everything rather than wait for it.
                i = buf.len();
                break;
            }
            if i + head + len > buf.len() {
                break;
            }
            out.push((buf[i], buf[i + head..i + head + len].to_vec()));
            i += head + len;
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
        assert!(!Mode { height: 20_000, ..ok }.drawable(), "would run past the framebuffer");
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

    #[test]
    fn long_control_messages() {
        let files: Vec<String> = (0..40).map(|n| format!("L:\\Documents\\report number {n}.docx")).collect();
        let mut buf = control::launch_app("Microsoft.Office.WINWORD.EXE.15", &files);
        assert!(buf.len() > 300);
        let whole = buf.clone();
        buf.truncate(200);
        assert!(control::drain(&mut buf).is_empty(), "waits for the rest");
        buf.extend_from_slice(&whole[200..]);
        buf.extend(control::list_apps());
        let msgs = control::drain(&mut buf);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].1.len(), whole.len() - 6);
        assert!(buf.is_empty());
    }
}
