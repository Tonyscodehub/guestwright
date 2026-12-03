//! The Windows side: installer, clipboard window, and the COM2 link.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use gw_seamless::formats::{crlf_to_lf, lf_to_crlf};
use gw_seamless::protocol::{caps, GuestOs, Message, PROTOCOL_VERSION};
use gw_seamless::serial::{self, Decoder};
use gw_seamless::textsync::TextSync;

use windows_sys::Win32::Devices::Communication::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const APP: &str = "Guestwright Tools";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "Guestwright Agent";
const WM_SET_CLIPBOARD: u32 = WM_APP + 1;
/// Sent by the installer to a running (older) copy: exit so the new one can start.
const WM_AGENT_QUIT: u32 = WM_APP + 2;
const WINDOW_CLASS: &str = "GuestwrightAgentWindow";

/// Stop every running copy of the agent (but not this process), waiting
/// until each has really exited so its program file can be replaced.
fn stop_running_agent() {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::System::Threading::*;
    let me = unsafe { GetCurrentProcessId() };
    // Ask politely first: the window's owner exits on WM_AGENT_QUIT.
    let class = wide(WINDOW_CLASS);
    // SAFETY: finding our own message-only window and posting to it.
    unsafe {
        let h = FindWindowExW(HWND_MESSAGE, null_mut(), class.as_ptr(), null());
        if !h.is_null() {
            PostMessageW(h, WM_AGENT_QUIT, 0, 0);
        }
    }
    // Then every process running an agent from the install folder (or any
    // gw-agent.exe), quit or not: wait for it, and end it if it lingers.
    let dir = install_dir().to_string_lossy().to_lowercase();
    // SAFETY: a process snapshot, walked and closed; handles closed below.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            let pid = e.th32ProcessID;
            let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
            if pid != me && name.starts_with("gw-agent") {
                let p = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if !p.is_null() {
                    let mut buf = [0u16; 1024];
                    let mut n = buf.len() as u32;
                    let path = if QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut n) != 0 {
                        String::from_utf16_lossy(&buf[..n as usize]).to_lowercase()
                    } else {
                        String::new()
                    };
                    if path.is_empty() || path.starts_with(&dir) {
                        if WaitForSingleObject(p, 3000) != WAIT_OBJECT_0 {
                            TerminateProcess(p, 0);
                            WaitForSingleObject(p, 3000);
                        }
                    }
                    CloseHandle(p);
                }
            }
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    // Let Windows let go of the program file.
    std::thread::sleep(Duration::from_millis(300));
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn message_box(text: &str, flags: u32) -> i32 {
    let (t, c) = (wide(text), wide(APP));
    // SAFETY: valid, NUL-terminated wide strings.
    unsafe { MessageBoxW(null_mut(), t.as_ptr(), c.as_ptr(), flags) }
}

fn install_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\"));
    base.join("Guestwright")
}

fn installed_exe() -> PathBuf {
    install_dir().join("gw-agent.exe")
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn set_run_key(exe: Option<&Path>) -> bool {
    let key = wide(RUN_KEY);
    let name = wide(RUN_VALUE);
    let mut hkey: HKEY = null_mut();
    // SAFETY: plain registry calls with valid buffers.
    unsafe {
        if RegCreateKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, null(), 0, KEY_SET_VALUE, null(), &mut hkey, null_mut())
            != ERROR_SUCCESS
        {
            return false;
        }
        let ok = match exe {
            Some(p) => {
                let v = wide(&format!("\"{}\"", p.display()));
                RegSetValueExW(hkey, name.as_ptr(), 0, REG_SZ, v.as_ptr() as *const u8, (v.len() * 2) as u32)
                    == ERROR_SUCCESS
            }
            None => {
                RegDeleteValueW(hkey, name.as_ptr());
                true
            }
        };
        RegCloseKey(hkey);
        ok
    }
}

fn install() {
    let ask = "Install Guestwright Tools?\n\nThey share the clipboard between Windows and your Linux desktop, \
               and start automatically when you sign in.";
    if message_box(ask, MB_YESNO | MB_ICONQUESTION) != IDYES {
        return;
    }
    let me = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            message_box(&format!("Couldn't find this program: {e}"), MB_ICONERROR);
            return;
        }
    };
    let dest = installed_exe();
    let _ = std::fs::create_dir_all(install_dir());
    // Stop any copy that's running first: Windows won't replace a program
    // file while it runs.
    stop_running_agent();
    let mut result = Err(std::io::Error::other("not tried"));
    for _ in 0..10 {
        let _ = std::fs::remove_file(dest.with_extension("old"));
        let _ = std::fs::rename(&dest, dest.with_extension("old"));
        result = std::fs::copy(&me, &dest).map(|_| ());
        if result.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    // Last resort: install under a new name beside it.
    let dest = match result {
        Ok(()) => dest,
        Err(e) => {
            let alt = install_dir().join(format!("gw-agent-{}.exe", env!("CARGO_PKG_VERSION")));
            if std::fs::copy(&me, &alt).is_err() {
                message_box(
                    &format!("Couldn't copy to {}: {e}\n\nRestart Windows and run this installer again.", dest.display()),
                    MB_ICONERROR,
                );
                return;
            }
            alt
        }
    };
    if !set_run_key(Some(&dest)) {
        message_box("Couldn't register Guestwright Tools to start at sign-in.", MB_ICONWARNING);
    }
    let _ = std::process::Command::new(&dest).spawn();
    message_box("Guestwright Tools are installed and running.", MB_ICONINFORMATION);
}

fn uninstall() {
    set_run_key(None);
    message_box(
        "Guestwright Tools won't start at sign-in any more. Sign out to stop the running copy, \
         then delete %LOCALAPPDATA%\\Guestwright.",
        MB_ICONINFORMATION,
    );
}

pub fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--uninstall") {
        uninstall();
        return;
    }
    let me = std::env::current_exe().unwrap_or_default();
    if args.iter().any(|a| a == "--install") || !same_file(&me, &installed_exe()) {
        install();
        return;
    }
    run();
}

// ---- The running agent ---------------------------------------------------

pub(crate) enum ToLink {
    /// The Windows clipboard changed; its text, if any.
    Clipboard(Option<String>),
    /// Send this to the host.
    Send(Message),
}

/// Work that needs COM and may take a while (listing apps, with icons, takes
/// a second or two): on a thread of its own, answering through the link.
/// Where we note what app list the host last got.
fn apps_sent_file() -> PathBuf {
    install_dir().join("apps-sent.txt")
}

fn apps_fingerprint(list: &[gw_seamless::protocol::AppInfo]) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for a in list {
        a.id.hash(&mut h);
        a.name.hash(&mut h);
        a.icon_png.hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

/// `force`: the host asked. Otherwise (at connect) only send the list if it
/// changed since the host last got it: with icons it's hundreds of KB, and
/// the serial link takes most of a minute over that, slowing Windows.
fn spawn_apps(to_link: Sender<ToLink>, launch: Option<(String, Vec<String>)>, force: bool) {
    std::thread::spawn(move || match launch {
        None => {
            let list = crate::apps::list();
            let print = apps_fingerprint(&list);
            if !force && std::fs::read_to_string(apps_sent_file()).is_ok_and(|p| p.trim() == print) {
                let _ = to_link.send(ToLink::Send(Message::Log(format!("{} Start apps, unchanged", list.len()))));
                return;
            }
            let _ = to_link.send(ToLink::Send(Message::Log(format!("{} Start apps listed", list.len()))));
            let _ = to_link.send(ToLink::Send(Message::Apps(list)));
            let _ = std::fs::write(apps_sent_file(), print);
        }
        Some((id, files)) => {
            // SAFETY: COM for ShellExecute on this short-lived thread.
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                );
            }
            if let Err(e) = crate::apps::launch(&id, &files) {
                let _ = to_link.send(ToLink::Send(Message::Log(e)));
            }
        }
    });
}

static WINDOW: OnceLock<usize> = OnceLock::new();
static PENDING_SET: Mutex<Option<String>> = Mutex::new(None);

fn run() {
    // One copy per session.
    let name = wide("Local\\GuestwrightAgent");
    // SAFETY: creating a named mutex; the handle lives as long as the process.
    unsafe {
        CreateMutexW(null(), 0, name.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }
    }
    crate::seamless::dpi_aware();
    crate::seamless::startup_cleanup();
    let (tx, rx) = mpsc::channel::<ToLink>();
    let to_link = tx.clone();
    std::thread::spawn(move || link(rx, to_link));
    clipboard_window(tx);
    crate::seamless::restore();
}

/// Read the Windows clipboard's text.
fn read_clipboard() -> Option<String> {
    // SAFETY: standard clipboard sequence; the handle is only used while open.
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT as u32) == 0 {
            return None;
        }
        for _ in 0..10 {
            if OpenClipboard(null_mut()) != 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let h = GetClipboardData(CF_UNICODETEXT as u32);
        let mut out = None;
        if !h.is_null() {
            let p = GlobalLock(h) as *const u16;
            if !p.is_null() {
                let max = GlobalSize(h) / 2;
                let mut n = 0;
                while n < max && *p.add(n) != 0 {
                    n += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                GlobalUnlock(h);
            }
        }
        CloseClipboard();
        out.map(|t| crlf_to_lf(&t))
    }
}

fn write_clipboard(hwnd: HWND, text: &str) {
    let w: Vec<u16> = lf_to_crlf(text).encode_utf16().chain(Some(0)).collect();
    // SAFETY: the global block is filled before ownership passes to the clipboard.
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        if h.is_null() {
            return;
        }
        let p = GlobalLock(h) as *mut u16;
        if p.is_null() {
            GlobalFree(h);
            return;
        }
        std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
        GlobalUnlock(h);
        for _ in 0..10 {
            if OpenClipboard(hwnd) != 0 {
                EmptyClipboard();
                if SetClipboardData(CF_UNICODETEXT as u32, h).is_null() {
                    GlobalFree(h);
                }
                CloseClipboard();
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        GlobalFree(h);
    }
}

static TO_LINK: OnceLock<Mutex<Sender<ToLink>>> = OnceLock::new();

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            if let Some(tx) = TO_LINK.get() {
                let _ = tx.lock().unwrap().send(ToLink::Clipboard(read_clipboard()));
            }
            0
        }
        WM_AGENT_QUIT => {
            // The installer is replacing us.
            crate::seamless::restore();
            std::process::exit(0);
        }
        WM_SET_CLIPBOARD => {
            if let Some(text) = PENDING_SET.lock().unwrap().take() {
                write_clipboard(hwnd, &text);
            }
            0
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn clipboard_window(tx: Sender<ToLink>) {
    let _ = TO_LINK.set(Mutex::new(tx));
    let class = wide(WINDOW_CLASS);
    // SAFETY: registering a class and creating a message-only window, then
    // the usual message loop.
    unsafe {
        let inst = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: inst,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            inst,
            null(),
        );
        if hwnd.is_null() {
            return;
        }
        let _ = WINDOW.set(hwnd as usize);
        AddClipboardFormatListener(hwnd);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Ask the window thread to put `text` on the clipboard.
fn set_clipboard(text: String) {
    *PENDING_SET.lock().unwrap() = Some(text);
    if let Some(&h) = WINDOW.get() {
        // SAFETY: posting to our own window.
        unsafe { PostMessageW(h as HWND, WM_SET_CLIPBOARD, 0, 0) };
    }
}

struct Port(HANDLE);

impl Port {
    fn open(name: &str) -> Option<Self> {
        let path = wide(&format!("\\\\.\\{name}"));
        // SAFETY: opening a COM port; checked for failure.
        unsafe {
            let h = CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            );
            if h == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut dcb: DCB = std::mem::zeroed();
            dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
            if GetCommState(h, &mut dcb) != 0 {
                dcb.BaudRate = 115_200;
                dcb.ByteSize = 8;
                dcb.Parity = NOPARITY;
                dcb.StopBits = ONESTOPBIT;
                // fBinary only; no flow control.
                dcb._bitfield = 1;
                SetCommState(h, &dcb);
            }
            // Reads return whatever has arrived, or after 50 ms.
            let t = COMMTIMEOUTS {
                ReadIntervalTimeout: u32::MAX,
                ReadTotalTimeoutMultiplier: u32::MAX,
                ReadTotalTimeoutConstant: 10,
                WriteTotalTimeoutMultiplier: 0,
                WriteTotalTimeoutConstant: 2000,
            };
            SetCommTimeouts(h, &t);
            Some(Self(h))
        }
    }

    fn read(&self, buf: &mut [u8]) -> Option<usize> {
        let mut n = 0u32;
        // SAFETY: buf is valid for its length.
        let ok = unsafe { ReadFile(self.0, buf.as_mut_ptr(), buf.len() as u32, &mut n, null_mut()) };
        (ok != 0).then_some(n as usize)
    }

    fn write(&self, data: &[u8]) -> bool {
        let mut done = 0;
        while done < data.len() {
            let mut n = 0u32;
            // SAFETY: the slice is valid for its length.
            let ok = unsafe {
                WriteFile(self.0, data[done..].as_ptr(), (data.len() - done) as u32, &mut n, null_mut())
            };
            if ok == 0 || n == 0 {
                return false;
            }
            done += n as usize;
        }
        true
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        // SAFETY: our handle.
        unsafe { CloseHandle(self.0) };
    }
}

fn hello() -> Message {
    Message::Hello {
        version: PROTOCOL_VERSION,
        os: Some(GuestOs::Windows),
        capabilities: caps::CLIPBOARD,
        agent_version: format!("Guestwright Tools {}", env!("CARGO_PKG_VERSION")),
    }
}

/// The fast (TCP) link to the host, once connected: used for everything we send.
static FAST: Mutex<Option<std::net::TcpStream>> = Mutex::new(None);
/// The fast link dropped: say hello again, so the host sets up a new one.
static REHELLO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Send over the fast link only (window pictures: far too big for serial).
pub(crate) fn fast_send(m: &Message) -> bool {
    let mut fast = FAST.lock().unwrap();
    let Some(t) = fast.as_mut() else { return false };
    use std::io::Write;
    match gw_seamless::codec::encode(m) {
        Ok(f) if t.write_all(&f).is_ok() => true,
        Ok(_) => {
            *fast = None;
            false
        }
        Err(_) => false,
    }
}

/// Send a message: over the fast link if it's up, else the serial port.
fn send_out(port: &Port, m: &Message) -> bool {
    {
        let mut fast = FAST.lock().unwrap();
        if let Some(t) = fast.as_mut() {
            use std::io::Write;
            if let Ok(f) = gw_seamless::codec::encode(m) {
                if t.write_all(&f).is_ok() {
                    return true;
                }
            }
            *fast = None;
        }
    }
    port.write(&serial::encode(m).unwrap_or_default())
}

/// Connect the fast link and pass what arrives on it to `incoming`.
fn connect_fast(port: u16, token: String, incoming: Sender<Message>, to_link: Sender<ToLink>) {
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let log = |s: String| {
            let _ = to_link.send(ToLink::Send(Message::Log(s)));
        };
        let Some(gw) = crate::share::gateway() else {
            log("fast link: no network yet; staying on the serial link".into());
            return;
        };
        let addr = match format!("{gw}:{port}").parse::<std::net::SocketAddr>() {
            Ok(a) => a,
            Err(_) => return,
        };
        let mut conn = None;
        for _ in 0..5 {
            match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
                Ok(c) => {
                    conn = Some(c);
                    break;
                }
                Err(_) => std::thread::sleep(Duration::from_secs(2)),
            }
        }
        let Some(mut c) = conn else {
            log(format!("fast link: couldn't reach {addr}; staying on the serial link"));
            return;
        };
        let _ = c.set_nodelay(true);
        if c.write_all(format!("GW1 {token}\n").as_bytes()).is_err() {
            return;
        }
        let Ok(writer) = c.try_clone() else { return };
        *FAST.lock().unwrap() = Some(writer);
        log(format!("fast link up ({addr})"));
        let mut dec = gw_seamless::codec::Decoder::new();
        let mut buf = vec![0u8; 65536];
        loop {
            let n = match c.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            dec.push(&buf[..n]);
            while let Ok(Some(m)) = dec.next_message() {
                if incoming.send(m).is_err() {
                    return;
                }
            }
        }
        *FAST.lock().unwrap() = None;
        REHELLO.store(true, std::sync::atomic::Ordering::SeqCst);
    });
}

/// The COM2 link: hello, then clipboard messages both ways. Reconnects if
/// the port goes away.
fn link(rx: Receiver<ToLink>, to_link: Sender<ToLink>) {
    let port_name = std::env::var("GUESTWRIGHT_PORT").unwrap_or_else(|_| "COM2".into());
    loop {
        let Some(port) = Port::open(&port_name) else {
            std::thread::sleep(Duration::from_secs(3));
            continue;
        };
        let mut sync = TextSync::new();
        let mut dec = Decoder::new();
        let mut connected = false;
        *FAST.lock().unwrap() = None;
        let (fast_tx, fast_rx) = mpsc::channel::<Message>();
        let mut last_hello = Instant::now() - Duration::from_secs(60);
        let mut buf = [0u8; 4096];
        loop {
            if REHELLO.swap(false, std::sync::atomic::Ordering::SeqCst) {
                connected = false;
            }
            if !connected && last_hello.elapsed() > Duration::from_secs(3) {
                if !port.write(&serial::encode(&hello()).unwrap_or_default()) {
                    break;
                }
                last_hello = Instant::now();
            }
            let Some(n) = port.read(&mut buf) else { break };
            dec.push(&buf[..n]);
            let mut incoming = vec![];
            while let Some(msg) = dec.next_message() {
                incoming.push(msg);
            }
            incoming.extend(fast_rx.try_iter());
            for msg in incoming {
                match &msg {
                    Message::FastLink { port: p, token } => {
                        connect_fast(*p, token.clone(), fast_tx.clone(), to_link.clone());
                        continue;
                    }
                    Message::ListApps => {
                        spawn_apps(to_link.clone(), None, true);
                        continue;
                    }
                    Message::LaunchApp { id, files } => {
                        spawn_apps(to_link.clone(), Some((id.clone(), files.clone())), false);
                        continue;
                    }
                    Message::SeamlessMode(on) => {
                        crate::seamless::set_mode(*on, to_link.clone());
                        continue;
                    }
                    Message::Window { id, action } => {
                        crate::seamless::act(*id, *action);
                        continue;
                    }
                    Message::WindowRefresh { id } => {
                        crate::capture::request_refresh(*id);
                        continue;
                    }
                    Message::MapShare { share, drive, user, password } => {
                        let (share, drive, user, password) = (share.clone(), drive.clone(), user.clone(), password.clone());
                        let to_link = to_link.clone();
                        std::thread::spawn(move || {
                            let msg = crate::share::map(&share, &drive, &user, &password);
                            let _ = to_link.send(ToLink::Send(Message::Log(msg)));
                        });
                        continue;
                    }
                    _ => {}
                }
                if let Message::Hello { .. } = msg {
                    if !connected {
                        connected = true;
                        // Tell the host what apps there are (if that changed).
                        spawn_apps(to_link.clone(), None, false);
                        // Offer whatever's on the clipboard now.
                        let out = sync.local_changed(read_clipboard());
                        for m in out {
                            send_out(&port, &m);
                        }
                    }
                    continue;
                }
                let (replies, set) = sync.handle(msg);
                for m in replies {
                    send_out(&port, &m);
                }
                if let Some(text) = set {
                    set_clipboard(text);
                }
            }
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    ToLink::Clipboard(text) if connected => {
                        for m in sync.local_changed(text) {
                            send_out(&port, &m);
                        }
                    }
                    ToLink::Clipboard(_) => {}
                    ToLink::Send(m) => {
                        send_out(&port, &m);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}
