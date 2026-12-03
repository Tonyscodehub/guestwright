//! The guest's screen in the Connect window, with keyboard and mouse input.
//!
//! The VMM shares the framebuffer through a file (see
//! `gw_core::display`); we map it read-only and redraw when it changes.
//! Input goes back over the VM's control socket as PS/2 scancodes and
//! relative mouse motion. Clicking the screen captures the mouse;
//! Ctrl+Alt releases it.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gw_seamless::protocol::Message;

use eframe::egui::{self, Color32, ColorImage, Event, EventFilter, Modifiers, PointerButton, RichText, Sense, TextureOptions};
use gw_core::display::{control, Mode, FB_SIZE, FILE_SIZE, POINTER_ABSOLUTE, POINTER_FLAGS_OFFSET};

use crate::keymap;

/// Read-only view of the display file.
struct Mapping {
    ptr: *const u8,
    /// Which file is mapped: a restarted VM puts a new one in its place.
    ino: u64,
}

// SAFETY: the mapping is read-only and owned by this struct; the pointer is
// only dereferenced through &self.
unsafe impl Send for Mapping {}

impl Mapping {
    fn open(path: &Path) -> Option<Self> {
        let f = std::fs::File::open(path).ok()?;
        let meta = f.metadata().ok()?;
        if meta.len() < FILE_SIZE as u64 {
            return None;
        }
        let ino = std::os::unix::fs::MetadataExt::ino(&meta);
        // SAFETY: read-only shared mapping of a file at least FILE_SIZE long.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                FILE_SIZE,
                libc::PROT_READ,
                libc::MAP_SHARED,
                std::os::fd::AsRawFd::as_raw_fd(&f),
                0,
            )
        };
        (ptr != libc::MAP_FAILED).then_some(Self { ptr: ptr as *const u8, ino })
    }

    fn mode(&self) -> Option<Mode> {
        // SAFETY: the header page lies inside the mapping.
        let h = unsafe { std::slice::from_raw_parts(self.ptr.add(FB_SIZE), 32) };
        Mode::decode(h)
    }

    /// `POINTER_*` flags from the VMM.
    fn pointer_flags(&self) -> u32 {
        // SAFETY: the header page lies inside the mapping.
        let b = unsafe { std::slice::from_raw_parts(self.ptr.add(FB_SIZE + POINTER_FLAGS_OFFSET), 4) };
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }

    fn fb(&self, len: usize) -> &[u8] {
        // SAFETY: callers only ask for len ≤ FB_SIZE (checked by Mode::drawable).
        unsafe { std::slice::from_raw_parts(self.ptr, len.min(FB_SIZE)) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmapping what open() mapped.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, FILE_SIZE);
        }
    }
}

/// A window's picture as it arrives over the fast link (BGRA).
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    /// The agent's frame number we're at.
    pub frame: u64,
    /// Bumped on every change, for viewers to spot one.
    pub version: u64,
    /// We missed a frame: ask for a whole picture.
    pub needs_whole: bool,
}

/// Take in a `WindowTiles` message.
pub fn take_tiles(pictures: &mut HashMap<u64, Picture>, id: u64, width: u32, height: u32, frame: u64, base: u64, tiles: &[gw_seamless::protocol::Tile]) {
    // Sizes come from the guest: nothing absurd, and not too many windows.
    if width == 0 || height == 0 || width > gw_seamless::tiles::MAX_SIDE || height > gw_seamless::tiles::MAX_SIDE {
        return;
    }
    if !pictures.contains_key(&id) && pictures.len() >= 256 {
        return;
    }
    let size = width as usize * height as usize * 4;
    let p = pictures.entry(id).or_insert_with(|| Picture { width: 0, height: 0, bgra: vec![], frame: 0, version: 0, needs_whole: false });
    if base == 0 {
        p.width = width;
        p.height = height;
        p.bgra = vec![0; size];
    } else if p.frame != base || p.width != width || p.height != height || p.bgra.len() != size {
        // A frame went missing (or we arrived midway): wait for a whole one.
        p.needs_whole = true;
        return;
    }
    if gw_seamless::tiles::apply(&mut p.bgra, width, height, tiles) {
        p.frame = frame;
        p.version += 1;
        p.needs_whole = false;
    } else {
        p.needs_whole = true;
    }
}

/// What a seamless window gets of its captured picture.
pub struct Captured {
    /// Changes when the picture does.
    pub version: u64,
    /// The picture, if it changed since the version the caller has.
    pub fresh: Option<(u32, u32, Vec<Color32>)>,
    /// Ask the agent for a whole picture of this window.
    pub ask_whole: bool,
}

/// A read-only mapping of the VM's shared memory file.
struct ShmMapping {
    ptr: *mut u8,
    len: usize,
    ino: u64,
}

// SAFETY: read-only mapping owned by this struct.
unsafe impl Send for ShmMapping {}

impl ShmMapping {
    fn open(path: &Path) -> Option<Self> {
        let f = std::fs::File::open(path).ok()?;
        let meta = f.metadata().ok()?;
        let len = meta.len() as usize;
        if len < gw_seamless::surfaces::DATA_OFFSET {
            return None;
        }
        // SAFETY: read-only shared mapping of the whole file.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, std::os::fd::AsRawFd::as_raw_fd(&f), 0)
        };
        (ptr != libc::MAP_FAILED).then_some(Self { ptr: ptr as *mut u8, len, ino: std::os::unix::fs::MetadataExt::ino(&meta) })
    }
}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        // SAFETY: unmapping what open() mapped.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

pub struct DisplayView {
    shm: PathBuf,
    sock: PathBuf,
    mapping: Option<Mapping>,
    stream: Option<UnixStream>,
    texture: Option<egui::TextureHandle>,
    last_frame: Vec<u8>,
    /// Bumped whenever `last_frame` changes; the texture is built for `texture_seq`.
    frame_seq: u64,
    texture_seq: u64,
    keep_history: bool,
    last_poll: Option<Instant>,
    /// Messages from the guest agent, read off the control connection,
    /// with when they arrived.
    agent_events: Arc<Mutex<Vec<(Instant, Message)>>>,
    /// Which window's pictures to ask for: all (None), or just this one
    /// (Some(0) for none).
    watch_only: Option<u64>,
    /// The connection's reader is still going (the VM hasn't gone).
    alive: Arc<AtomicBool>,
    /// Bumped with each new connection.
    connections: u64,
    /// Window pictures that came over the fast link.
    pictures: Arc<Mutex<HashMap<u64, Picture>>>,
    /// Recent frames, oldest first, for seamless windows to match with the
    /// guest's window lists: (first seen, last poll before that, number,
    /// mode, pixels). A frame shows the screen from when it was drawn
    /// (between those two times) until the next frame's "last poll before".
    history: std::collections::VecDeque<(Instant, Instant, u64, Mode, Arc<Vec<u8>>)>,
    /// The poll before the latest one.
    prev_poll: Option<Instant>,
    /// The VM's shared memory (window pictures), when it has some.
    surfaces_map: Option<ShmMapping>,
    surfaces_checked: Option<Instant>,
    mode: Option<Mode>,
    captured: bool,
    /// The guest reads the USB tablet: the pointer follows the host's with
    /// no capture needed.
    absolute: bool,
    /// Captured on purpose (Ctrl+Alt+G) even though the tablet works.
    forced_capture: bool,
    /// Last absolute position sent.
    abs_pos: Option<(u16, u16)>,
    held: Modifiers,
    buttons: u8,
    wheel_acc: f32,
    /// Last pointer position while captured, for working out motion.
    last_pos: Option<egui::Pos2>,
    /// We just warped the pointer back to the centre; ignore the jump.
    warped: bool,
    /// After Ctrl+Alt released the mouse, ignore modifiers until they're let go.
    swallow_mods: bool,
    /// Lock the pointer and use raw relative motion (Wayland, which doesn't
    /// let apps move the pointer) instead of warping it back to the centre.
    relative: bool,
    /// Multiplier for raw relative motion.
    speed: f32,
    /// Sub-pixel motion carried over to the next frame.
    residue: (f32, f32),
    /// Size of the screen area last frame, to spot the window being resized.
    last_size: egui::Vec2,
    /// GUESTWRIGHT_DEBUG_INPUT=1: a line a second on what input arrives.
    trace: Option<(Instant, u32, u32, f32)>,
    typer: Typer,
}

/// "Type text": paste text here and it's typed into the guest as keys.
struct Typer {
    open: bool,
    text: String,
    layout: keymap::Layout,
    /// Characters typed so far and in total, while typing.
    progress: Arc<AtomicUsize>,
    total: usize,
    cancel: Arc<AtomicBool>,
    skipped: Vec<char>,
}

/// Wayland can't warp the pointer, so capture there locks it instead and
/// reads raw motion. GUESTWRIGHT_POINTER=warp or =lock overrides.
fn use_relative_pointer() -> bool {
    match std::env::var("GUESTWRIGHT_POINTER").as_deref() {
        Ok("lock") => true,
        Ok("warp") => false,
        _ => std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()),
    }
}

impl DisplayView {
    pub fn new(shm: PathBuf, sock: PathBuf) -> Self {
        Self {
            shm,
            sock,
            mapping: None,
            stream: None,
            texture: None,
            last_frame: vec![],
            frame_seq: 0,
            texture_seq: u64::MAX,
            keep_history: false,
            last_poll: None,
            agent_events: Arc::new(Mutex::new(vec![])),
            watch_only: None,
            alive: Arc::new(AtomicBool::new(false)),
            connections: 0,
            pictures: Arc::new(Mutex::new(HashMap::new())),
            history: std::collections::VecDeque::new(),
            prev_poll: None,
            surfaces_map: None,
            surfaces_checked: None,
            mode: None,
            captured: false,
            absolute: false,
            forced_capture: false,
            abs_pos: None,
            held: Modifiers::NONE,
            buttons: 0,
            wheel_acc: 0.0,
            last_pos: None,
            warped: false,
            swallow_mods: false,
            relative: use_relative_pointer(),
            speed: std::env::var("GUESTWRIGHT_MOUSE_SPEED")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| *v > 0.0 && *v < 20.0)
                .unwrap_or(1.0),
            residue: (0.0, 0.0),
            last_size: egui::Vec2::ZERO,
            trace: std::env::var_os("GUESTWRIGHT_DEBUG_INPUT").map(|_| (Instant::now(), 0, 0, 0.0)),
            typer: Typer {
                open: false,
                text: String::new(),
                layout: keymap::Layout::from_host(),
                progress: Arc::new(AtomicUsize::new(0)),
                total: 0,
                cancel: Arc::new(AtomicBool::new(false)),
                skipped: vec![],
            },
        }
    }

    /// Forget the mapping and connection (the VM restarted or stopped).
    pub fn reset(&mut self) {
        self.mapping = None;
        self.stream = None;
        self.agent_events.lock().unwrap().clear();
        self.history.clear();
        self.pictures.lock().unwrap().clear();
        self.mode = None;
    }

    /// Connect to the VM's control socket, asking to hear from its agent on
    /// the same connection (read on a thread of its own).
    fn connect(&mut self) {
        let Ok(mut s) = UnixStream::connect(&self.sock) else { return };
        let only = self.watch_only.map(|w| w.to_le_bytes().to_vec()).unwrap_or_default();
        if s.write_all(&control::encode(control::WATCH, &only)).is_err() {
            return;
        }
        if let Ok(mut r) = s.try_clone() {
            let alive = Arc::new(AtomicBool::new(true));
            self.alive = alive.clone();
            self.connections += 1;
            let events = self.agent_events.clone();
            let pictures = self.pictures.clone();
            let _ = std::thread::Builder::new().name("vm-events".into()).spawn(move || {
                use std::io::Read;
                let mut buf = vec![];
                let mut chunk = [0u8; 16384];
                loop {
                    let n = match r.read(&mut chunk) {
                        Ok(0) | Err(_) => {
                            alive.store(false, Ordering::Relaxed);
                            return;
                        }
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    for (kind, payload) in control::drain(&mut buf) {
                        if kind == control::EVENT_AGENT {
                            if let Some(m) = gw_seamless::codec::from_bytes(&payload) {
                                // Pictures go straight into place, not the queue.
                                if let Message::WindowTiles { id, width, height, frame, base, tiles } = &m {
                                    take_tiles(&mut pictures.lock().unwrap(), *id, *width, *height, *frame, *base, tiles);
                                    continue;
                                }
                                let mut q = events.lock().unwrap();
                                // Don't pile up if nobody's reading.
                                if q.len() > 400 {
                                    q.drain(..200);
                                }
                                q.push((Instant::now(), m));
                            }
                        }
                    }
                }
            });
        }
        self.stream = Some(s);
    }

    /// A window's captured picture: from shared memory if the VM has it
    /// there, else from the fast link. None if there's neither (the window
    /// is then cut from the screen).
    pub fn captured(&mut self, window: u64, seen: u64) -> Option<Captured> {
        let bgra_to = |w: u32, h: u32, px: &[u8]| -> Vec<Color32> {
            let mut out = Vec::with_capacity(w as usize * h as usize);
            for p in px.chunks_exact(4) {
                out.push(Color32::from_rgb(p[2], p[1], p[0]));
            }
            out
        };
        if let Some((sf, info)) = self.surface_for(window) {
            let mut fresh = None;
            if info.seq != seen {
                let mut buf = Vec::with_capacity(info.width as usize * info.height as usize * 4);
                if sf.read(&info, |_, row| buf.extend_from_slice(row)) {
                    fresh = Some((info.width, info.height, bgra_to(info.width, info.height, &buf)));
                }
            }
            return Some(Captured { version: info.seq, fresh, ask_whole: false });
        }
        let mut pics = self.pictures.lock().unwrap();
        let p = pics.get_mut(&window)?;
        let ask_whole = std::mem::take(&mut p.needs_whole);
        if p.version == 0 {
            return Some(Captured { version: 0, fresh: None, ask_whole });
        }
        let fresh = (p.version != seen).then(|| (p.width, p.height, bgra_to(p.width, p.height, &p.bgra)));
        Some(Captured { version: p.version, fresh, ask_whole })
    }

    /// A window's captured picture in the VM's shared memory, if there is one.
    pub fn surface_for(&mut self, window: u64) -> Option<(gw_seamless::surfaces::Surfaces, gw_seamless::surfaces::SlotInfo)> {
        // Beside the display file; a restarted VM puts a new one in its
        // place, so look again now and then.
        if self.surfaces_checked.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            self.surfaces_checked = Some(Instant::now());
            let path = self.shm.with_extension("shm");
            let current = std::fs::metadata(&path).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).ok();
            if self.surfaces_map.as_ref().map(|m| m.ino) != current {
                self.surfaces_map = current.and_then(|_| ShmMapping::open(&path));
            }
        }
        let m = self.surfaces_map.as_ref()?;
        // SAFETY: the mapping lives as long as `surfaces_map`; the view is
        // only used within this frame.
        let sf = unsafe { gw_seamless::surfaces::Surfaces::new(m.ptr, m.len) };
        let info = sf.slots().into_iter().find(|s| s.window == window)?;
        Some((sf, info))
    }

    /// Which connection this is (it changes when the VM restarts).
    pub fn connection(&self) -> u64 {
        self.connections
    }

    /// Only hear about window `id`'s pictures (0: none).
    pub fn watch_only(&mut self, id: u64) {
        self.watch_only = Some(id);
    }

    /// Agent messages that arrived since last asked.
    pub fn take_agent_events(&mut self) -> Vec<(Instant, Message)> {
        std::mem::take(&mut *self.agent_events.lock().unwrap())
    }

    /// Connected to the VM (connecting if need be).
    pub fn ensure_connected(&mut self) -> bool {
        if self.stream.is_some() && !self.alive.load(Ordering::Relaxed) {
            // The VM went (or restarted): start afresh.
            self.stream = None;
            self.mapping = None;
        }
        if self.stream.is_none() {
            self.connect();
        }
        self.stream.is_some()
    }

    /// Send the guest agent a message.
    pub fn send_agent(&mut self, m: &Message) -> bool {
        match gw_seamless::codec::to_bytes(m) {
            Some(b) => self.try_send(&control::encode(control::AGENT, &b)),
            None => false,
        }
    }

    pub fn send(&mut self, msg: &[u8]) {
        if self.stream.is_none() {
            self.connect();
        }
        if let Some(s) = &mut self.stream {
            if s.write_all(msg).is_err() {
                self.stream = None;
            }
        }
    }

    /// Send a control message, connecting if need be. False if the VM's
    /// control socket isn't there (yet).
    pub fn try_send(&mut self, msg: &[u8]) -> bool {
        if self.stream.is_none() {
            self.connect();
        }
        let ok = self.stream.as_mut().is_some_and(|s| s.write_all(msg).is_ok());
        if !ok {
            self.stream = None;
        }
        ok
    }

    pub fn send_keys(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.send(&control::encode(control::KEY, bytes));
        }
    }

    pub fn ctrl_alt_del(&mut self) {
        self.send_keys(&keymap::ctrl_alt_del());
    }

    /// Open "Type text", freeing the keyboard and mouse so it can be used.
    pub fn open_typer(&mut self, ctx: &egui::Context) {
        self.release(ctx);
        self.typer.open = true;
    }

    fn typing(&self) -> bool {
        self.typer.total > 0 && self.typer.progress.load(Ordering::Relaxed) < self.typer.total
    }

    /// Type `text` into the guest on its own connection, paced so a busy
    /// guest doesn't drop keys.
    fn start_typing(&mut self, text: &str) {
        let (keys, skipped) = keymap::type_text(text, self.typer.layout);
        self.typer.skipped = skipped;
        let Ok(mut stream) = UnixStream::connect(&self.sock) else { return };
        let progress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        self.typer.progress = progress.clone();
        self.typer.cancel = cancel.clone();
        self.typer.total = keys.len();
        let _ = std::thread::Builder::new().name("type-text".into()).spawn(move || {
            for k in keys {
                if cancel.load(Ordering::Relaxed) || stream.write_all(&control::encode(control::KEY, &k)).is_err() {
                    break;
                }
                progress.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            progress.store(usize::MAX, Ordering::Relaxed);
        });
    }

    /// The "Type text" window, if open.
    pub fn typer_window(&mut self, ctx: &egui::Context) {
        if !self.typer.open {
            return;
        }
        let mut open = true;
        egui::Window::new("Type text into the VM").open(&mut open).collapsible(false).resizable(true).default_width(460.0).show(ctx, |ui| {
            ui.label("Paste or type text here (Ctrl+V), then click Type. It's sent as key presses, so the guest's keyboard layout must match.");
            ui.add(egui::TextEdit::multiline(&mut self.typer.text).desired_rows(5).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace));
            ui.horizontal(|ui| {
                ui.label("Guest keyboard:");
                for l in [keymap::Layout::Uk, keymap::Layout::Us] {
                    ui.radio_value(&mut self.typer.layout, l, l.label());
                }
            });
            ui.horizontal(|ui| {
                if self.typing() {
                    let done = self.typer.progress.load(Ordering::Relaxed);
                    ui.add(egui::ProgressBar::new(done as f32 / self.typer.total.max(1) as f32).desired_width(200.0).text(format!("{done} of {}", self.typer.total)));
                    if ui.button("Stop").clicked() {
                        self.typer.cancel.store(true, Ordering::Relaxed);
                    }
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                } else {
                    let text = self.typer.text.clone();
                    if ui.add_enabled(!text.is_empty(), egui::Button::new("⌨ Type")).clicked() {
                        self.start_typing(&text);
                    }
                    if ui.button("Clear").clicked() {
                        self.typer.text.clear();
                    }
                }
            });
            if !self.typer.skipped.is_empty() {
                let list: String = self.typer.skipped.iter().take(20).collect();
                ui.label(RichText::new(format!("Couldn't type: {list}")).color(Color32::from_rgb(200, 120, 0)));
            }
        });
        if !open {
            self.typer.cancel.store(true, Ordering::Relaxed);
            self.typer.open = false;
        }
    }

    pub fn windows_key(&mut self) {
        let mut v = keymap::bytes(keymap::LWIN, true);
        v.extend(keymap::bytes(keymap::LWIN, false));
        self.send_keys(&v);
    }

    /// Re-read the guest's framebuffer (at most every 15 ms): the latest
    /// frame, its mode, and a number that changes when the picture does.
    pub fn frame(&mut self) -> Option<(&[u8], Mode, u64)> {
        let due = self.last_poll.is_none_or(|t| t.elapsed() >= Duration::from_millis(15));
        if due {
            self.prev_poll = self.last_poll;
            self.last_poll = Some(Instant::now());
            self.poll_frame();
        }
        let mode = self.mode?;
        Some((&self.last_frame, mode, self.frame_seq))
    }

    fn poll_frame(&mut self) {
        // Follow the VM to a new display file when it restarts.
        if let Some(m) = &self.mapping {
            let current = std::fs::metadata(&self.shm).map(|md| std::os::unix::fs::MetadataExt::ino(&md)).ok();
            if current != Some(m.ino) {
                self.mapping = None;
            }
        }
        if self.mapping.is_none() {
            self.mapping = Mapping::open(&self.shm);
        }
        let Some(m) = &self.mapping else { return };
        self.absolute = m.pointer_flags() & POINTER_ABSOLUTE != 0;
        let mode = m.mode().filter(|m| m.drawable());
        self.mode = mode;
        let Some(mode) = mode else { return };
        let len = mode.stride as usize * mode.height as usize;
        let raw = m.fb(len);
        if raw == self.last_frame.as_slice() {
            return;
        }
        self.last_frame.clear();
        self.last_frame.extend_from_slice(raw);
        self.frame_seq += 1;
        // Keep a few recent frames (only while someone uses them).
        if !self.history.is_empty() || self.keep_history {
            let now = Instant::now();
            let before = self.prev_poll.unwrap_or(now);
            self.history.push_back((now, before, self.frame_seq, mode, Arc::new(self.last_frame.clone())));
            while self.history.len() > 12
                || self.history.len() > 1 && self.history.front().is_some_and(|f| now.duration_since(f.0) > Duration::from_millis(600))
            {
                self.history.pop_front();
            }
        }
    }

    /// The newest frame seen no later than `before` (seamless windows wait
    /// for a window list at least as new as the picture), with the last
    /// time it's known to still have been on screen. Starts keeping recent
    /// frames on first use.
    pub fn frame_before(&mut self, before: Instant) -> Option<(Instant, u64, Mode, Arc<Vec<u8>>)> {
        self.keep_history = true;
        let _ = self.frame();
        if self.history.is_empty() {
            if let Some(mode) = self.mode {
                let now = Instant::now();
                self.history.push_back((now, now, self.frame_seq, mode, Arc::new(self.last_frame.clone())));
            }
        }
        let i = self.history.iter().rposition(|f| f.0 <= before)?;
        let until = match self.history.get(i + 1) {
            Some(next) => next.1,
            None => self.last_poll.unwrap_or(self.history[i].0),
        };
        let f = &self.history[i];
        Some((until, f.2, f.3, f.4.clone()))
    }

    /// Pull the latest frame into the texture if it changed.
    fn refresh(&mut self, ctx: &egui::Context) {
        let Some((_, mode, seq)) = self.frame() else { return };
        if seq == self.texture_seq && self.texture.is_some() {
            return;
        }
        self.texture_seq = seq;
        let raw = &self.last_frame;
        let (w, h) = (mode.width as usize, mode.height as usize);
        let mut px = Vec::with_capacity(w * h);
        for row in raw.chunks_exact(mode.stride as usize).take(h) {
            for p in row[..w * 4].chunks_exact(4) {
                // BGRX in memory.
                px.push(Color32::from_rgb(p[2], p[1], p[0]));
            }
        }
        let image = ColorImage::new([w, h], px);
        match &mut self.texture {
            Some(t) => t.set(image, TextureOptions::LINEAR),
            None => self.texture = Some(ctx.load_texture("guest-display", image, TextureOptions::LINEAR)),
        }
    }

    fn release(&mut self, ctx: &egui::Context) {
        self.forced_capture = false;
        if self.captured {
            self.captured = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(egui::CursorGrab::None));
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(true));
        }
        // Don't leave keys stuck down in the guest.
        let mut up = vec![];
        for (on, k) in [(self.held.shift, keymap::LSHIFT), (self.held.ctrl, keymap::LCTRL), (self.held.alt, keymap::LALT)] {
            if on {
                up.extend(keymap::bytes(k, false));
            }
        }
        self.held = Modifiers::NONE;
        self.send_keys(&up);
        if self.buttons != 0 {
            self.buttons = 0;
            self.send(&control::mouse(0, 0, 0, 0));
            if let Some((x, y)) = self.abs_pos {
                self.send(&control::tablet(x, y, 0, 0));
            }
        }
    }

    fn capture(&mut self, ctx: &egui::Context) {
        if !self.captured {
            self.captured = true;
            self.last_pos = None;
            let grab = if self.relative { egui::CursorGrab::Locked } else { egui::CursorGrab::Confined };
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(grab));
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(false));
        }
    }

    /// Draw the screen and handle input. `live`: the VM is running.
    pub fn show(&mut self, ui: &mut egui::Ui, live: bool) {
        let ctx = ui.ctx().clone();
        if live {
            self.refresh(&ctx);
            ctx.request_repaint_after(std::time::Duration::from_millis(33));
        } else if self.captured {
            self.release(&ctx);
        }

        // Fit the guest screen into the space, keeping its shape.
        let avail = ui.available_size();
        let (w, h) = self.mode.map(|m| (m.width as f32, m.height as f32)).unwrap_or((1024.0, 768.0));
        let scale = (avail.x / w).min(avail.y / h).max(0.1);
        let size = egui::vec2(w * scale, h * scale);
        let (outer, response) = ui.allocate_exact_size(avail, Sense::click());
        // Resizing or maximising the window can leave the compositor's pointer
        // lock in a state where motion stops arriving. Let go cleanly; one
        // click captures again with a fresh lock.
        if self.captured && self.last_size != egui::Vec2::ZERO && (self.last_size - outer.size()).length() > 1.0 {
            self.release(&ctx);
        }
        self.last_size = outer.size();
        let rect = egui::Rect::from_center_size(outer.center(), size);
        let painter = ui.painter_at(outer);
        painter.rect_filled(outer, 0.0, Color32::from_gray(20));

        match (&self.texture, self.mode, live) {
            (Some(t), Some(_), true) => {
                painter.image(t.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
            }
            (_, _, true) => {
                painter.text(rect.center(), egui::Align2::CENTER_CENTER, "Waiting for the guest's display…", egui::FontId::proportional(15.0), Color32::from_gray(170));
            }
            _ => {}
        }

        if !live {
            return;
        }

        // The guest picked up the tablet while the mouse was captured:
        // let go, the pointer just follows from now on.
        if self.absolute && self.captured && !self.forced_capture {
            self.release(&ctx);
        }

        // Keyboard goes to the guest whenever the screen has focus. Without
        // the tablet, a click also captures the mouse.
        if response.clicked() || (self.absolute && response.is_pointer_button_down_on()) {
            response.request_focus();
            if !self.absolute {
                self.capture(&ctx);
            }
        }
        if self.absolute && !self.captured {
            self.tablet_pointer(&ctx, &response, rect);
        }
        let focused = response.has_focus();
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    response.id,
                    EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true },
                )
            });
        }
        if ctx.input(|i| i.events.iter().any(|e| matches!(e, Event::WindowFocused(false)))) {
            self.release(&ctx);
        }
        if !focused && !self.captured {
            return;
        }

        let mut events = ctx.input(|i| i.events.clone());
        let mut mods = ctx.input(|i| i.modifiers);
        // After an Alt+Tab round trip the toolkit can deliver keyboard input
        // to the main window while this one holds the pointer. While
        // captured, take keys from there too, so typing and Ctrl+Alt (to
        // let go) always work.
        let in_child = ctx.viewport_id() != egui::ViewportId::ROOT;
        if self.captured && in_child {
            let here = ctx.input(|i| i.focused);
            let (parent_focused, parent_events, parent_mods) =
                ctx.input_for(ctx.parent_viewport_id(), |i| (i.focused, i.events.clone(), i.modifiers));
            // Only when the main window really has the keyboard: otherwise
            // its modifier state is stale (Alt from the Alt+Tab, say).
            if parent_focused && !here {
                events.extend(parent_events.into_iter().filter(|e| matches!(e, Event::Key { .. })));
                mods = parent_mods;
            }
            ctx.request_repaint();
        }

        if let Some((since, frames, moves, dist)) = &mut self.trace {
            *frames += 1;
            for e in &events {
                if let Event::MouseMoved(d) = e {
                    *moves += 1;
                    *dist += d.length();
                }
            }
            if since.elapsed().as_secs() >= 1 {
                eprintln!(
                    "input: captured={} focused={} frames={} raw-moves={} distance={:.0} ctrl={} alt={} shift={}",
                    self.captured,
                    ctx.input(|i| i.focused),
                    frames,
                    moves,
                    dist,
                    mods.ctrl,
                    mods.alt,
                    mods.shift
                );
                *since = Instant::now();
                *frames = 0;
                *moves = 0;
                *dist = 0.0;
            }
        }

        // Ctrl+Alt+G captures the mouse even with the tablet working (for
        // games and the like that want relative motion).
        if self.absolute && !self.captured && mods.ctrl && mods.alt {
            let g = events.iter().any(|e| matches!(e, Event::Key { key: egui::Key::G, pressed: true, .. }));
            if g {
                self.capture(&ctx);
                self.forced_capture = true;
                self.swallow_mods = true;
                // Let go of anything held in the guest.
                let mut up = vec![];
                for (on, k) in [(self.held.ctrl, keymap::LCTRL), (self.held.alt, keymap::LALT)] {
                    if on {
                        up.extend(keymap::bytes(k, false));
                    }
                }
                self.held = Modifiers::NONE;
                self.send_keys(&up);
                return;
            }
        }

        // Ctrl+Alt on their own release the mouse.
        if self.captured && mods.ctrl && mods.alt && !mods.shift {
            let other = events.iter().any(|e| matches!(e, Event::Key { pressed: true, .. }));
            if !other {
                self.release(&ctx);
                self.swallow_mods = true;
                return;
            }
        }
        if self.swallow_mods {
            if mods.shift || mods.ctrl || mods.alt {
                return;
            }
            self.swallow_mods = false;
            self.held = Modifiers::NONE;
        }

        let keys = keys_for(&events, mods, &mut self.held);

        let mut dx = 0.0f32;
        let mut dy = 0.0f32;
        // Raw motion is routed to whichever window the toolkit believes has
        // focus, which can be the main window after an Alt+Tab round trip.
        // While captured, take motion wherever it landed (each event goes
        // to exactly one window, so nothing is counted twice).
        if self.captured && self.relative && ctx.viewport_id() != egui::ViewportId::ROOT {
            let parent = ctx.parent_viewport_id();
            ctx.input_for(parent, |i| {
                for e in &i.events {
                    if let Event::MouseMoved(d) = e {
                        dx += d.x * self.speed;
                        dy += d.y * self.speed;
                    }
                }
            });
        }
        for e in &events {
            match e {
                // Motion from pointer positions rather than raw device deltas:
                // absolute pointing devices (tablets, and the virtual mice in
                // VMware or VirtualBox guests) report positions there.
                // Locked pointer: raw device motion, already in device units.
                Event::MouseMoved(d) if self.captured && self.relative => {
                    dx += d.x * self.speed;
                    dy += d.y * self.speed;
                }
                Event::PointerMoved(p) if self.captured && !self.relative => {
                    if let Some(last) = self.last_pos {
                        if !self.warped {
                            dx += p.x - last.x;
                            dy += p.y - last.y;
                        }
                    }
                    self.warped = false;
                    self.last_pos = Some(*p);
                }
                Event::MouseWheel { delta, unit, .. } if self.captured => {
                    let lines = match unit {
                        egui::MouseWheelUnit::Point => delta.y / 40.0,
                        egui::MouseWheelUnit::Line => delta.y,
                        egui::MouseWheelUnit::Page => delta.y * 3.0,
                    };
                    self.wheel_acc += lines;
                }
                _ => {}
            }
        }
        self.send_keys(&keys);

        // egui sets the pointer shape (and visibility) every frame; keep
        // ours hidden while captured.
        if self.captured {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }

        // Keep the hidden pointer away from the window edges so it never
        // stops moving: put it back in the middle when it strays.
        if self.captured && !self.relative {
            if let Some(p) = self.last_pos {
                if !outer.shrink(60.0).contains(p) {
                    let c = outer.center();
                    ctx.send_viewport_cmd(egui::ViewportCommand::CursorPosition(c));
                    self.last_pos = Some(c);
                    self.warped = true;
                }
            }
        }

        if self.captured {
            let b = ctx.input(|i| {
                (i.pointer.button_down(PointerButton::Primary) as u8)
                    | (i.pointer.button_down(PointerButton::Secondary) as u8) << 1
                    | (i.pointer.button_down(PointerButton::Middle) as u8) << 2
            });
            let wheel = self.wheel_acc.trunc();
            self.wheel_acc -= wheel;
            if dx != 0.0 || dy != 0.0 || wheel != 0.0 || b != self.buttons {
                self.buttons = b;
                // Wheel: up (content moves down, positive delta) is negative for PS/2.
                // Points to physical pixels, so speed matches the host.
                let ppp = if self.relative { 1.0 } else { ctx.pixels_per_point() };
                let fx = dx * ppp + self.residue.0;
                let fy = dy * ppp + self.residue.1;
                let (ix, iy) = (fx.round(), fy.round());
                self.residue = (fx - ix, fy - iy);
                let msg = control::mouse(
                    ix.clamp(-32768.0, 32767.0) as i16,
                    iy.clamp(-32768.0, 32767.0) as i16,
                    (-wheel).clamp(-8.0, 7.0) as i8,
                    b,
                );
                self.send(&msg);
            }
        }
    }

    /// Absolute pointing through the USB tablet: send where the pointer is
    /// over the guest screen, its buttons and the wheel.
    fn tablet_pointer(&mut self, ctx: &egui::Context, response: &egui::Response, rect: egui::Rect) {
        let (pos, down, wheel) = ctx.input(|i| {
            let down = (i.pointer.button_down(PointerButton::Primary) as u8)
                | (i.pointer.button_down(PointerButton::Secondary) as u8) << 1
                | (i.pointer.button_down(PointerButton::Middle) as u8) << 2;
            let mut wheel = 0.0;
            for e in &i.events {
                if let Event::MouseWheel { delta, unit, .. } = e {
                    wheel += match unit {
                        egui::MouseWheelUnit::Point => delta.y / 40.0,
                        egui::MouseWheelUnit::Line => delta.y,
                        egui::MouseWheelUnit::Page => delta.y * 3.0,
                    };
                }
            }
            (i.pointer.latest_pos(), down, wheel)
        });
        let Some(p) = pos else { return };
        let over = response.contains_pointer() && rect.contains(p);
        // Outside the screen, only finish a drag that started on it.
        if !over && self.buttons == 0 {
            return;
        }
        if over {
            // The guest draws its own pointer.
            ctx.set_cursor_icon(egui::CursorIcon::None);
            self.wheel_acc += wheel;
        }
        let scale = |v: f32, lo: f32, len: f32| {
            (((v - lo) / len.max(1.0)).clamp(0.0, 1.0) * control::TABLET_MAX as f32).round() as u16
        };
        let xy = (scale(p.x, rect.min.x, rect.width()), scale(p.y, rect.min.y, rect.height()));
        let b = if over || self.buttons != 0 { down } else { 0 };
        let w = self.wheel_acc.trunc();
        self.wheel_acc -= w;
        if Some(xy) != self.abs_pos || b != self.buttons || w != 0.0 {
            self.abs_pos = Some(xy);
            self.buttons = b;
            // HID wheel: positive scrolls up, as egui's delta does.
            self.send(&control::tablet(xy.0, xy.1, b, w.clamp(-127.0, 127.0) as i8));
        }
    }

    /// One-line hint for the toolbar.
    pub fn hint(&self) -> RichText {
        if self.captured {
            RichText::new("Mouse captured – press Ctrl+Alt to release").strong()
        } else if self.absolute {
            RichText::new("Pointer follows your mouse – click the screen to type, Ctrl+Alt+G to capture").weak()
        } else {
            RichText::new("Click the screen to use the keyboard and mouse").weak()
        }
    }
}

/// PS/2 scancodes for a frame's keyboard events. Modifiers have no key
/// events of their own in egui, so they're diffed against `held`.
pub fn keys_for(events: &[Event], mods: Modifiers, held: &mut Modifiers) -> Vec<u8> {
    let mut keys = vec![];
    for (now, before, k) in [
        (mods.shift, held.shift, keymap::LSHIFT),
        (mods.ctrl, held.ctrl, keymap::LCTRL),
        (mods.alt, held.alt, keymap::LALT),
    ] {
        if now != before {
            keys.extend(keymap::bytes(k, now));
        }
    }
    *held = mods;
    for e in events {
        match e {
            Event::Key { key, physical_key, pressed, .. } => {
                if let Some(code) = keymap::scancode(physical_key.unwrap_or(*key)) {
                    keys.extend(keymap::bytes(code, *pressed));
                }
            }
            // egui turns Ctrl+C/X/V into these; the guest wants the keys.
            Event::Copy => keys.extend([0x2e, 0xae]),
            Event::Cut => keys.extend([0x2d, 0xad]),
            Event::Paste(_) => keys.extend([0x2f, 0xaf]),
            _ => {}
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_window_pictures_beside_the_display_file() {
        let dir = tempfile::tempdir().unwrap();
        let fb = dir.path().join("guestwright-x.fb");
        let shm = dir.path().join("guestwright-x.shm");
        let size = gw_seamless::surfaces::DATA_OFFSET + (1 << 20);
        let f = std::fs::OpenOptions::new().read(true).write(true).create(true).open(&shm).unwrap();
        f.set_len(size as u64).unwrap();
        // SAFETY: a fresh shared mapping of the file, unmapped below.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, std::os::fd::AsRawFd::as_raw_fd(&f), 0)
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        // SAFETY: as above.
        let writer = unsafe { gw_seamless::surfaces::Surfaces::new(ptr as *mut u8, size) };
        writer.init();
        let row = vec![7u8; 3 * 4];
        writer.write(2, 0x77, 0, 3, 2, |_| &row);
        let mut view = DisplayView::new(fb, dir.path().join("sock"));
        let (sf, info) = view.surface_for(0x77).expect("picture found");
        assert_eq!((info.width, info.height), (3, 2));
        let mut rows = 0;
        assert!(sf.read(&info, |_, r| {
            rows += 1;
            assert_eq!(r[0], 7);
        }));
        assert_eq!(rows, 2);
        assert!(view.surface_for(0x78).is_none());
        let c = view.captured(0x77, 0).unwrap();
        assert!(c.fresh.is_some());
        assert!(view.captured(0x77, c.version).unwrap().fresh.is_none(), "nothing new");
        // SAFETY: unmapping our mapping.
        unsafe { libc::munmap(ptr, size) };
    }

    #[test]
    fn tiles_build_pictures_and_gaps_ask_for_whole_ones() {
        let mut pics = HashMap::new();
        let (w, h) = (100, 70);
        let a: Vec<u8> = (0..w * h * 4).map(|i| i as u8).collect();
        let mut b = a.clone();
        b[0] = 99;
        take_tiles(&mut pics, 1, w, h, 1, 0, &gw_seamless::tiles::diff(None, &a, w, h));
        assert_eq!(pics[&1].bgra, a);
        take_tiles(&mut pics, 1, w, h, 2, 1, &gw_seamless::tiles::diff(Some(&a), &b, w, h));
        assert_eq!(pics[&1].bgra, b);
        assert_eq!(pics[&1].version, 2);
        // Frame 3 went missing: 4 can't apply.
        take_tiles(&mut pics, 1, w, h, 4, 3, &gw_seamless::tiles::diff(Some(&b), &a, w, h));
        assert!(pics[&1].needs_whole);
        assert_eq!(pics[&1].bgra, b, "left as it was");
        take_tiles(&mut pics, 1, w, h, 5, 0, &gw_seamless::tiles::diff(None, &a, w, h));
        assert!(!pics[&1].needs_whole);
        assert_eq!(pics[&1].bgra, a);
    }
}
