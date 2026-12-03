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
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};

use crate::devices::pci::e1000::NetBackend;

/// Frames queued for passt before we start dropping them.
const TX_QUEUE: usize = 1024;
/// The largest frame either side should ever send.
const MAX_FRAME: usize = 65536 + 18;

pub struct Passt {
    tx: SyncSender<Vec<u8>>,
    _child: Child,
    pub dropped: u64,
}

impl Passt {
    /// Start passt. `on_frame` gets each frame from the network;
    /// `on_close` runs once if passt goes away.
    pub fn spawn(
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
        })
    }
}

impl NetBackend for Passt {
    fn send(&mut self, frame: &[u8]) {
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
