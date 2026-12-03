//! The network backend: passt, a user-mode network stack that needs no root
//! and no host set-up. The guest gets DHCP, DNS and NAT'd access to
//! whatever the host can reach.
//!
//! We hand passt one end of a socket pair (`--fd`); frames cross it in
//! QEMU's stream format, each preceded by its length as a big-endian u32.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

use crate::devices::pci::e1000::NetBackend;

/// Frames queued for passt before we start dropping them.
const TX_QUEUE: usize = 1024;
/// The largest frame either side should ever send.
const MAX_FRAME: usize = 65536 + 18;

pub struct Passt {
    tx: SyncSender<Vec<u8>>,
    _child: Child,
    pub dropped: u64,
    guard: Arc<HostGuard>,
}

/// The port the Guest Tools' fast link listens on (set by the VMM's agent
/// code once it's listening): the guest may reach it on this computer.
pub static FAST_LINK_PORT: AtomicU16 = AtomicU16::new(0);

/// What the guest may reach on this computer.
///
/// passt delivers the guest's traffic for its gateway address to this
/// computer's loopback: that's how Windows reaches Guestwright's Samba share
/// and fast link. Unguarded, it also reaches every service here that
/// listens only on localhost, trusting that only local programs can
/// (databases, dev servers, admin pages). So frames to the gateway pass only
/// for Samba (445), the fast link, DNS (53) and ping, unless the VM is set
/// to reach services on this computer. Everything else on the network is
/// untouched.
pub struct HostGuard {
    open: bool,
    gw4: Mutex<Vec<[u8; 4]>>,
    gw6: Mutex<Vec<[u8; 16]>>,
    /// Ports we've said we blocked (once each).
    told: Mutex<Vec<(u8, u16)>>,
}

const SAMBA: u16 = 445;
const DNS: u16 = 53;

impl HostGuard {
    /// `open`: let the guest reach anything on this computer.
    pub fn new(open: bool) -> Self {
        let g = Self { open, gw4: Mutex::new(vec![]), gw6: Mutex::new(vec![]), told: Mutex::new(vec![]) };
        // passt gives the guest this computer's default gateways.
        if let Ok(t) = std::fs::read_to_string("/proc/net/route") {
            g.gw4.lock().unwrap().extend(default_gateways4(&t));
        }
        if let Ok(t) = std::fs::read_to_string("/proc/net/ipv6_route") {
            g.gw6.lock().unwrap().extend(default_gateways6(&t));
        }
        g
    }

    /// Learn the gateway from passt's own replies: DHCP comes from it, and
    /// so do router advertisements.
    pub fn learn(&self, frame: &[u8]) {
        let Some((et, ip)) = l3(frame) else { return };
        match et {
            0x0800 if ip.len() >= 28 && ip[9] == 17 => {
                let ihl = (ip[0] & 0xf) as usize * 4;
                if ip.len() >= ihl + 4 && u16::from_be_bytes([ip[ihl], ip[ihl + 1]]) == 67 {
                    let src: [u8; 4] = ip[12..16].try_into().unwrap();
                    add(&self.gw4, src);
                }
            }
            0x86dd if ip.len() >= 41 && ip[6] == 58 && ip[40] == 134 => {
                let src: [u8; 16] = ip[8..24].try_into().unwrap();
                add(&self.gw6, src);
            }
            _ => {}
        }
    }

    /// May this frame from the guest go?
    pub fn allows(&self, frame: &[u8]) -> bool {
        if self.open {
            return true;
        }
        let Some((et, ip)) = l3(frame) else { return true };
        let (proto, l4) = match et {
            0x0800 => {
                if ip.len() < 20 || !self.gw4.lock().unwrap().iter().any(|g| g[..] == ip[16..20]) {
                    return true;
                }
                // Later fragments carry no ports: none to the gateway.
                if u16::from_be_bytes([ip[6], ip[7]]) & 0x1fff != 0 {
                    return false;
                }
                let ihl = ((ip[0] & 0xf) as usize * 4).max(20);
                (ip[9], ip.get(ihl..).unwrap_or(&[]))
            }
            0x86dd => {
                if ip.len() < 40 || !self.gw6.lock().unwrap().iter().any(|g| g[..] == ip[24..40]) {
                    return true;
                }
                // (Extension headers: not to the gateway.)
                (ip[6], &ip[40..])
            }
            _ => return true,
        };
        let port = || (l4.len() >= 4).then(|| u16::from_be_bytes([l4[2], l4[3]]));
        let ok = match proto {
            1 | 58 => true, // ping
            6 => port().is_some_and(|p| p == SAMBA || p == DNS || (p != 0 && p == FAST_LINK_PORT.load(Ordering::Relaxed))),
            17 => port() == Some(DNS),
            _ => false,
        };
        if !ok {
            let key = (proto, port().unwrap_or(0));
            let mut told = self.told.lock().unwrap();
            if told.len() < 64 && !told.contains(&key) {
                told.push(key);
                log::warn!(
                    "network: blocked the guest reaching {} port {} on this computer (it may reach Samba, DNS and the Guest Tools' link; \
                     turn on \"Reach services on this computer\" in the VM's security settings to allow more)",
                    match proto { 6 => "TCP", 17 => "UDP", _ => "protocol" },
                    key.1
                );
            }
        }
        ok
    }
}

fn add<const N: usize>(list: &Mutex<Vec<[u8; N]>>, a: [u8; N]) {
    let mut l = list.lock().unwrap();
    if !l.contains(&a) && l.len() < 8 {
        l.push(a);
    }
}

/// An Ethernet frame's type and layer-3 bytes (through one VLAN tag).
fn l3(frame: &[u8]) -> Option<(u16, &[u8])> {
    if frame.len() < 14 {
        return None;
    }
    let et = u16::from_be_bytes([frame[12], frame[13]]);
    if et == 0x8100 {
        if frame.len() < 18 {
            return None;
        }
        return Some((u16::from_be_bytes([frame[16], frame[17]]), &frame[18..]));
    }
    Some((et, &frame[14..]))
}

/// Default IPv4 gateways from /proc/net/route.
fn default_gateways4(table: &str) -> Vec<[u8; 4]> {
    table
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 3 || f[1] != "00000000" {
                return None;
            }
            let gw = u32::from_str_radix(f[2], 16).ok().filter(|g| *g != 0)?;
            Some(gw.to_le_bytes())
        })
        .collect()
}

/// Default IPv6 next hops from /proc/net/ipv6_route.
fn default_gateways6(table: &str) -> Vec<[u8; 16]> {
    table
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 5 || f[0] != "00000000000000000000000000000000" || f[1] != "00" {
                return None;
            }
            let hop = f[4];
            if hop.len() != 32 || hop.chars().all(|c| c == '0') {
                return None;
            }
            let mut out = [0u8; 16];
            for (i, b) in out.iter_mut().enumerate() {
                *b = u8::from_str_radix(&hop[i * 2..i * 2 + 2], 16).ok()?;
            }
            Some(out)
        })
        .collect()
}

impl Passt {
    /// Start passt. `on_frame` gets each frame from the network;
    /// `on_close` runs once if passt goes away.
    pub fn spawn(
        guard: Arc<HostGuard>,
        on_frame: impl FnMut(&[u8]) + Send + 'static,
        on_close: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (ours, theirs) = UnixStream::pair()?;
        let fd = theirs.as_raw_fd();
        let mut cmd = Command::new("passt");
        cmd.args([
            "--foreground",
            "--quiet",
            "--stderr",
            "--one-off",
            "--mtu",
            "1500",
            "--fd",
        ])
        .arg(fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                // Let passt inherit its end of the pair.
                let flags = libc::fcntl(fd, libc::F_GETFD);
                libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                // The VMM blocks termination signals; don't pass that on.
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                std::io::Error::new(e.kind(), "passt isn't installed (sudo apt install passt)")
            } else {
                e
            }
        })?;
        drop(theirs);

        let mut reader = ours.try_clone()?;
        let mut writer = ours;
        let (tx, rx) = sync_channel::<Vec<u8>>(TX_QUEUE);
        std::thread::Builder::new()
            .name("net-tx".into())
            .spawn(move || {
                for frame in rx {
                    let mut msg = Vec::with_capacity(frame.len() + 4);
                    msg.extend_from_slice(&(frame.len() as u32).to_be_bytes());
                    msg.extend_from_slice(&frame);
                    if writer.write_all(&msg).is_err() {
                        return;
                    }
                }
            })?;
        let learner = guard.clone();
        std::thread::Builder::new()
            .name("net-rx".into())
            .spawn(move || {
                let mut on_frame = on_frame;
                let mut buf = vec![0u8; MAX_FRAME];
                loop {
                    let mut len = [0u8; 4];
                    if reader.read_exact(&mut len).is_err() {
                        break;
                    }
                    let len = u32::from_be_bytes(len) as usize;
                    if len > MAX_FRAME || reader.read_exact(&mut buf[..len]).is_err() {
                        break;
                    }
                    learner.learn(&buf[..len]);
                    on_frame(&buf[..len]);
                }
                log::warn!("network: passt has gone; the cable is now unplugged");
                on_close();
            })?;
        log::info!("network: passt started (pid {})", child.id());
        Ok(Self {
            tx,
            _child: child,
            dropped: 0,
            guard,
        })
    }
}

impl NetBackend for Passt {
    fn send(&mut self, frame: &[u8]) {
        if !self.guard.allows(frame) {
            return;
        }
        match self.tx.try_send(frame.to_vec()) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => self.dropped += 1,
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// A stable UUID for a VM (SMBIOS), from something unique to it (its
/// folder): a version 4-style UUID built from two FNV-1a hashes.
pub fn uuid_for(key: &str) -> [u8; 16] {
    let fnv = |seed: u64| {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ seed;
        for b in key.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        h.to_be_bytes()
    };
    let mut u = [0u8; 16];
    u[..8].copy_from_slice(&fnv(0));
    u[8..].copy_from_slice(&fnv(0x5eed));
    u[6] = (u[6] & 0x0f) | 0x40;
    u[8] = (u[8] & 0x3f) | 0x80;
    u
}

/// A stable, locally administered MAC address for a VM, from something
/// unique to it (its folder).
pub fn mac_for(key: &str) -> [u8; 6] {
    // FNV-1a.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    let b = h.to_le_bytes();
    // 52:54:00 is what QEMU guests have; Windows and Linux treat it as an
    // ordinary card.
    [0x52, 0x54, 0x00, b[0], b[1], b[2]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn macs_are_stable_and_distinct() {
        assert_eq!(mac_for("/vms/a"), mac_for("/vms/a"));
        assert_ne!(mac_for("/vms/a"), mac_for("/vms/b"));
        assert_eq!(mac_for("x")[..3], [0x52, 0x54, 0x00]);
    }

    /// With passt installed: ask it for the gateway's MAC address over ARP.
    #[test]
    fn passt_answers_arp() {
        if !gw_core::hostcheck::which("passt") {
            eprintln!("passt not installed; skipping");
            return;
        }
        let (tx, rx) = channel();
        let mut p = match Passt::spawn(
            Arc::new(HostGuard::new(true)),
            move |f| {
                let _ = tx.send(f.to_vec());
            },
            || {},
        ) {
            Ok(p) => p,
            Err(e) => panic!("starting passt: {e}"),
        };
        // passt only learns our address from what we send, so send a
        // gratuitous ARP first, then ask who has the gateway. passt answers
        // ARP for any address but its own guest's.
        let mac = [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc];
        let arp = |target: [u8; 4]| {
            let mut f = vec![0xff; 6];
            f.extend_from_slice(&mac);
            f.extend_from_slice(&[0x08, 0x06, 0, 1, 0x08, 0, 6, 4, 0, 1]);
            f.extend_from_slice(&mac);
            f.extend_from_slice(&[0, 0, 0, 0]);
            f.extend_from_slice(&[0; 6]);
            f.extend_from_slice(&target);
            f.resize(60, 0);
            f
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut answered = false;
        while std::time::Instant::now() < deadline && !answered {
            p.send(&arp([10, 0, 2, 2]));
            if let Ok(f) = rx.recv_timeout(Duration::from_millis(500)) {
                answered = f.len() >= 42 && f[12..14] == [0x08, 0x06] && f[20..22] == [0, 2];
            }
        }
        assert!(answered, "no ARP reply from passt");
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    const GW: [u8; 4] = [192, 168, 1, 1];

    /// An Ethernet frame with an IPv4 packet to `dst`.
    fn v4(dst: [u8; 4], proto: u8, port: u16, frag: u16) -> Vec<u8> {
        let mut f = vec![0u8; 14];
        f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let mut ip = vec![0u8; 20];
        ip[0] = 0x45;
        ip[6..8].copy_from_slice(&frag.to_be_bytes());
        ip[9] = proto;
        ip[12..16].copy_from_slice(&[10, 0, 2, 15]);
        ip[16..20].copy_from_slice(&dst);
        f.extend(ip);
        let mut l4 = vec![0u8; 20];
        l4[0..2].copy_from_slice(&50000u16.to_be_bytes());
        l4[2..4].copy_from_slice(&port.to_be_bytes());
        f.extend(l4);
        f
    }

    fn guard(open: bool) -> HostGuard {
        let g = HostGuard { open, gw4: Mutex::new(vec![GW]), gw6: Mutex::new(vec![]), told: Mutex::new(vec![]) };
        g
    }

    #[test]
    fn only_what_guestwright_needs_reaches_this_computer() {
        let g = guard(false);
        FAST_LINK_PORT.store(41234, Ordering::Relaxed);
        // Samba, DNS, the fast link, ping: through.
        assert!(g.allows(&v4(GW, 6, 445, 0)));
        assert!(g.allows(&v4(GW, 17, 53, 0)));
        assert!(g.allows(&v4(GW, 6, 53, 0)));
        assert!(g.allows(&v4(GW, 6, 41234, 0)));
        assert!(g.allows(&v4(GW, 1, 0, 0)));
        // Anything else on this computer: blocked (an Ollama, a database…).
        assert!(!g.allows(&v4(GW, 6, 11434, 0)));
        assert!(!g.allows(&v4(GW, 6, 5432, 0)));
        assert!(!g.allows(&v4(GW, 17, 631, 0)));
        // A later fragment to this computer carries no port: blocked.
        assert!(!g.allows(&v4(GW, 6, 445, 0x0010)));
        // The rest of the network and the internet: untouched.
        assert!(g.allows(&v4([1, 1, 1, 1], 6, 443, 0)));
        assert!(g.allows(&v4([192, 168, 1, 20], 6, 5432, 0)));
        // Opened up: everything.
        assert!(guard(true).allows(&v4(GW, 6, 11434, 0)));
        // Odd frames don't panic.
        assert!(g.allows(&[0u8; 5]));
        assert!(g.allows(&v4(GW, 6, 445, 0)[..20]));
    }

    #[test]
    fn learns_the_gateway_from_passt() {
        let g = HostGuard { open: false, gw4: Mutex::new(vec![]), gw6: Mutex::new(vec![]), told: Mutex::new(vec![]) };
        // A DHCP reply from 10.0.2.2 (UDP from port 67).
        let mut dhcp = v4([10, 0, 2, 15], 17, 68, 0);
        dhcp[14 + 12..14 + 16].copy_from_slice(&[10, 0, 2, 2]);
        dhcp[34..36].copy_from_slice(&67u16.to_be_bytes());
        g.learn(&dhcp);
        assert!(!g.allows(&v4([10, 0, 2, 2], 6, 8080, 0)));
    }

    #[test]
    fn default_routes_from_proc() {
        let route = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                     wlp0s20f3\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
                     wlp0s20f3\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(default_gateways4(route), vec![[192, 168, 1, 1]]);
        let route6 = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00450003 wlp0s20f3\n\
                      fe800000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 wlp0s20f3\n";
        let mut fe80 = [0u8; 16];
        fe80[0] = 0xfe;
        fe80[1] = 0x80;
        fe80[15] = 1;
        assert_eq!(default_gateways6(route6), vec![fe80]);
    }
}
