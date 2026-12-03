//! Seamless mode: report the app windows on the guest's screen to the host
//! (which shows each as a window of its own), hide the taskbar, and do
//! what the host asks of a window (focus, close, resize…).

use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::time::Duration;

use gw_seamless::protocol::{CursorKind, GuestWindow, Message, Rect, WindowAction, WindowGeom, WindowId, WindowKind, WindowState};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::win::ToLink;

static ON: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
/// The host (re)asked for seamless mode: send everything afresh.
static RESEND: AtomicBool = AtomicBool::new(false);

/// Microseconds on this agent's clock, for timing window lists.
fn now_us() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}
/// The work area before we took the taskbar away.
static SAVED_WORK_AREA: Mutex<Option<RECT>> = Mutex::new(None);
/// When we last set the work area: setting it tells every window in the
/// session, so not often (Explorer may keep putting its own back).
static WORK_AREA_SET: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Window classes that are part of the desktop shell, never apps.
const SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Windows.UI.Core.CoreWindow",
    "Shell_InputSwitchTopLevelWindow",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "XamlExplorerHostIslandWindow",
    "GuestwrightAgentWindow",
];

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: buffer and length match.
    let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn title_of(h: HWND) -> String {
    let mut buf = [0u16; 512];
    // SAFETY: buffer and length match.
    let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn rect(r: RECT) -> Rect {
    Rect::new(r.left, r.top, (r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32)
}

fn exe_of(pid: u32, cache: &mut HashMap<u32, String>) -> String {
    if let Some(e) = cache.get(&pid) {
        return e.clone();
    }
    let mut out = String::new();
    // SAFETY: a query-only handle, closed below.
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if !p.is_null() {
            let mut buf = [0u16; 1024];
            let mut n = buf.len() as u32;
            if QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut n) != 0 {
                out = String::from_utf16_lossy(&buf[..n as usize]);
            }
            CloseHandle(p);
        }
    }
    cache.insert(pid, out.clone());
    out
}

/// The window's AppUserModelID, if it has one (packaged apps do).
fn aumid_of(h: HWND) -> String {
    use windows::Win32::Foundation::{HWND as WHWND, PROPERTYKEY};
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
    const PKEY_APPUSERMODEL_ID: PROPERTYKEY = PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
        pid: 5,
    };
    // SAFETY: COM is initialised on this thread; the string is freed.
    unsafe {
        let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(WHWND(h)) else { return String::new() };
        let Ok(v) = store.GetValue(&PKEY_APPUSERMODEL_ID) else { return String::new() };
        match PropVariantToStringAlloc(&v) {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

fn cloaked(h: HWND) -> bool {
    let mut c: u32 = 0;
    // SAFETY: out value of the size asked for.
    let r = unsafe { DwmGetWindowAttribute(h, DWMWA_CLOAKED as u32, &mut c as *mut u32 as *mut _, 4) };
    r == 0 && c != 0
}

fn visible_frame(h: HWND) -> RECT {
    let mut r: RECT = unsafe { std::mem::zeroed() };
    // SAFETY: out value of the size asked for; falls back to the window rect.
    unsafe {
        if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS as u32, &mut r as *mut RECT as *mut _, std::mem::size_of::<RECT>() as u32)
            != 0
        {
            GetWindowRect(h, &mut r);
        }
    }
    r
}

fn client_on_screen(h: HWND) -> RECT {
    let mut r: RECT = unsafe { std::mem::zeroed() };
    // SAFETY: plain window queries into our own structures.
    unsafe {
        GetClientRect(h, &mut r);
        let mut tl = POINT { x: 0, y: 0 };
        ClientToScreen(h, &mut tl);
        RECT { left: tl.x, top: tl.y, right: tl.x + r.right, bottom: tl.y + r.bottom }
    }
}

/// What the host shows of a window: its client area, plus the menu bar
/// above it if it has one (classic apps draw that outside the client area).
fn content_rect(h: HWND) -> RECT {
    let mut r = client_on_screen(h);
    // Apps that draw tabs or menus in the title area (the new Notepad,
    // Explorer…) keep more than a plain title bar outside the client area:
    // show those from the top of the frame.
    let frame = visible_frame(h);
    // SAFETY: plain metric queries.
    let plain = unsafe {
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(h).max(96);
        let m = |i| windows_sys::Win32::UI::HiDpi::GetSystemMetricsForDpi(i, dpi);
        m(SM_CYCAPTION) + m(SM_CYSIZEFRAME) + m(SM_CXPADDEDBORDER)
    };
    if !unsafe { GetMenu(h) }.is_null() {
        // Classic menu bar: handled below.
    } else if r.top - frame.top > plain + 6 {
        r.top = frame.top;
        return r;
    }
    // SAFETY: the structure is ours, with its size filled in.
    unsafe {
        let mut mbi: MENUBARINFO = std::mem::zeroed();
        mbi.cbSize = std::mem::size_of::<MENUBARINFO>() as u32;
        if !GetMenu(h).is_null() && GetMenuBarInfo(h, OBJID_MENU, 0, &mut mbi) != 0 {
            let bar = mbi.rcBar;
            if bar.bottom > bar.top && bar.bottom <= r.top + 2 && bar.top < r.top {
                r.top = bar.top;
            }
        }
    }
    r
}

fn top_level_windows() -> Vec<HWND> {
    unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> windows_sys::core::BOOL {
        let v = &mut *(l as *mut Vec<HWND>);
        v.push(h);
        1
    }
    let mut v: Vec<HWND> = vec![];
    // SAFETY: the callback only runs during the call.
    unsafe { EnumWindows(Some(collect), &mut v as *mut _ as LPARAM) };
    v
}

/// The app windows on screen, topmost first.
fn snapshot(cache: &mut HashMap<u32, String>) -> Vec<GuestWindow> {
    let me = unsafe { GetCurrentProcessId() };
    let mut out = vec![];
    for h in top_level_windows() {
        // SAFETY: plain queries on a window handle (which may vanish; they then fail).
        unsafe {
            if IsWindowVisible(h) == 0 || cloaked(h) {
                continue;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, &mut pid);
            if pid == me {
                continue;
            }
            let class = class_of(h);
            if SHELL_CLASSES.contains(&class.as_str()) {
                continue;
            }
            let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            let owner = GetWindow(h, GW_OWNER);
            let frame = rect(visible_frame(h));
            let minimised = IsIconic(h) != 0;
            if !minimised && (frame.width < 2 || frame.height < 2) {
                continue;
            }
            let kind = if class == "#32768" {
                WindowKind::Popup
            } else if class == "tooltips_class32" || class.contains("ToolTip") {
                WindowKind::Tooltip
            } else if style & WS_CAPTION == WS_CAPTION {
                if owner.is_null() {
                    WindowKind::Normal
                } else {
                    WindowKind::Dialog
                }
            } else if ex & WS_EX_TOOLWINDOW != 0 || style & WS_POPUP != 0 && !owner.is_null() {
                WindowKind::Popup
            } else if ex & WS_EX_APPWINDOW != 0 || style & WS_THICKFRAME != 0 {
                // Apps that draw their own title bar (Store apps, Electron…).
                WindowKind::Normal
            } else {
                WindowKind::Utility
            };
            let state = if minimised {
                WindowState::Minimised
            } else if IsZoomed(h) != 0 {
                WindowState::Maximised
            } else {
                WindowState::Normal
            };
            out.push(GuestWindow {
                id: h as usize as WindowId,
                owner: (!owner.is_null()).then_some(owner as usize as WindowId),
                kind,
                state,
                title: title_of(h),
                app_id: if matches!(kind, WindowKind::Normal | WindowKind::Dialog) { aumid_of(h) } else { String::new() },
                exe: exe_of(pid, cache),
                frame,
                client: rect(content_rect(h)),
            });
        }
    }
    out
}

fn screen() -> Rect {
    // SAFETY: no arguments.
    unsafe { Rect::new(0, 0, GetSystemMetrics(SM_CXSCREEN) as u32, GetSystemMetrics(SM_CYSCREEN) as u32) }
}

/// Hide the taskbar(s) and give apps the whole screen, or put it all back.
fn set_shell_hidden(hide: bool) {
    // SAFETY: finding and showing shell windows; work area calls with our RECTs.
    unsafe {
        for class in ["Shell_TrayWnd", "Shell_SecondaryTrayWnd"] {
            let c = wide(class);
            let mut h = FindWindowExW(null_mut(), null_mut(), c.as_ptr(), null());
            while !h.is_null() {
                let shown = IsWindowVisible(h) != 0;
                if hide && shown {
                    ShowWindow(h, SW_HIDE);
                } else if !hide && !shown {
                    ShowWindow(h, SW_SHOW);
                }
                h = FindWindowExW(null_mut(), h, c.as_ptr(), null());
            }
        }
        let mut saved = SAVED_WORK_AREA.lock().unwrap();
        if hide {
            let mut cur: RECT = std::mem::zeroed();
            SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut cur as *mut RECT as *mut _, 0);
            let s = screen();
            let full = RECT { left: 0, top: 0, right: s.width as i32, bottom: s.height as i32 };
            if cur.right - cur.left != full.right || cur.bottom - cur.top != full.bottom || cur.left != 0 || cur.top != 0 {
                let mut last = WORK_AREA_SET.lock().unwrap();
                if last.is_none_or(|t| t.elapsed() > Duration::from_secs(15)) {
                    *last = Some(std::time::Instant::now());
                    if saved.is_none() {
                        *saved = Some(cur);
                    }
                    let mut f = full;
                    SystemParametersInfoW(SPI_SETWORKAREA, 0, &mut f as *mut RECT as *mut _, SPIF_SENDCHANGE);
                }
            }
        } else {
            *WORK_AREA_SET.lock().unwrap() = None;
            if let Some(mut r) = saved.take() {
                SystemParametersInfoW(SPI_SETWORKAREA, 0, &mut r as *mut RECT as *mut _, SPIF_SENDCHANGE);
            }
        }
    }
}

/// The standard pointers, by resource id, and what the host calls them.
const POINTERS: &[(u16, CursorKind)] = &[
    (32512, CursorKind::Arrow),      // IDC_ARROW
    (32513, CursorKind::Text),       // IDC_IBEAM
    (32514, CursorKind::Wait),       // IDC_WAIT
    (32515, CursorKind::Crosshair),  // IDC_CROSS
    (32516, CursorKind::Arrow),      // IDC_UPARROW
    (32642, CursorKind::ResizeNWSE), // IDC_SIZENWSE
    (32643, CursorKind::ResizeNESW), // IDC_SIZENESW
    (32644, CursorKind::ResizeEW),   // IDC_SIZEWE
    (32645, CursorKind::ResizeNS),   // IDC_SIZENS
    (32646, CursorKind::Move),       // IDC_SIZEALL
    (32648, CursorKind::NotAllowed), // IDC_NO
    (32649, CursorKind::Hand),       // IDC_HAND
    (32650, CursorKind::Progress),   // IDC_APPSTARTING
    (32651, CursorKind::Help),       // IDC_HELP
];

/// The standard pointers' handles (which stay the same when their pictures
/// are swapped), loaded before we blank them.
fn pointer_handles() -> Vec<(HCURSOR, CursorKind)> {
    POINTERS
        .iter()
        // SAFETY: loading shared system cursors by id.
        .map(|(id, k)| (unsafe { LoadCursorW(null_mut(), *id as usize as *const u16) }, *k))
        .filter(|(h, _)| !h.is_null())
        .collect()
}

/// Make Windows' standard pointers invisible (the host shows its own), or
/// put the user's pointers back.
fn blank_pointers(blank: bool) {
    // SAFETY: SetSystemCursor takes ownership of each new (blank) cursor;
    // SPI_SETCURSORS reloads the user's scheme.
    unsafe {
        if !blank {
            SystemParametersInfoW(SPI_SETCURSORS, 0, null_mut(), 0);
            return;
        }
        let and_mask = [0xffu8; 128];
        let xor_mask = [0u8; 128];
        let module = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(null());
        for (id, _) in POINTERS {
            let c = CreateCursor(module, 0, 0, 32, 32, and_mask.as_ptr() as *const _, xor_mask.as_ptr() as *const _);
            if !c.is_null() {
                SetSystemCursor(c, *id as u32);
            }
        }
    }
}

/// A pointer's picture: (hotspot, size, BGRA with straight alpha). Drawn
/// on black and on white, so its transparency (and any colour it inverts)
/// comes out right whichever kind of cursor it is.
fn pointer_image(h: HCURSOR) -> Option<(u16, u16, u16, u16, Vec<u8>)> {
    use windows_sys::Win32::Graphics::Gdi::*;
    const N: i32 = 64;
    // SAFETY: GDI calls on our own DCs and bitmaps, all released below.
    unsafe {
        let mut info: ICONINFO = std::mem::zeroed();
        if GetIconInfo(h, &mut info) == 0 {
            return None;
        }
        let (hx, hy) = (info.xHotspot, info.yHotspot);
        if !info.hbmColor.is_null() {
            DeleteObject(info.hbmColor);
        }
        if !info.hbmMask.is_null() {
            DeleteObject(info.hbmMask);
        }
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        ReleaseDC(null_mut(), screen);
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = N;
        bmi.bmiHeader.biHeight = -N; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        let draw = |fill: u8| -> Option<Vec<u8>> {
            let mut bits: *mut core::ffi::c_void = null_mut();
            let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                return None;
            }
            let old = SelectObject(dc, bmp);
            std::ptr::write_bytes(bits as *mut u8, fill, (N * N * 4) as usize);
            DrawIconEx(dc, 0, 0, h, 0, 0, 0, null_mut(), DI_NORMAL);
            GdiFlush();
            let out = std::slice::from_raw_parts(bits as *const u8, (N * N * 4) as usize).to_vec();
            SelectObject(dc, old);
            DeleteObject(bmp);
            Some(out)
        };
        let on_black = draw(0);
        let on_white = draw(255);
        DeleteDC(dc);
        let (b, w) = (on_black?, on_white?);
        let mut out = vec![0u8; b.len()];
        for i in (0..b.len()).step_by(4) {
            // alpha = 1 - (white - black); colour = black / alpha.
            let diff = (0..3).map(|c| w[i + c] as i32 - b[i + c] as i32).max().unwrap_or(255).clamp(0, 255);
            let a = 255 - diff;
            out[i + 3] = a as u8;
            if a > 0 {
                for c in 0..3 {
                    out[i + c] = ((b[i + c] as i32 * 255) / a).min(255) as u8;
                }
            }
        }
        Some((hx as u16, hy as u16, N as u16, N as u16, out))
    }
}

fn current_handle() -> HCURSOR {
    // SAFETY: the structure is ours, with its size filled in.
    unsafe {
        let mut ci: CURSORINFO = std::mem::zeroed();
        ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) == 0 {
            return null_mut();
        }
        ci.hCursor
    }
}

fn current_pointer(known: &[(HCURSOR, CursorKind)]) -> CursorKind {
    // SAFETY: the structure is ours, with its size filled in.
    unsafe {
        let mut ci: CURSORINFO = std::mem::zeroed();
        ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) == 0 {
            return CursorKind::Arrow;
        }
        if ci.flags & CURSOR_SHOWING == 0 || ci.hCursor.is_null() {
            return CursorKind::Hidden;
        }
        known.iter().find(|(h, _)| *h == ci.hCursor).map(|(_, k)| *k).unwrap_or(CursorKind::Custom)
    }
}

/// At start: undo anything a previous copy left behind (it may have died
/// with the pointer blanked).
pub fn startup_cleanup() {
    blank_pointers(false);
}

/// Turn seamless mode on or off.
pub fn set_mode(on: bool, to_link: Sender<ToLink>) {
    ON.store(on, Ordering::SeqCst);
    RESEND.store(true, Ordering::SeqCst);
    if !on {
        set_shell_hidden(false);
        blank_pointers(false);
        return;
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        // SAFETY: COM for the AppUserModelID lookups on this thread.
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let mut cache = HashMap::new();
        let mut last: Option<(Rect, Option<WindowId>, Vec<WindowGeom>)> = None;
        let mut names: HashMap<WindowId, (String, String, String)> = HashMap::new();
        let mut ticks = 0u32;
        let pointers = pointer_handles();
        blank_pointers(true);
        // Each window's own picture into shared memory, if the host gave us
        // some and its driver is installed; otherwise the host cuts windows
        // out of the screen.
        // Each window's own picture: into shared memory if there's some
        // (with the IVSHMEM driver), else over the fast link.
        let log = |s: String| {
            let _ = to_link.send(ToLink::Send(Message::Log(s)));
        };
        let shm = match crate::shm::open() {
            Ok(shm) => Some(shm),
            Err(crate::shm::NoShm::NoDriver) => None,
            Err(crate::shm::NoShm::Failed(e)) => {
                log(format!("shared memory: {e}"));
                None
            }
        };
        let had_shm = shm.is_some();
        let mut capturer = match crate::capture::Capturer::new(shm) {
            Ok(c) => {
                log(format!("window capture: on, via {}", if had_shm { "shared memory" } else { "the fast link" }));
                Some(c)
            }
            // Shared memory that doesn't work: the link will do.
            Err(e) if had_shm => {
                log(format!("shared memory: {e}"));
                match crate::capture::Capturer::new(None) {
                    Ok(c) => {
                        log("window capture: on, via the fast link".into());
                        Some(c)
                    }
                    Err(e) => {
                        log(format!("window capture: off ({e})"));
                        None
                    }
                }
            }
            Err(e) => {
                log(format!("window capture: off ({e})"));
                None
            }
        };
        let mut wants: Vec<crate::capture::Want> = vec![];
        let mut last_pointer: Option<CursorKind> = None;
        let mut last_shape: usize = 0;
        let mut sub = 0u32;
        while ON.load(Ordering::SeqCst) {
            // The pointer's shape, often (hovering over text should feel instant).
            let p = current_pointer(&pointers);
            // An app's own pointer: send its picture too (once per pointer).
            let handle = current_handle();
            if p == CursorKind::Custom && handle as usize != last_shape {
                last_shape = handle as usize;
                if let Some((hx, hy, w, h, bgra)) = pointer_image(handle) {
                    let _ = to_link.send(ToLink::Send(Message::CursorShape { hotspot_x: hx, hotspot_y: hy, width: w, height: h, bgra }));
                }
            }
            if last_pointer != Some(p) {
                last_pointer = Some(p);
                if to_link.send(ToLink::Send(Message::Cursor(p))).is_err() {
                    break;
                }
            }
            if let Some(c) = &mut capturer {
                for line in c.update(&wants) {
                    let _ = to_link.send(ToLink::Send(Message::Log(line)));
                }
            }
            sub += 1;
            if sub % 3 != 0 {
                std::thread::sleep(Duration::from_millis(16));
                continue;
            }
            if ON.load(Ordering::SeqCst) {
                set_shell_hidden(true);
            }
            ticks += 1;
            if ticks % 50 == 0 {
                cache.clear(); // pids get reused
            }
            if RESEND.swap(false, Ordering::SeqCst) {
                last = None;
                names.clear();
                last_pointer = None;
                last_shape = 0;
            }
            // Stamped as the pass starts: the list is true from about then.
            let time_us = now_us();
            // SAFETY: no arguments.
            let fg = unsafe { GetForegroundWindow() };
            let wins = snapshot(&mut cache);
            let edges = |r: Rect| (r.x, r.y, r.x + r.width as i32, r.y + r.height as i32);
            wants = wins
                .iter()
                .filter(|w| matches!(w.kind, WindowKind::Normal | WindowKind::Dialog) && w.state != WindowState::Minimised)
                .map(|w| crate::capture::Want { id: w.id, frame: edges(w.frame), content: edges(w.client) })
                .collect();
            let mut out = vec![];
            // Names only when new or changed: the link is slow.
            for w in &wins {
                let n = (w.title.clone(), w.app_id.clone(), w.exe.clone());
                if names.get(&w.id) != Some(&n) {
                    out.push(Message::WindowMeta { id: w.id, title: n.0.clone(), app_id: n.1.clone(), exe: n.2.clone() });
                    names.insert(w.id, n);
                }
            }
            names.retain(|id, _| wins.iter().any(|w| w.id == *id));
            let geoms: Vec<WindowGeom> = wins
                .iter()
                .map(|w| WindowGeom { id: w.id, owner: w.owner, kind: w.kind, state: w.state, frame: w.frame, client: w.client })
                .collect();
            let fg = (!fg.is_null()).then_some(fg as usize as WindowId);
            let key = (screen(), fg, geoms);
            if last.as_ref() != Some(&key) {
                out.push(Message::WindowList { time_us, screen: key.0, foreground: key.1, windows: key.2.clone() });
                last = Some(key);
            } else {
                out.push(Message::WindowTick(time_us));
            }
            if out.into_iter().any(|m| to_link.send(ToLink::Send(m)).is_err()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(16));
        }
        if let Some(c) = &mut capturer {
            c.stop_all();
        }
        // Turned off mid-pass (or the link went): put everything back.
        if !ON.load(Ordering::SeqCst) {
            set_shell_hidden(false);
        }
        blank_pointers(false);
        RUNNING.store(false, Ordering::SeqCst);
    });
}

/// Put the desktop back (the agent is exiting).
pub fn restore() {
    if ON.swap(false, Ordering::SeqCst) {
        set_shell_hidden(false);
        blank_pointers(false);
    }
}

fn activate(h: HWND) {
    // SAFETY: window calls; thread input is attached only for the call.
    unsafe {
        if IsIconic(h) != 0 {
            ShowWindow(h, SW_RESTORE);
        }
        let fg = GetForegroundWindow();
        let fg_thread = if fg.is_null() { 0 } else { GetWindowThreadProcessId(fg, null_mut()) };
        let me = GetCurrentThreadId();
        let attached = fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, 1) != 0;
        BringWindowToTop(h);
        SetForegroundWindow(h);
        if attached {
            AttachThreadInput(me, fg_thread, 0);
        }
    }
}

/// Do what the host asked of a window.
pub fn act(id: WindowId, action: WindowAction) {
    let h = id as usize as HWND;
    // SAFETY: window calls on a handle that may be gone (they then fail).
    unsafe {
        if IsWindow(h) == 0 {
            return;
        }
        match action {
            WindowAction::Activate => activate(h),
            WindowAction::Close => {
                PostMessageW(h, WM_CLOSE, 0, 0);
            }
            WindowAction::Minimise => {
                ShowWindow(h, SW_MINIMIZE);
            }
            WindowAction::Maximise => {
                ShowWindow(h, SW_MAXIMIZE);
            }
            WindowAction::Restore => {
                ShowWindow(h, SW_RESTORE);
            }
            WindowAction::Resize { width, height } => {
                // The host sizes the client area; the frame goes around it.
                let s = screen();
                if IsZoomed(h) != 0 && (width < s.width || height < s.height) {
                    ShowWindow(h, SW_RESTORE);
                }
                let mut wr: RECT = std::mem::zeroed();
                GetWindowRect(h, &mut wr);
                let c = content_rect(h);
                let dw = (wr.right - wr.left) - (c.right - c.left);
                let dh = (wr.bottom - wr.top) - (c.bottom - c.top);
                let w = (width as i32 + dw).min(s.width as i32 + dw);
                let ht = (height as i32 + dh).min(s.height as i32 + dh);
                // Keep it on screen: move it back if it would run off.
                let x = wr.left.min(s.width as i32 - w).max(-dw / 2);
                let y = wr.top.min(s.height as i32 - ht).max(0);
                SetWindowPos(h, null_mut(), x, y, w, ht, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            WindowAction::Move { x, y } => {
                SetWindowPos(h, null_mut(), x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
    }
}

/// Physical pixels everywhere, whatever Windows' scaling.
pub fn dpi_aware() {
    // SAFETY: process-wide setting, made once at start.
    unsafe {
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
}
