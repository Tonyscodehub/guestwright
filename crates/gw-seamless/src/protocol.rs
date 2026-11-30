//! Messages between the host and a guest agent.
//!
//! Control traffic (window lifecycle, input, clipboard) travels over a
//! virtio-vsock stream. Window pixels travel through a shared-memory region
//! the VMM maps into both sides; `FrameReady` only says which part of it
//! changed. `FrameInline` is the fallback when shared memory isn't set up.

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 1;
/// vsock port the agent listens on inside the guest.
pub const AGENT_VSOCK_PORT: u32 = 0x4757; // "GW"

/// Identifies a clipboard participant: the host desktop or one guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Endpoint {
    Host,
    Guest(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuestOs {
    Windows,
    Linux,
}

/// Capability bits exchanged in `Hello`.
pub mod caps {
    pub const SEAMLESS: u32 = 1 << 0;
    pub const CLIPBOARD: u32 = 1 << 1;
    pub const SHARED_FRAMES: u32 = 1 << 2;
    pub const FILE_TRANSFER: u32 = 1 << 3;
    pub const DISPLAY_CONFIG: u32 = 1 << 4;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x
            && py >= self.y
            && (px - self.x) < self.width as i32
            && (py - self.y) < self.height as i32
    }
}

pub type WindowId = u64;

/// What kind of top-level surface this is; decides how the host presents it
/// (an xdg_toplevel, an xdg_popup, or a transient dialog).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowKind {
    Normal,
    Dialog,
    /// Menus, combo-box drop-downs: positioned relative to a parent, no decorations.
    Popup,
    Tooltip,
    /// Splash screens and other undecorated windows.
    Utility,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowState {
    Normal,
    Minimised,
    Maximised,
    Fullscreen,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: WindowId,
    /// Owner window for dialogs and popups.
    pub parent: Option<WindowId>,
    pub kind: WindowKind,
    pub state: WindowState,
    pub title: String,
    /// Stable application identifier (e.g. "WINWORD.EXE"), used as the Wayland app_id
    /// so the host groups windows and pins the app in the dock.
    pub app_id: String,
    /// Window rectangle in guest desktop coordinates.
    pub rect: Rect,
    /// Has a visible frame drawn by the app itself (most Windows apps do).
    pub self_decorated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    Bgra8888,
    Bgrx8888,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowAction {
    Activate,
    Close,
    Minimise,
    Maximise,
    Restore,
    /// Host-side interactive resize finished.
    Resize { width: u32, height: u32 },
    Move { x: i32, y: i32 },
}

/// Host monitor layout, so the guest's virtual desktop matches it 1:1 and
/// guest windows can be placed at their host positions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    pub rect: Rect,
    pub scale: f32,
    pub primary: bool,
}

/// Clipboard data formats, as MIME types. See `formats` for the mapping
/// to Windows clipboard formats.
pub type Mime = String;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Message {
    // ---- handshake ----
    Hello {
        version: u16,
        os: Option<GuestOs>,
        capabilities: u32,
        agent_version: String,
    },

    // ---- agent -> host: windows ----
    WindowCreated(WindowInfo),
    WindowChanged(WindowInfo),
    WindowDestroyed { id: WindowId },
    /// Pixels for `id` are in shared memory at `offset`; only `damage` changed.
    FrameReady {
        id: WindowId,
        seq: u64,
        width: u32,
        height: u32,
        stride: u32,
        format: PixelFormat,
        offset: u64,
        damage: Vec<Rect>,
    },
    /// Fallback without shared memory: full frame, LZ4 or raw.
    FrameInline {
        id: WindowId,
        seq: u64,
        width: u32,
        height: u32,
        format: PixelFormat,
        compressed: bool,
        data: Vec<u8>,
    },
    WindowIcon { id: WindowId, png: Vec<u8> },
    /// The guest pointer changed shape (I-beam, resize arrows…).
    CursorShape { hotspot_x: u16, hotspot_y: u16, width: u16, height: u16, bgra: Vec<u8> },

    // ---- host -> agent: control and input ----
    DisplayConfig { monitors: Vec<Monitor> },
    FrameAck { id: WindowId, seq: u64 },
    Window { id: WindowId, action: WindowAction },
    /// Pointer position in guest desktop coordinates.
    PointerMotion { id: WindowId, x: i32, y: i32 },
    PointerButton { id: WindowId, button: MouseButton, pressed: bool },
    Scroll { id: WindowId, dx: i32, dy: i32 },
    /// Linux evdev keycode; the agent maps it to a Windows scancode.
    Key { evdev: u16, pressed: bool },
    /// Start an application inside the guest (from a host .desktop launcher).
    Launch { command: String, args: Vec<String> },

    // ---- clipboard, both directions (see clipboard::Broker) ----
    /// `origin` echoes the serial this endpoint was told about, if this offer
    /// is just the endpoint re-announcing data the broker gave it.
    ClipboardOffer { serial: u64, formats: Vec<Mime>, origin: Option<u64> },
    ClipboardRequest { serial: u64, mime: Mime, request: u64 },
    ClipboardData { request: u64, mime: Mime, data: Vec<u8> },
    ClipboardUnavailable { request: u64 },
    ClipboardClear,

    Ping(u64),
    Pong(u64),
}
