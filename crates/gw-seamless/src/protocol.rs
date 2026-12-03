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

    // ---- apps (added in protocol 1; new variants go at the end) ----
    /// Host -> agent: send the list of Start apps.
    ListApps,
    /// Agent -> host: the Start apps.
    Apps(Vec<AppInfo>),
    /// Host -> agent: start an app (by its `AppInfo::id`), optionally with files.
    LaunchApp { id: String, files: Vec<String> },
    /// Agent -> host: something worth putting in the VM's log.
    Log(String),
    /// Host -> agent: map the host's file share as `drive` ("L:"). The
    /// server is the guest's default gateway (passt sends that to the host).
    MapShare { share: String, drive: String, user: String, password: String },
    /// Host -> agent: seamless mode on (hide the taskbar, report windows
    /// in `WindowList`) or off (put the desktop back).
    SeamlessMode(bool),
    /// Agent -> host: where every window on the guest's screen is, topmost
    /// first, as of `time_us` on the agent's clock. Sent when that changes;
    /// names come separately, in `WindowMeta`.
    WindowList { time_us: u64, screen: Rect, foreground: Option<WindowId>, windows: Vec<WindowGeom> },
    /// Agent -> host: the last `WindowList` still held at `time_us` (sent
    /// each poll it didn't change), so the host knows how current it is.
    WindowTick(u64),
    /// Agent -> host: a window's names, when it first appears or they change.
    WindowMeta { id: WindowId, title: String, app_id: String, exe: String },
    /// Host -> agent (over serial): a faster channel is open. Connect over
    /// TCP to the default gateway (passt passes it to the host) on `port`,
    /// send the line `GW1 <token>`, then the same messages both ways,
    /// framed as in `codec`.
    FastLink { port: u16, token: String },
    /// Agent -> host (fast link only): a window's picture, as the tiles
    /// that changed since frame `base` (0: a whole picture). See `tiles`.
    WindowTiles { id: WindowId, width: u32, height: u32, frame: u64, base: u64, tiles: Vec<Tile> },
    /// Host -> agent: send that window's whole picture next (we missed a frame).
    WindowRefresh { id: WindowId },
    /// VMM -> Manager: the agent has gone (its fast link closed: signed
    /// out, or shut down).
    AgentGone,
    /// Agent -> host, in seamless mode: the pointer's shape changed. The
    /// guest's own pointer is hidden then (the host shows this one), except
    /// for `Custom` shapes, which the guest still draws.
    Cursor(CursorKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorKind {
    Arrow,
    Text,
    Wait,
    Progress,
    Hand,
    Crosshair,
    ResizeNS,
    ResizeEW,
    ResizeNWSE,
    ResizeNESW,
    Move,
    NotAllowed,
    Help,
    /// No pointer at all (an app hid it).
    Hidden,
    /// An app's own pointer: the guest draws it.
    Custom,
}

/// Part of a window picture: BGRA pixels, LZ4-compressed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tile {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub lz4: Vec<u8>,
}

/// Where a window is, for seamless mode (its names go in `WindowMeta`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowGeom {
    pub id: WindowId,
    pub owner: Option<WindowId>,
    pub kind: WindowKind,
    pub state: WindowState,
    pub frame: Rect,
    pub client: Rect,
}

/// One window on the guest's screen, for seamless mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestWindow {
    pub id: WindowId,
    /// The window that owns it (dialogs, menus).
    pub owner: Option<WindowId>,
    pub kind: WindowKind,
    pub state: WindowState,
    pub title: String,
    /// The AppUserModelID if the window has one, else empty.
    pub app_id: String,
    /// Full path of the program that owns it.
    pub exe: String,
    /// The visible frame, in guest screen pixels.
    pub frame: Rect,
    /// The client area (what the host shows), in guest screen pixels.
    pub client: Rect,
}

/// An app the guest offers: a Start menu entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    /// Stable identifier: on Windows the AppUserModelID (what
    /// `shell:AppsFolder\<id>` launches).
    pub id: String,
    pub name: String,
    /// The app's icon as a PNG (64×64 or so), if the agent got one.
    pub icon_png: Vec<u8>,
}
