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
use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{self, Color32, ColorImage, Event, EventFilter, Modifiers, PointerButton, RichText, Sense, TextureOptions};
use gw_core::display::{control, Mode, FB_SIZE, FILE_SIZE};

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

pub struct DisplayView {
    shm: PathBuf,
    sock: PathBuf,
    mapping: Option<Mapping>,
    stream: Option<UnixStream>,
    texture: Option<egui::TextureHandle>,
    last_frame: Vec<u8>,
    mode: Option<Mode>,
    captured: bool,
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
            mode: None,
            captured: false,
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
        self.mode = None;
    }

    pub fn send(&mut self, msg: &[u8]) {
        if self.stream.is_none() {
            self.stream = UnixStream::connect(&self.sock).ok();
        }
        if let Some(s) = &mut self.stream {
            if s.write_all(msg).is_err() {
                self.stream = None;
            }
        }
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

    /// Pull the latest frame into the texture if it changed.
    fn refresh(&mut self, ctx: &egui::Context) {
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
        let mode = m.mode().filter(|m| m.drawable());
        self.mode = mode;
        let Some(mode) = mode else { return };
        let len = mode.stride as usize * mode.height as usize;
        let raw = m.fb(len);
        if raw == self.last_frame.as_slice() && self.texture.is_some() {
            return;
        }
        self.last_frame.clear();
        self.last_frame.extend_from_slice(raw);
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

        // Keyboard goes to the guest whenever the screen has focus.
        if response.clicked() {
            response.request_focus();
            self.capture(&ctx);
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

        let mut keys = vec![];
        // Modifiers have no key events of their own in egui: diff them.
        for (now, before, k) in [
            (mods.shift, self.held.shift, keymap::LSHIFT),
            (mods.ctrl, self.held.ctrl, keymap::LCTRL),
            (mods.alt, self.held.alt, keymap::LALT),
        ] {
            if now != before {
                keys.extend(keymap::bytes(k, now));
            }
        }
        self.held = mods;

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
                Event::Key { key, physical_key, pressed, .. } => {
                    if let Some(code) = keymap::scancode(physical_key.unwrap_or(*key)) {
                        keys.extend(keymap::bytes(code, *pressed));
                    }
                }
                // egui turns Ctrl+C/X/V into these; the guest wants the keys.
                Event::Copy => keys.extend([0x2e, 0xae]),
                Event::Cut => keys.extend([0x2d, 0xad]),
                Event::Paste(_) => keys.extend([0x2f, 0xaf]),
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

    /// One-line hint for the toolbar.
    pub fn hint(&self) -> RichText {
        if self.captured {
            RichText::new("Mouse captured – press Ctrl+Alt to release").strong()
        } else {
            RichText::new("Click the screen to use the keyboard and mouse").weak()
        }
    }
}
