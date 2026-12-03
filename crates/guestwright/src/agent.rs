//! The host end of the guest agent link: framed messages over COM2, and a
//! text clipboard shared with the host desktop.
//!
//! Three threads: one reads what the guest writes to COM2, one feeds our
//! replies into the port's receive FIFO as the guest drains it, and one owns
//! the host clipboard (polled, since nothing tells us when it changes).

use std::collections::VecDeque;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gw_seamless::protocol::{caps, Message, PROTOCOL_VERSION};
use gw_seamless::serial::{self, Decoder};
use gw_seamless::textsync::TextSync;
use gw_vmm::vm::AgentPort;
use gw_vmm::VmControl;

/// Replies waiting for room in the guest's receive FIFO; past this, drop.
const MAX_QUEUED: usize = 8 << 20;

struct Shared {
    out: VecDeque<u8>,
    sync: TextSync,
    connected: bool,
    /// Requests made before the agent was there, sent when it says hello.
    queued: Vec<Message>,
    /// Where the app list goes.
    vm_dir: Option<PathBuf>,
    /// The agent is the Windows one.
    windows: bool,
    /// Control connections (the Manager) to tell about windows, each fed
    /// by a thread of its own so a slow reader never holds anything up.
    watchers: Vec<(mpsc::SyncSender<Vec<u8>>, Option<u64>)>,
    /// What a new watcher needs to catch up: the agent's hello and the
    /// latest window list.
    hello: Option<Message>,
    windows_now: Option<Message>,
    /// The latest `WindowMeta` for each window, for catching up.
    metas: std::collections::HashMap<u64, Message>,
    /// The guest pointer's latest shape and picture, for catching up.
    pointer: Vec<Message>,
    /// The fast (TCP) link's port and token, if there is one…
    fast: Option<(u16, String)>,
    /// …and the connection, once the agent has made it.
    tcp: Option<std::net::TcpStream>,
}

impl Shared {
    /// Tell every watcher; drop the ones that have gone.
    fn notify(&mut self, msg: &Message) {
        let Some(body) = gw_seamless::codec::to_bytes(msg) else { return };
        let frame = gw_core::display::control::encode(gw_core::display::control::EVENT_AGENT, &body);
        // A window's pictures only to watchers of that window (or of all).
        let picture_of = match msg {
            Message::WindowTiles { id, .. } => Some(*id),
            _ => None,
        };
        // A full queue loses this message (the reader is far behind); a
        // closed one means the connection's gone.
        self.watchers.retain(|(w, only)| {
            if picture_of.is_some() && only.is_some() && *only != picture_of {
                return true;
            }
            !matches!(w.try_send(frame.clone()), Err(mpsc::TrySendError::Disconnected(_)))
        });
    }
}

/// The drives to map: the home folder, and the whole filesystem (other
/// drives, the NAS) if that's set up.
fn map_share_messages() -> Vec<Message> {
    let Some(fs) = gw_core::fileshare::load() else { return vec![] };
    log::info!("agent: asking the guest to map {} as {}", fs.share, fs.drive);
    let mut out = vec![Message::MapShare {
        share: fs.share.clone(),
        drive: fs.drive.clone(),
        user: fs.user.clone(),
        password: fs.password.clone(),
    }];
    if let Some(files) = &fs.files_share {
        log::info!("agent: asking the guest to map {files} as {}", fs.files_drive);
        out.push(Message::MapShare { share: files.clone(), drive: fs.files_drive.clone(), user: fs.user, password: fs.password });
    } else if fs.files_ready {
        // Home folder only: take away the other drive if it was mapped (no
        // user means unmap).
        let files = gw_core::fileshare::files_share_name(&fs.user);
        out.push(Message::MapShare { share: files, drive: String::new(), user: String::new(), password: String::new() });
    }
    out
}

/// What the rest of the VMM can ask of the agent.
#[derive(Clone)]
pub struct AgentHandle(Arc<Mutex<Shared>>);

impl AgentHandle {
    /// Start a guest app (queued until the agent is there).
    pub fn launch(&self, id: String, files: Vec<String>) {
        log::info!("agent: launching {id}");
        self.request(Message::LaunchApp { id, files });
    }

    pub fn list_apps(&self) {
        self.request(Message::ListApps);
    }

    /// Have a Windows guest map the home-folder share (if it's set up).
    pub fn map_share(&self) {
        let mut s = self.0.lock().unwrap();
        if s.connected && s.windows {
            s.send(map_share_messages());
        }
    }

    /// A control connection that wants agent events.
    /// `only`: just this window's pictures (other events all the same).
    pub fn watch(&self, mut stream: UnixStream, only: Option<u64>) {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(1024);
        let _ = std::thread::Builder::new().name("agent-watch".into()).spawn(move || {
            for frame in rx {
                if stream.write_all(&frame).is_err() {
                    return;
                }
            }
        });
        let mut s = self.0.lock().unwrap();
        let catch_up: Vec<Message> = s.hello.iter().chain(s.metas.values()).chain(s.windows_now.iter()).chain(s.pointer.iter()).cloned().collect();
        for m in catch_up {
            if let Some(body) = gw_seamless::codec::to_bytes(&m) {
                let _ = tx.try_send(gw_core::display::control::encode(gw_core::display::control::EVENT_AGENT, &body));
            }
        }
        s.watchers.push((tx, only));
    }

    /// A message from the Manager for the agent (queued until it's there).
    pub fn forward(&self, m: Message) {
        match &m {
            Message::SeamlessMode(on) => log::info!("agent: seamless mode {}", if *on { "on" } else { "off" }),
            Message::Window { id, action } => log::debug!("agent: window {id:#x}: {action:?}"),
            _ => {}
        }
        self.request(m);
    }

    fn request(&self, m: Message) {
        let mut s = self.0.lock().unwrap();
        if s.connected {
            s.send(vec![m]);
        } else {
            s.queued.push(m);
        }
    }
}

impl Shared {
    fn send(&mut self, msgs: Vec<Message>) {
        for m in msgs {
            // The fast link when it's up; serial otherwise (and if it fails).
            if let Some(t) = &mut self.tcp {
                match gw_seamless::codec::encode(&m) {
                    Ok(f) if t.write_all(&f).is_ok() => continue,
                    Ok(_) => {
                        log::warn!("agent: the fast link dropped; back to the serial link");
                        self.tcp = None;
                    }
                    Err(_) => continue,
                }
            }
            if let Some(f) = serial::encode(&m) {
                if self.out.len() + f.len() <= MAX_QUEUED {
                    self.out.extend(f);
                }
            }
        }
    }
}

enum ClipCmd {
    Set(String),
}

/// A random token for the fast link (none if the system can't give us
/// randomness: then there's no fast link, rather than a guessable one).
fn token() -> Option<String> {
    let mut b = [0u8; 16];
    let mut got = 0;
    while got < b.len() {
        // SAFETY: getrandom(2) into the rest of our buffer.
        let n = unsafe { libc::getrandom(b[got..].as_mut_ptr().cast(), b.len() - got, 0) };
        if n <= 0 {
            log::warn!("agent: no randomness for the fast link's token; using the serial link only");
            return None;
        }
        got += n as usize;
    }
    Some(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Equal, taking the same time whatever the bytes (for the token).
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Listen for the agent's fast link on the host's loopback (passt hands the
/// guest's connections to its gateway to us there). Only a connection that
/// starts with the token is taken.
fn fast_link(shared: Arc<Mutex<Shared>>, clip: Sender<ClipCmd>) -> Option<(u16, String)> {
    let listener = match std::net::TcpListener::bind(("127.0.0.1", 0)) {
        Ok(l) => l,
        Err(e) => {
            log::warn!("agent: no fast link ({e}); using the serial link only");
            return None;
        }
    };
    let port = listener.local_addr().ok()?.port();
    // The guest may reach this port on this computer (see net::HostGuard).
    gw_vmm::devices::net::FAST_LINK_PORT.store(port, std::sync::atomic::Ordering::Relaxed);
    let tok = token()?;
    let want = format!("GW1 {tok}");
    let _ = std::thread::Builder::new().name("agent-fast".into()).spawn(move || {
        for conn in listener.incoming().flatten() {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
            let mut line = vec![];
            let mut byte = [0u8; 1];
            let mut r = &conn;
            use std::io::Read;
            while line.len() < 80 && r.read_exact(&mut byte).is_ok() && byte[0] != b'\n' {
                line.push(byte[0]);
            }
            if !same(&line, want.as_bytes()) {
                log::warn!("agent: refused a fast-link connection without the right token");
                continue;
            }
            let _ = conn.set_read_timeout(None);
            let _ = conn.set_nodelay(true);
            let Ok(writer) = conn.try_clone() else { continue };
            shared.lock().unwrap().tcp = Some(writer);
            log::info!("agent: fast link up");
            let shared = shared.clone();
            let clip = clip.clone();
            let _ = std::thread::Builder::new().name("agent-fast-rx".into()).spawn(move || {
                let mut dec = gw_seamless::codec::Decoder::new();
                let mut buf = vec![0u8; 65536];
                let mut r = conn;
                loop {
                    let n = match r.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    dec.push(&buf[..n]);
                    while let Ok(Some(msg)) = dec.next_message() {
                        on_message(&shared, &clip, msg);
                    }
                }
                log::info!("agent: fast link closed: the Guest Tools have gone (signed out?)");
                let mut s = shared.lock().unwrap();
                s.tcp = None;
                // Until a new agent says hello, requests wait.
                s.connected = false;
                s.hello = None;
                s.windows_now = None;
                s.metas.clear();
                s.pointer.clear();
                s.notify(&Message::AgentGone);
            });
        }
    });
    log::info!("agent: fast link listening on port {port}");
    Some((port, tok))
}

pub fn spawn(port: AgentPort, control: Arc<VmControl>, vm_dir: Option<PathBuf>, fast: bool) -> AgentHandle {
    // Per VM (Settings ▸ Security), or GUESTWRIGHT_CLIPBOARD=0.
    let clipboard_on = std::env::var("GUESTWRIGHT_CLIPBOARD").map_or(true, |v| v != "0")
        && vm_dir.as_ref().and_then(|d| gw_core::vmdef::VmDef::load(d).ok()).is_none_or(|d| d.share_clipboard);
    let (serial_port, from_guest) = port;
    let shared = Arc::new(Mutex::new(Shared {
        out: VecDeque::new(),
        sync: TextSync::new(),
        connected: false,
        queued: vec![],
        vm_dir,
        windows: false,
        watchers: vec![],
        hello: None,
        windows_now: None,
        metas: std::collections::HashMap::new(),
        pointer: vec![],
        fast: None,
        tcp: None,
    }));
    let handle = AgentHandle(shared.clone());
    let (clip_tx, clip_rx) = mpsc::channel::<ClipCmd>();
    // GUESTWRIGHT_FASTLINK=0 keeps everything on the serial link.
    if fast && std::env::var("GUESTWRIGHT_FASTLINK").map_or(true, |v| v != "0") {
        let f = fast_link(shared.clone(), clip_tx.clone());
        shared.lock().unwrap().fast = f;
    }

    // Guest -> host.
    {
        let shared = shared.clone();
        let clip_tx = clip_tx.clone();
        let _ = std::thread::Builder::new().name("agent-rx".into()).spawn(move || {
            let mut dec = Decoder::new();
            for bytes in from_guest {
                dec.push(&bytes);
                while let Some(msg) = dec.next_message() {
                    on_message(&shared, &clip_tx, msg);
                }
            }
        });
    }

    // Host -> guest: top up the 64-byte receive FIFO as it drains.
    {
        let shared = shared.clone();
        let control = control.clone();
        let _ = std::thread::Builder::new().name("agent-tx".into()).spawn(move || {
            while !control.should_exit() {
                let pending = {
                    let mut s = shared.lock().unwrap();
                    if s.out.is_empty() {
                        None
                    } else {
                        let mut p = serial_port.lock().unwrap();
                        let room = p.fifo_capacity().min(s.out.len());
                        if room > 0 {
                            let chunk: Vec<u8> = s.out.drain(..room).collect();
                            p.enqueue(&chunk);
                        }
                        Some(())
                    }
                };
                std::thread::sleep(Duration::from_millis(if pending.is_some() { 1 } else { 20 }));
            }
        });
    }

    // The host clipboard.
    if clipboard_on {
        let shared = shared.clone();
        let _ = std::thread::Builder::new().name("clipboard".into()).spawn(move || {
            let mut clip = match arboard::Clipboard::new() {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("agent: no access to the host clipboard ({e}); clipboard sharing is off");
                    return;
                }
            };
            log::info!("agent: sharing the clipboard");
            let mut last_seen: Option<String> = None;
            while !control.should_exit() {
                match clip_rx.recv_timeout(Duration::from_millis(400)) {
                    Ok(ClipCmd::Set(text)) => {
                        if let Err(e) = clip.set_text(text.clone()) {
                            log::warn!("agent: setting the host clipboard: {e}");
                        }
                        last_seen = Some(text);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                // Poll the host clipboard.
                let now = clip.get_text().ok();
                if now.is_some() && now != last_seen {
                    last_seen = now.clone();
                    let mut s = shared.lock().unwrap();
                    if s.connected {
                        let msgs = s.sync.local_changed(now);
                        s.send(msgs);
                    }
                }
            }
        });
    }
    handle
}

fn on_message(shared: &Mutex<Shared>, clip: &Sender<ClipCmd>, msg: Message) {
    let mut s = shared.lock().unwrap();
    if let Message::Hello { version, agent_version, os, .. } = &msg {
        log::info!("agent: connected – {agent_version} on {os:?}, protocol {version}");
        s.connected = true;
        let reply = Message::Hello {
            version: PROTOCOL_VERSION,
            os: None,
            capabilities: caps::CLIPBOARD,
            agent_version: format!("Guestwright {}", env!("CARGO_PKG_VERSION")),
        };
        // A new hello is a new agent: any fast link was the old one's.
        s.tcp = None;
        s.send(vec![reply]);
        if let Some((port, token)) = s.fast.clone() {
            s.send(vec![Message::FastLink { port, token }]);
        }
        s.windows = matches!(os, Some(gw_seamless::protocol::GuestOs::Windows));
        s.hello = Some(msg.clone());
        // The Guest Tools only send their app list when it changes: ask if
        // we haven't got one for this VM.
        if s.windows && s.vm_dir.as_ref().is_some_and(|d| gw_core::apps::load_reported(d).is_empty()) {
            s.send(vec![Message::ListApps]);
        }
        s.windows_now = None;
        s.notify(&msg);
        if s.windows {
            s.send(map_share_messages());
        }
        let queued = std::mem::take(&mut s.queued);
        s.send(queued);
        return;
    }
    match msg {
        // Window pictures: straight on to the Manager.
        Message::WindowTiles { .. } => {
            s.notify(&msg);
            return;
        }
        Message::Cursor(_) | Message::CursorShape { .. } => {
            s.notify(&msg);
            let shape = matches!(msg, Message::CursorShape { .. });
            s.pointer.retain(|m| matches!(m, Message::CursorShape { .. }) != shape);
            s.pointer.push(msg);
            return;
        }
        Message::WindowMeta { id, .. } => {
            s.notify(&msg);
            s.metas.insert(id, msg);
            return;
        }
        Message::WindowTick(_) => {
            s.notify(&msg);
            return;
        }
        Message::WindowList { ref windows, .. } => {
            let live: std::collections::HashSet<u64> = windows.iter().map(|w| w.id).collect();
            s.metas.retain(|id, _| live.contains(id));
            s.notify(&msg);
            s.windows_now = Some(msg);
            return;
        }
        Message::Log(text) => {
            // One line, of text: the guest can't forge other log lines.
            let text: String = text.chars().take(2000).map(|c| if c.is_control() { ' ' } else { c }).collect();
            log::info!("agent: {text}");
            return;
        }
        Message::Apps(apps) => {
            log::info!("agent: {} apps reported", apps.len());
            if let Some(dir) = &s.vm_dir {
                let list: Vec<(String, String, Vec<u8>)> =
                    apps.into_iter().map(|a| (a.id, a.name, a.icon_png)).collect();
                if let Err(e) = gw_core::apps::save_reported(dir, &list) {
                    log::warn!("agent: saving the app list: {e}");
                }
            }
            return;
        }
        _ => {}
    }
    let (replies, set) = s.sync.handle(msg);
    s.send(replies);
    if let Some(text) = set {
        let _ = clip.send(ClipCmd::Set(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn shared() -> Arc<Mutex<Shared>> {
        Arc::new(Mutex::new(Shared {
            out: VecDeque::new(),
            sync: TextSync::new(),
            connected: false,
            queued: vec![],
            vm_dir: None,
            windows: false,
            watchers: vec![],
            hello: None,
            windows_now: None,
            metas: std::collections::HashMap::new(),
            pointer: vec![],
            fast: None,
            tcp: None,
        }))
    }

    #[test]
    fn fast_link_needs_the_token() {
        let s = shared();
        let (clip, _rx) = mpsc::channel();
        let (port, token) = fast_link(s.clone(), clip).unwrap();
        let mut bad = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        bad.write_all(b"GW1 nope\n").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(s.lock().unwrap().tcp.is_none());
        let mut good = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        good.write_all(format!("GW1 {token}\n").as_bytes()).unwrap();
        for _ in 0..50 {
            if s.lock().unwrap().tcp.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(s.lock().unwrap().tcp.is_some());
        // What we send now goes over TCP, not serial.
        s.lock().unwrap().send(vec![Message::Ping(7)]);
        assert!(s.lock().unwrap().out.is_empty());
        let mut dec = gw_seamless::codec::Decoder::new();
        let mut buf = [0u8; 256];
        use std::io::Read;
        let n = good.read(&mut buf).unwrap();
        dec.push(&buf[..n]);
        assert_eq!(dec.next_message().unwrap(), Some(Message::Ping(7)));
    }
}
