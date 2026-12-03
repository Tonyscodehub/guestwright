//! Seamless mode: each app window in a Windows VM shows as a window of its
//! own on the Linux desktop, with no VM screen in sight.
//!
//! The Guest Tools report the guest's windows (topmost first). For each app
//! window we open a host window showing that window's client area, cut from
//! the guest's framebuffer. Each keeps its own copy of its pixels, updated
//! only where no other guest window covers it, so overlapping windows in
//! the guest don't show through each other on the host. Input goes back as
//! absolute pointer positions and key presses; focusing a host window
//! brings its guest window to the front.
//!
//! This works the same on Wayland, where apps can't place their windows:
//! where a host window sits doesn't matter, only what it shows.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, ColorImage, Event, Modifiers, PointerButton, TextureOptions};
use gw_core::display::{control, Mode};
use gw_seamless::protocol::{CursorKind, GuestWindow, Message, Rect, WindowAction, WindowId, WindowKind, WindowState};

use crate::display::{keys_for, DisplayView};
use crate::keymap;

/// How long a VM gets after starting before we show its screen so you can
/// sign in (seamless needs the Guest Tools, which start at sign-in).
const SIGN_IN_GRACE: Duration = Duration::from_secs(25);

/// Seamless state for one VM.
pub struct VmSeamless {
    /// Something (a launcher) wants this VM's apps seamless.
    pub wanted: bool,
    pub since: Instant,
    /// The Guest Tools are connected.
    pub agent_up: bool,
    /// What we last told the agent.
    pub sent_mode: Option<bool>,
    /// We opened the VM's window for signing in, and should close it again.
    pub auto_connected: bool,
    pub screen: Rect,
    pub foreground: Option<WindowId>,
    /// Topmost first.
    pub windows: Vec<GuestWindow>,
    /// Bumped when `windows` changes.
    pub list_seq: u64,
    pub views: HashMap<WindowId, View>,
    /// (AppUserModelID or program name, launcher name), for host app ids.
    pub apps: Vec<(String, String)>,
    /// Recent window lists (when they arrived, windows, foreground), oldest first.
    history: VecDeque<(Instant, Vec<GuestWindow>, Option<WindowId>)>,
    /// When the agent last told us its list (new, or unchanged).
    last_heard: Option<Instant>,
    /// The agent sends "unchanged" ticks (newer Guest Tools do).
    ticks: bool,
    clock: GuestClock,
    /// Each window's (title, app id, program), sent once.
    names: HashMap<WindowId, (String, String, String)>,
    /// The guest pointer's shape. `Custom` (also what older Guest Tools
    /// imply) means an app's own pointer: we draw its picture if we have it.
    pub pointer: CursorKind,
    /// That picture: hotspot, size, straight-alpha BGRA, and a number that
    /// changes with it…
    custom_pointer: Option<(u16, u16, u16, u16, Vec<u8>, u64)>,
    /// …and its texture, with the number it was made from.
    pointer_tex: Option<(u64, egui::TextureHandle)>,
    /// When the Guest Tools went away (signed out), if they have.
    gone_at: Option<Instant>,
}

/// How long the agent takes to look over all the windows (a list is
/// stamped as it starts, but may show changes from a little later).
const SNAPSHOT_SPAN: Duration = Duration::from_millis(25);

/// Maps the agent's clock to ours. Messages take anything from a moment to
/// half a second over the serial link, so we take the offset from the
/// quickest ones seen lately (as NTP does).
#[derive(Default)]
pub struct GuestClock {
    epoch: Option<Instant>,
    /// (when received, our µs since epoch minus theirs)
    samples: VecDeque<(Instant, i64)>,
}

impl GuestClock {
    /// When something stamped `guest_us` on the agent's clock happened, on ours.
    pub fn host_time(&mut self, received: Instant, guest_us: u64) -> Instant {
        let epoch = *self.epoch.get_or_insert(received);
        let ours = received.saturating_duration_since(epoch).as_micros() as i64;
        self.samples.push_back((received, ours - guest_us as i64));
        while self.samples.len() > 1 && self.samples.front().is_some_and(|s| received.duration_since(s.0) > Duration::from_secs(30)) {
            self.samples.pop_front();
        }
        let offset = self.samples.iter().map(|s| s.1).min().unwrap_or(0);
        let at = guest_us as i64 + offset;
        if at >= 0 {
            (epoch + Duration::from_micros(at as u64)).min(received)
        } else {
            epoch
        }
    }
}


/// One host window.
pub struct View {
    cache: Vec<Color32>,
    size: (u32, u32),
    texture: Option<egui::TextureHandle>,
    seen: (u64, Vec<Rect>, Rect),
    focused: bool,
    held: Modifiers,
    buttons: u8,
    abs: Option<(u16, u16)>,
    wheel: f32,
    /// Host size last seen (physical pixels) and since when, for resizes.
    host_size: (u32, u32),
    host_since: Instant,
    sent_size: (u32, u32),
    /// When we last asked the guest for a size.
    sent_at: Instant,
    /// Not drawn yet: the host window may not be the guest's size.
    fresh: bool,
    /// Guest client size last seen, to follow the guest's own resizes.
    guest_size: (u32, u32),
    /// A click waiting for the window to come to the front.
    hold_since: Option<Instant>,
    minimised: bool,
    /// From the shared memory: the captured picture and its size, which
    /// version of it we have, and the menus last laid over it.
    captured: bool,
    base: Vec<Color32>,
    base_size: (u32, u32),
    surface_seq: u64,
    menus_seen: Option<(u64, Vec<Rect>)>,
}

impl View {
    fn new(g: &GuestWindow) -> Self {
        let size = (g.client.width, g.client.height);
        Self {
            cache: vec![Color32::from_gray(240); (size.0 * size.1) as usize],
            size,
            texture: None,
            seen: (u64::MAX, vec![], Rect::new(0, 0, 0, 0)),
            focused: false,
            held: Modifiers::NONE,
            buttons: 0,
            abs: None,
            wheel: 0.0,
            host_size: size,
            host_since: Instant::now(),
            sent_size: size,
            sent_at: Instant::now() - Duration::from_secs(10),
            fresh: true,
            guest_size: size,
            hold_since: None,
            minimised: false,
            captured: false,
            base: vec![],
            base_size: (0, 0),
            surface_seq: 0,
            menus_seen: None,
        }
    }
}

impl VmSeamless {
    pub fn new(apps: Vec<(String, String)>) -> Self {
        Self {
            wanted: true,
            since: Instant::now(),
            agent_up: false,
            sent_mode: None,
            auto_connected: false,
            screen: Rect::new(0, 0, 0, 0),
            foreground: None,
            windows: vec![],
            list_seq: 0,
            views: HashMap::new(),
            apps,
            history: VecDeque::new(),
            last_heard: None,
            ticks: false,
            custom_pointer: None,
            pointer_tex: None,
            gone_at: None,
            clock: GuestClock::default(),
            names: HashMap::new(),
            pointer: CursorKind::Custom,
        }
    }

    /// Take in what the agent said.
    pub fn apply(&mut self, events: Vec<(Instant, Message)>) {
        for (at, m) in events {
            match m {
                Message::WindowTick(t) => {
                    let when = self.clock.host_time(at, t);
                    self.last_heard = Some(when);
                    self.ticks = true;
                    self.agent_up = true;
                    self.gone_at = None;
                }
                Message::Cursor(k) => self.pointer = k,
                Message::CursorShape { hotspot_x, hotspot_y, width, height, bgra } => {
                    let n = self.custom_pointer.as_ref().map_or(1, |c| c.5 + 1);
                    self.custom_pointer = Some((hotspot_x, hotspot_y, width, height, bgra, n));
                }
                Message::AgentGone => {
                    // Signed out (or shut down): the app windows go, and if
                    // nobody signs back in shortly the VM's screen opens so
                    // they can.
                    self.agent_up = false;
                    self.gone_at = Some(at);
                    self.sent_mode = None;
                    self.windows.clear();
                    self.history.clear();
                    self.list_seq += 1;
                }
                Message::Hello { .. } => {
                    self.agent_up = true;
                    self.gone_at = None;
                    // A (re)started agent needs telling again, and has a new clock.
                    self.sent_mode = None;
                    self.clock = GuestClock::default();
                    self.names.clear();
                }
                Message::WindowMeta { id, title, app_id, exe } => {
                    self.names.insert(id, (title, app_id, exe));
                }
                Message::WindowList { time_us, screen, foreground, windows } => {
                    let when = self.clock.host_time(at, time_us);
                    let windows: Vec<GuestWindow> = windows
                        .into_iter()
                        .map(|g| {
                            let (title, app_id, exe) = self.names.get(&g.id).cloned().unwrap_or_default();
                            GuestWindow {
                                id: g.id,
                                owner: g.owner,
                                kind: g.kind,
                                state: g.state,
                                title,
                                app_id,
                                exe,
                                frame: g.frame,
                                client: g.client,
                            }
                        })
                        .collect();
                    self.names.retain(|id, _| windows.iter().any(|w| w.id == *id));
                    self.screen = screen;
                    self.foreground = foreground;
                    self.history.push_back((when, windows.clone(), foreground));
                    while self.history.len() > 1 && self.history.front().is_some_and(|h| when.saturating_duration_since(h.0) > Duration::from_secs(2)) {
                        self.history.pop_front();
                    }
                    self.windows = windows;
                    self.list_seq += 1;
                    self.last_heard = Some(when);
                    self.agent_up = true;
                    self.gone_at = None;
                }
                _ => {}
            }
        }
    }

    /// Should the VM's screen open so you can sign in?
    pub fn needs_sign_in(&self) -> bool {
        let waited = match self.gone_at {
            // Signed out a moment ago: give it a few seconds (a restarting
            // agent comes straight back).
            Some(t) => t.elapsed() > Duration::from_secs(5),
            None => self.since.elapsed() > SIGN_IN_GRACE,
        };
        self.wanted && !self.agent_up && !self.auto_connected && waited
    }

    /// The host app id for a guest window: its launcher's name when it's
    /// one of the VM's published apps (so the dock shows the right icon).
    pub fn host_app_id(&self, vm_id: &str, g: &GuestWindow) -> String {
        let exe = g.exe.rsplit('\\').next().unwrap_or("").to_lowercase();
        for (id, launcher) in &self.apps {
            let id_l = id.to_lowercase();
            if (!g.app_id.is_empty() && id_l == g.app_id.to_lowercase()) || (!exe.is_empty() && id_l.ends_with(&format!("\\{exe}"))) {
                return launcher.clone();
            }
        }
        format!("guestwright-{vm_id}")
    }

    /// A host title for a guest window. Untitled ones (many dialogs): their
    /// owner's title, else the program's name.
    pub fn title_for(&self, g: &GuestWindow) -> String {
        if !g.title.is_empty() {
            return g.title.clone();
        }
        if let Some(o) = g.owner.and_then(|o| self.window(o)).filter(|o| !o.title.is_empty()) {
            return o.title.clone();
        }
        let exe = g.exe.rsplit('\\').next().unwrap_or("").trim_end_matches(".exe").trim_end_matches(".EXE");
        if exe.is_empty() { "Windows app".to_string() } else { exe.to_string() }
    }

    pub fn window(&self, id: WindowId) -> Option<&GuestWindow> {
        self.windows.iter().find(|w| w.id == id)
    }

    /// Frames of windows above `id` that hide parts of it. Its own dialogs
    /// and menus don't count (they belong in its picture), and nor do
    /// ownerless menus while it's the foreground window (they're its menus).
    fn covers(&self, id: WindowId) -> Vec<Rect> {
        covers_in(&self.windows, self.foreground, id)
    }

    /// The lists that may describe the guest at time `t`: the latest that
    /// arrived by then, and any that arrived soon after (taken just before).
    fn lists_at(&self, t: Instant) -> impl Iterator<Item = &(Instant, Vec<GuestWindow>, Option<WindowId>)> {
        let start = self.history.iter().rposition(|h| h.0 <= t).unwrap_or(0);
        self.history.iter().skip(start).take_while(move |h| h.0 <= t + SNAPSHOT_SPAN)
    }

    /// Everything that may have covered `id` at time `t`.
    fn covers_at(&self, id: WindowId, t: Instant) -> Vec<Rect> {
        if self.history.is_empty() {
            return self.covers(id);
        }
        let mut out: Vec<Rect> = vec![];
        for (_, list, fg) in self.lists_at(t) {
            for r in covers_in(list, *fg, id) {
                if !out.contains(&r) {
                    out.push(r);
                }
            }
        }
        out
    }

    /// The window's own menus and tooltips on screen at time `t`: windows it
    /// owns, and ownerless menus while it's in front (they're its).
    fn own_popups_at(&self, id: WindowId, t: Instant) -> Vec<Rect> {
        let Some((_, list, fg)) = self.lists_at(t).next().or(self.history.back()) else { return vec![] };
        let mut out = vec![];
        for w in list {
            if w.id == id {
                break;
            }
            if w.state == WindowState::Minimised || !matches!(w.kind, WindowKind::Popup | WindowKind::Tooltip) {
                continue;
            }
            if owned_by(list, w, id) || (w.owner.is_none() && *fg == Some(id)) {
                out.push(w.frame);
            }
        }
        out
    }

    /// `id` as it was at time `t`.
    fn window_at(&self, id: WindowId, t: Instant) -> Option<GuestWindow> {
        self.lists_at(t)
            .next()
            .and_then(|h| h.1.iter().find(|w| w.id == id).cloned())
            .or_else(|| self.window(id).cloned())
    }

    /// Frames up to this moment can be matched with a window list.
    fn usable_until(&self) -> Instant {
        let now = Instant::now();
        match self.last_heard {
            // Only frames we have a window list for: if the agent goes
            // quiet, the windows wait rather than show what they shouldn't.
            Some(t) if self.ticks => t,
            _ => now,
        }
    }
}

fn owned_by(list: &[GuestWindow], w: &GuestWindow, id: WindowId) -> bool {
    let mut cur = w.owner;
    for _ in 0..8 {
        match cur {
            Some(o) if o == id => return true,
            Some(o) => cur = list.iter().find(|x| x.id == o).and_then(|w| w.owner),
            None => return false,
        }
    }
    false
}

/// Frames of windows above `id` in `list` that hide parts of it. Its own
/// dialogs and menus don't count (they belong in its picture), and nor do
/// ownerless menus while it's the foreground window (they're its menus).
fn covers_in(list: &[GuestWindow], foreground: Option<WindowId>, id: WindowId) -> Vec<Rect> {
    let mut out = vec![];
    for w in list {
        if w.id == id {
            break;
        }
        if w.state == WindowState::Minimised || owned_by(list, w, id) {
            continue;
        }
        if w.owner.is_none() && matches!(w.kind, WindowKind::Popup | WindowKind::Tooltip) && foreground == Some(id) {
            continue;
        }
        out.push(w.frame);
    }
    out
}

impl VmSeamless {
}

/// The parts of row `y` between `x0` and `x1` that no rectangle covers.
pub fn visible_spans(y: i32, x0: i32, x1: i32, covers: &[Rect]) -> Vec<(i32, i32)> {
    let mut spans = vec![(x0, x1)];
    for c in covers {
        if y < c.y || y >= c.y + c.height as i32 {
            continue;
        }
        let (cx0, cx1) = (c.x, c.x + c.width as i32);
        let mut next = Vec::with_capacity(spans.len() + 1);
        for (a, b) in spans {
            if cx1 <= a || cx0 >= b {
                next.push((a, b));
                continue;
            }
            if cx0 > a {
                next.push((a, cx0));
            }
            if cx1 < b {
                next.push((cx1, b));
            }
        }
        spans = next;
        if spans.is_empty() {
            break;
        }
    }
    spans
}

/// Copy the uncovered parts of `client` from the framebuffer into `cache`
/// (client-sized, row-major).
pub fn copy_visible(fb: &[u8], mode: Mode, client: Rect, covers: &[Rect], cache: &mut [Color32]) {
    let (sw, sh) = (mode.width as i32, mode.height as i32);
    let stride = mode.stride as usize;
    let w = client.width as i32;
    for row in 0..client.height as i32 {
        let y = client.y + row;
        if y < 0 || y >= sh {
            continue;
        }
        let x0 = client.x.max(0);
        let x1 = (client.x + w).min(sw);
        if x0 >= x1 {
            continue;
        }
        for (a, b) in visible_spans(y, x0, x1, covers) {
            let src = &fb[y as usize * stride + a as usize * 4..y as usize * stride + b as usize * 4];
            let dst = (row * w + (a - client.x)) as usize;
            for (i, p) in src.chunks_exact(4).enumerate() {
                cache[dst + i] = Color32::from_rgb(p[2], p[1], p[0]);
            }
        }
    }
}

/// Our pointer for the guest's. A custom one the guest draws itself.
fn host_pointer(k: CursorKind) -> egui::CursorIcon {
    use egui::CursorIcon as C;
    match k {
        CursorKind::Arrow => C::Default,
        CursorKind::Text => C::Text,
        CursorKind::Wait => C::Wait,
        CursorKind::Progress => C::Progress,
        CursorKind::Hand => C::PointingHand,
        CursorKind::Crosshair => C::Crosshair,
        CursorKind::ResizeNS => C::ResizeVertical,
        CursorKind::ResizeEW => C::ResizeHorizontal,
        CursorKind::ResizeNWSE => C::ResizeNwSe,
        CursorKind::ResizeNESW => C::ResizeNeSw,
        CursorKind::Move => C::Move,
        CursorKind::NotAllowed => C::NotAllowed,
        CursorKind::Help => C::Help,
        CursorKind::Hidden | CursorKind::Custom => C::None,
    }
}

/// Like `copy_visible`, but only the part of `client` inside `region`.
pub fn copy_region(fb: &[u8], mode: Mode, client: Rect, region: Rect, covers: &[Rect], cache: &mut [Color32]) {
    let x0 = region.x.max(client.x);
    let y0 = region.y.max(client.y);
    let x1 = (region.x + region.width as i32).min(client.x + client.width as i32);
    let y1 = (region.y + region.height as i32).min(client.y + client.height as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let (sw, sh) = (mode.width as i32, mode.height as i32);
    let stride = mode.stride as usize;
    let w = client.width as i32;
    for y in y0.max(0)..y1.min(sh) {
        for (a, b) in visible_spans(y, x0.max(0), x1.min(sw), covers) {
            let src = &fb[y as usize * stride + a as usize * 4..y as usize * stride + b as usize * 4];
            let dst = ((y - client.y) * w + (a - client.x)) as usize;
            for (i, p) in src.chunks_exact(4).enumerate() {
                if let Some(c) = cache.get_mut(dst + i) {
                    *c = Color32::from_rgb(p[2], p[1], p[0]);
                }
            }
        }
    }
}

/// Draw one seamless window and pass its input on.
pub fn window_ui(ui: &mut egui::Ui, disp: &mut DisplayView, vm: &mut VmSeamless, id: WindowId) {
    let ctx = ui.ctx().clone();
    ctx.request_repaint_after(Duration::from_millis(33));
    let ppp = ctx.pixels_per_point();
    // Hear the agent here too: the main window may be drawing rarely.
    vm.apply(disp.take_agent_events());
    let Some(g) = vm.window(id).cloned() else { return };
    let covers = vm.covers(id);
    let usable = vm.usable_until();
    // The newest frame we have a window list for, the window as it was then,
    // and anything that may have covered it while that frame was drawn.
    // A frame shows the screen until the next one; judge it at the latest
    // moment we both know it was on screen and have the window list for.
    let pixels = disp.frame_before(usable).map(|(until, seq, mode, fb)| {
        let t = until.min(usable);
        (seq, mode, fb, vm.window_at(id, t), vm.covers_at(id, t), vm.own_popups_at(id, t))
    });
    // The window's own picture, if the Guest Tools capture it (into shared
    // memory or over the fast link).
    let captured = disp.captured(id, vm.views.get(&id).map_or(0, |v| v.surface_seq));
    if captured.as_ref().is_some_and(|c| c.ask_whole) {
        disp.send_agent(&Message::WindowRefresh { id });
    }
    let screen = vm.screen;
    let foreground = vm.foreground;
    let pointer = vm.pointer;
    // An app's own pointer, as a texture (made again when it changes).
    if let Some((_, _, w, h, bgra, n)) = &vm.custom_pointer {
        // (A pointer: small, and the size the guest says.)
        if vm.pointer_tex.as_ref().is_none_or(|t| t.0 != *n)
            && *w > 0
            && *h > 0
            && *w <= 256
            && *h <= 256
            && bgra.len() == *w as usize * *h as usize * 4
        {
            let px: Vec<Color32> = bgra.chunks_exact(4).map(|p| Color32::from_rgba_unmultiplied(p[2], p[1], p[0], p[3])).collect();
            let img = ColorImage::new([*w as usize, *h as usize], px);
            vm.pointer_tex = Some((*n, ctx.load_texture("seamless-pointer", img, TextureOptions::NEAREST)));
        }
    }
    let custom = match (&vm.custom_pointer, &vm.pointer_tex) {
        (Some((hx, hy, w, h, _, n)), Some((tn, tex))) if n == tn => Some((*hx, *hy, *w, *h, tex.id())),
        _ => None,
    };
    let view = vm.views.entry(id).or_insert_with(|| View::new(&g));

    let gsize = (g.client.width, g.client.height);
    if g.state != WindowState::Minimised && gsize.0 > 0 && gsize.1 > 0 {
        view.guest_size = gsize;
    }
    // Minimised in the guest: minimise here too, once.
    let min = g.state == WindowState::Minimised;
    if min != view.minimised {
        view.minimised = min;
        if min {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
    }

    // Pixels. Best: the window's own captured picture (nothing can cover
    // it), with its menus (separate windows) laid over it from the screen.
    // Otherwise: cut from the screen, from the newest frame we have a
    // window list for, leaving out anything that may have covered it.
    let mut changed = false;
    if let Some(cap) = captured.filter(|c| !min && (c.version != 0 || !view.base.is_empty())) {
        if let Some((w, h, px)) = cap.fresh {
            view.surface_seq = cap.version;
            view.base = px;
            view.base_size = (w, h);
            changed = true;
        }
        view.captured = true;
        // Menus on screen change the picture; with none, screen changes don't.
        let menus = pixels.as_ref().map(|p| (p.0, p.5.clone(), p.4.clone()));
        let menu_key = menus.as_ref().map(|m| (if m.1.is_empty() { 0 } else { m.0 }, m.1.clone()));
        if menu_key != view.menus_seen {
            changed = true;
        }
        if changed && !view.base.is_empty() {
            view.size = view.base_size;
            view.cache = view.base.clone();
            view.menus_seen = menu_key;
            if let (Some((_, mode, fb, then, _, _)), Some((_, popups, covered))) = (&pixels, menus) {
                // Menus only line up if the picture is the size the window is.
                if let Some(then) = then.as_ref().filter(|w| (w.client.width, w.client.height) == view.base_size) {
                    for r in &popups {
                        copy_region(fb, *mode, then.client, *r, &covered, &mut view.cache);
                    }
                }
            }
        }
    } else if let Some((seq, mode, fb, then, covered, _)) = &pixels {
        view.captured = false;
        let then = then.as_ref().filter(|w| (w.client.width, w.client.height) == gsize);
        if let Some(then) = then.filter(|_| !min && gsize.0 > 0 && gsize.1 > 0) {
            let key = (*seq, covered.clone(), then.client);
            if key != view.seen {
                view.seen = key;
                if view.size != gsize {
                    view.size = gsize;
                    view.cache = vec![Color32::from_gray(240); (gsize.0 * gsize.1) as usize];
                }
                copy_visible(fb, *mode, then.client, covered, &mut view.cache);
                changed = true;
            }
        }
    }
    if changed && view.size.0 > 0 && view.size.1 > 0 && view.cache.len() == (view.size.0 * view.size.1) as usize {
        let image = ColorImage::new([view.size.0 as usize, view.size.1 as usize], view.cache.clone());
        match &mut view.texture {
            Some(t) => t.set(image, TextureOptions::NEAREST),
            None => view.texture = Some(ctx.load_texture(format!("seamless-{id:x}"), image, TextureOptions::NEAREST)),
        }
    }

    let rect = ui.max_rect();
    let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    // Pixel for pixel from the top left: while a resize catches up, the
    // picture stays sharp and the new space is plain until the app fills it.
    painter.rect_filled(rect, 0.0, Color32::from_gray(240));
    if let Some(t) = &view.texture {
        let r = egui::Rect::from_min_size(rect.min, egui::vec2(view.size.0 as f32, view.size.1 as f32) / ppp);
        painter.image(t.id(), r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
    }

    let mut actions: Vec<WindowAction> = vec![];

    // Close: ask the app (it may want to save first); it goes when it's gone.
    if ctx.input(|i| i.viewport().close_requested()) {
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        actions.push(WindowAction::Close);
    }

    // Focus here brings the guest window to the front (and restores it).
    let focused = ctx.input(|i| i.focused);
    if focused && !view.focused {
        actions.push(if min { WindowAction::Restore } else { WindowAction::Activate });
        if min {
            actions.push(WindowAction::Activate);
        }
    }
    if !focused && view.focused {
        // Let go of anything held, so no key or button sticks in the guest.
        let mut up = vec![];
        for (on, k) in [(view.held.shift, keymap::LSHIFT), (view.held.ctrl, keymap::LCTRL), (view.held.alt, keymap::LALT)] {
            if on {
                up.extend(keymap::bytes(k, false));
            }
        }
        view.held = Modifiers::NONE;
        disp.send_keys(&up);
        if view.buttons != 0 {
            view.buttons = 0;
            if let Some((x, y)) = view.abs {
                disp.send(&control::tablet(x, y, 0, 0));
            }
        }
    }
    view.focused = focused;

    // Sizes. The host window opens at the guest's size; after that, resizing
    // it resizes the guest window as you drag (a few times a second), and
    // the guest's own changes (maximising, an app sizing itself, a size it
    // won't take) come back here once nobody is dragging.
    let host = ((rect.width() * ppp).round() as u32, (rect.height() * ppp).round() as u32);
    if view.fresh {
        view.fresh = false;
        view.host_size = host;
        view.sent_size = host;
        if host != view.guest_size {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(view.guest_size.0 as f32, view.guest_size.1 as f32) / ppp));
            view.sent_size = view.guest_size;
            view.host_since = Instant::now();
        }
    } else if host != view.host_size {
        view.host_size = host;
        view.host_since = Instant::now();
    }
    if !min && view.host_size != view.sent_size && view.sent_at.elapsed() > Duration::from_millis(100) {
        view.sent_size = view.host_size;
        view.sent_at = Instant::now();
        actions.push(WindowAction::Resize { width: view.host_size.0.max(40), height: view.host_size.1.max(20) });
    }
    let quiet = view.host_since.elapsed() > Duration::from_millis(1000) && view.sent_at.elapsed() > Duration::from_millis(1000);
    if quiet && !min && view.guest_size != view.host_size {
        let gs = view.guest_size;
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(gs.0 as f32, gs.1 as f32) / ppp));
        view.sent_size = gs;
        view.host_since = Instant::now();
    }

    // Pointer.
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
    if let Some(p) = pos.filter(|_| !min && screen.width > 0 && screen.height > 0) {
        let over = response.contains_pointer() && rect.contains(p);
        if over || view.buttons != 0 {
            if over {
                match (pointer, custom) {
                    // An app's own pointer: drawn here, where ours is.
                    (CursorKind::Custom, Some((hx, hy, w, h, tex))) => {
                        ctx.set_cursor_icon(egui::CursorIcon::None);
                        let at = p - egui::vec2(hx as f32, hy as f32) / ppp;
                        let r = egui::Rect::from_min_size(at, egui::vec2(w as f32, h as f32) / ppp);
                        ui.painter().with_clip_rect(rect).image(tex, r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                    }
                    (CursorKind::Custom, None) => ctx.set_cursor_icon(egui::CursorIcon::Default),
                    (k, _) => ctx.set_cursor_icon(host_pointer(k)),
                }
                view.wheel += wheel;
            }
            // Pixel for pixel, as drawn (kept inside the guest window).
            let gx = g.client.x as f32 + ((p.x - rect.min.x) * ppp).clamp(0.0, g.client.width.saturating_sub(1) as f32);
            let gy = g.client.y as f32 + ((p.y - rect.min.y) * ppp).clamp(0.0, g.client.height.saturating_sub(1) as f32);
            let scale = |v: f32, len: u32| ((v / len as f32).clamp(0.0, 1.0) * control::TABLET_MAX as f32).round() as u16;
            let xy = (scale(gx, screen.width), scale(gy, screen.height));
            let mut b = if over || view.buttons != 0 { down } else { 0 };
            // A press where another guest window lies on top would land on
            // that one: bring ours forward first and hold the press briefly.
            if b != 0 && view.buttons == 0 {
                let hidden = covers.iter().any(|c| c.contains(gx as i32, gy as i32));
                if hidden && foreground != Some(id) {
                    let since = *view.hold_since.get_or_insert_with(|| {
                        actions.push(WindowAction::Activate);
                        Instant::now()
                    });
                    if since.elapsed() < Duration::from_millis(400) {
                        b = 0;
                    }
                }
            }
            if b == 0 && down == 0 {
                view.hold_since = None;
            }
            if b != 0 {
                view.hold_since = None;
            }
            let w = view.wheel.trunc();
            view.wheel -= w;
            if Some(xy) != view.abs || b != view.buttons || w != 0.0 {
                view.abs = Some(xy);
                view.buttons = b;
                disp.send(&control::tablet(xy.0, xy.1, b, w.clamp(-127.0, 127.0) as i8));
            }
        }
    }

    // Keyboard, while this window has focus.
    if focused {
        let (events, mods) = ctx.input(|i| (i.events.clone(), i.modifiers));
        let keys = keys_for(&events, mods, &mut view.held);
        disp.send_keys(&keys);
    }

    for a in actions {
        disp.send_agent(&Message::Window { id, action: a });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gw_seamless::protocol::WindowGeom;

    #[test]
    fn spans_skip_covered_parts() {
        let covers = [Rect::new(10, 0, 5, 10), Rect::new(30, 5, 100, 1)];
        assert_eq!(visible_spans(0, 0, 50, &covers), vec![(0, 10), (15, 50)]);
        assert_eq!(visible_spans(5, 0, 50, &covers), vec![(0, 10), (15, 30)]);
        assert_eq!(visible_spans(20, 0, 50, &covers), vec![(0, 50)]);
        assert!(visible_spans(0, 11, 14, &covers).is_empty());
    }

    fn win(id: WindowId, owner: Option<WindowId>, kind: WindowKind, frame: Rect) -> GuestWindow {
        GuestWindow {
            id,
            owner,
            kind,
            state: WindowState::Normal,
            title: String::new(),
            app_id: String::new(),
            exe: String::new(),
            frame,
            client: frame,
        }
    }

    #[test]
    fn own_dialogs_and_menus_dont_cover() {
        let mut s = VmSeamless::new(vec![]);
        s.windows = vec![
            win(4, None, WindowKind::Popup, Rect::new(0, 0, 10, 10)), // a menu
            win(3, Some(1), WindowKind::Dialog, Rect::new(0, 0, 10, 10)),
            win(2, None, WindowKind::Normal, Rect::new(5, 5, 10, 10)),
            win(1, None, WindowKind::Normal, Rect::new(0, 0, 50, 50)),
        ];
        s.foreground = Some(1);
        assert_eq!(s.covers(1), vec![Rect::new(5, 5, 10, 10)]);
        s.foreground = Some(2);
        assert_eq!(s.covers(1), vec![Rect::new(0, 0, 10, 10), Rect::new(5, 5, 10, 10)]);
        assert_eq!(s.covers(2).len(), 1, "only the menu is above it, and it isn't the foreground's");
    }

    #[test]
    fn covers_follow_time() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut s = VmSeamless::new(vec![]);
        let geom = |id, frame| WindowGeom { id, owner: None, kind: WindowKind::Normal, state: WindowState::Normal, frame, client: frame };
        let excel = geom(2, Rect::new(0, 0, 10, 10));
        let notepad = geom(1, Rect::new(0, 0, 50, 50));
        let list = |t: u64, w: Vec<WindowGeom>| Message::WindowList { time_us: t * 1000, screen: Rect::new(0, 0, 100, 100), foreground: None, windows: w };
        // The first arrives at once; the others are slow to arrive (the
        // link's busy), but their stamps say when they were true.
        s.apply(vec![
            (ms(0), list(0, vec![notepad.clone()])),
            (ms(400), list(100, vec![excel.clone(), notepad.clone()])),
            (ms(700), list(300, vec![notepad.clone()])),
            (ms(700), Message::WindowTick(350_000)),
        ]);
        assert!(s.covers_at(1, ms(50)).is_empty());
        assert_eq!(s.covers_at(1, ms(90)).len(), 1, "a list stamped just after may already apply");
        assert_eq!(s.covers_at(1, ms(200)).len(), 1, "Excel was there from 100 ms, though we only heard at 400");
        assert!(s.covers_at(1, ms(340)).is_empty(), "gone once a later list says so");
        assert_eq!(s.usable_until(), ms(350));
    }

    #[test]
    fn signing_out_closes_windows_then_shows_the_screen() {
        let mut s = VmSeamless::new(vec![]);
        let t0 = Instant::now();
        s.apply(vec![
            (t0, Message::Hello { version: 1, os: None, capabilities: 0, agent_version: String::new() }),
            (t0, Message::WindowList { time_us: 0, screen: Rect::new(0, 0, 100, 100), foreground: None, windows: vec![] }),
        ]);
        s.sent_mode = Some(true);
        assert!(s.agent_up && !s.needs_sign_in());
        s.windows = vec![win(1, None, WindowKind::Normal, Rect::new(0, 0, 50, 50))];
        s.apply(vec![(Instant::now() - Duration::from_secs(2), Message::AgentGone)]);
        assert!(!s.agent_up && s.windows.is_empty() && s.sent_mode.is_none());
        assert!(!s.needs_sign_in(), "a moment's grace first");
        s.gone_at = Some(Instant::now() - Duration::from_secs(6));
        assert!(s.needs_sign_in());
        s.apply(vec![(Instant::now(), Message::Hello { version: 1, os: None, capabilities: 0, agent_version: String::new() })]);
        assert!(s.agent_up && !s.needs_sign_in());
    }

    #[test]
    fn guest_clock_uses_the_quickest_message() {
        let t0 = Instant::now();
        let mut c = GuestClock::default();
        // Guest clock starts 5 s behind ours; deliveries take 2–300 ms.
        let a = c.host_time(t0 + Duration::from_millis(300), 0);
        assert_eq!(a, t0 + Duration::from_millis(300), "nothing better known yet");
        let b = c.host_time(t0 + Duration::from_millis(1002), 1_000_000);
        assert_eq!(b, t0 + Duration::from_millis(1002));
        let later = c.host_time(t0 + Duration::from_millis(2300), 2_000_000);
        assert_eq!(later, t0 + Duration::from_millis(2002), "slow delivery corrected");
    }

    #[test]
    fn regions_copy_only_inside() {
        let mode = Mode { enabled: true, width: 4, height: 2, bpp: 32, stride: 16, generation: 0 };
        let mut fb = vec![0u8; 32];
        for (i, px) in fb.chunks_exact_mut(4).enumerate() {
            px[2] = i as u8;
        }
        let mut cache = vec![Color32::BLACK; 8];
        copy_region(&fb, mode, Rect::new(0, 0, 4, 2), Rect::new(2, 1, 5, 5), &[], &mut cache);
        let got: Vec<u8> = cache.iter().map(|c| c.r()).collect();
        assert_eq!(got, vec![0, 0, 0, 0, 0, 0, 6, 7]);
    }

    #[test]
    fn copies_only_what_shows() {
        let mode = Mode { enabled: true, width: 4, height: 2, bpp: 32, stride: 16, generation: 0 };
        let mut fb = vec![0u8; 32];
        for (i, px) in fb.chunks_exact_mut(4).enumerate() {
            px[2] = i as u8; // red = pixel index
        }
        let mut cache = vec![Color32::BLACK; 4];
        copy_visible(&fb, mode, Rect::new(1, 0, 2, 2), &[Rect::new(2, 1, 1, 1)], &mut cache);
        assert_eq!(cache[0].r(), 1);
        assert_eq!(cache[1].r(), 2);
        assert_eq!(cache[2].r(), 5);
        assert_eq!(cache[3], Color32::BLACK, "covered: left alone");
    }

    #[test]
    fn app_ids_follow_launchers() {
        let s = VmSeamless::new(vec![
            ("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".into(), "guestwright-vm-1".into()),
            ("{6D809377-6AF0-444B-8957-A3773F02200E}\\Microsoft Office\\root\\Office16\\WINWORD.EXE".into(), "guestwright-vm-2".into()),
        ]);
        let mut g = win(1, None, WindowKind::Normal, Rect::new(0, 0, 1, 1));
        g.app_id = "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".into();
        assert_eq!(s.host_app_id("vm", &g), "guestwright-vm-1");
        g.app_id.clear();
        g.exe = "C:\\Program Files\\Microsoft Office\\root\\Office16\\WINWORD.EXE".into();
        assert_eq!(s.host_app_id("vm", &g), "guestwright-vm-2");
        g.exe = "C:\\Windows\\regedit.exe".into();
        assert_eq!(s.host_app_id("vm", &g), "guestwright-vm");
    }
}
