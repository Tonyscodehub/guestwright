//! TPM 2.0 behind the command/response buffer (CRB) interface, backed by
//! swtpm, the software TPM QEMU and libvirt use.
//!
//! The guest sees locality 0 at TPM_CRB_BASE: control registers, then the
//! command/response buffer at 0x80. When it writes CRB_CTRL_START we pass
//! the command to swtpm and copy the response back before returning, so
//! START always reads 0 afterwards. The TPM's state (keys, NV, the
//! endorsement seed) lives in the VM's folder and survives restarts.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::bus::BusDevice;
use crate::layout::TPM_CRB_BASE;

const LOC_STATE: u64 = 0x00;
const LOC_CTRL: u64 = 0x08;
const LOC_STS: u64 = 0x0c;
const INTF_ID: u64 = 0x30;
const INTF_ID_HI: u64 = 0x34;
const CTRL_EXT: u64 = 0x38;
const CTRL_REQ: u64 = 0x40;
const CTRL_STS: u64 = 0x44;
const CTRL_CANCEL: u64 = 0x48;
const CTRL_START: u64 = 0x4c;
const INT_ENABLE: u64 = 0x50;
const INT_STS: u64 = 0x54;
const CMD_SIZE: u64 = 0x58;
const CMD_LADDR: u64 = 0x5c;
const CMD_HADDR: u64 = 0x60;
const RSP_SIZE: u64 = 0x64;
const RSP_ADDR: u64 = 0x68;
const RSP_ADDR_HI: u64 = 0x6c;
const DATA: u64 = 0x80;
const PAGE: u64 = 0x1000;
const BUF_SIZE: usize = (PAGE - DATA) as usize;

/// CRB, version CRB, 64-byte transfers, CRB supported and selected.
const INTERFACE_ID: u32 = 1 | 1 << 4 | 3 << 11 | 1 << 14 | 1 << 17;
const IBM_VID: u32 = 0x1014;

const TPM_RC_FAILURE: u32 = 0x101;

/// Something that executes TPM 2.0 commands.
pub trait TpmBackend: Send {
    fn execute(&mut self, command: &[u8]) -> Vec<u8>;
}

/// A TPM 2.0 error response with `rc`.
fn error_response(rc: u32) -> Vec<u8> {
    let mut r = vec![0x80, 0x01];
    r.extend_from_slice(&10u32.to_be_bytes());
    r.extend_from_slice(&rc.to_be_bytes());
    r
}

/// Commands run on their own thread, as on a real TPM: START reads 1 while
/// one is in progress and the guest polls it. Running them on the vCPU
/// would stall that CPU for as long as swtpm takes (seconds for key
/// generation), and the rest of the guest with it.
pub struct TpmCrb {
    to_worker: std::sync::mpsc::Sender<Vec<u8>>,
    from_worker: std::sync::mpsc::Receiver<Vec<u8>>,
    busy: bool,
    granted: bool,
    idle: bool,
    int_enable: u32,
    buf: Vec<u8>,
}

impl TpmCrb {
    pub fn new(mut backend: Box<dyn TpmBackend>) -> Self {
        let (to_worker, commands) = std::sync::mpsc::channel::<Vec<u8>>();
        let (responses, from_worker) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("tpm".into())
            .spawn(move || {
                for cmd in commands {
                    let started = Instant::now();
                    let r = backend.execute(&cmd);
                    let took = started.elapsed();
                    if took > Duration::from_millis(500) {
                        let code = u32::from_be_bytes(cmd[6..10].try_into().unwrap_or_default());
                        log::info!("TPM: command {code:#x} took {:.1} s", took.as_secs_f32());
                    }
                    if responses.send(r).is_err() {
                        return;
                    }
                }
            })
            .expect("spawning the TPM thread");
        Self {
            to_worker,
            from_worker,
            busy: false,
            granted: false,
            idle: true,
            int_enable: 0,
            buf: vec![0; BUF_SIZE],
        }
    }

    /// Collect a finished command's response, if there is one.
    fn poll(&mut self) {
        if !self.busy {
            return;
        }
        if let Ok(response) = self.from_worker.try_recv() {
            let n = response.len().min(BUF_SIZE);
            self.buf[..n].copy_from_slice(&response[..n]);
            self.busy = false;
        }
    }

    fn reg(&self, off: u64) -> u32 {
        let data = (TPM_CRB_BASE + DATA) as u32;
        match off {
            // tpmRegValidSts, established, and locality 0 assigned once granted.
            LOC_STATE => 0x81 | if self.granted { 0x2 } else { 0 },
            LOC_STS => self.granted as u32,
            INTF_ID => INTERFACE_ID,
            INTF_ID_HI => IBM_VID,
            CTRL_STS => {
                if self.idle {
                    0x2
                } else {
                    0
                }
            }
            INT_ENABLE => self.int_enable,
            CMD_SIZE | RSP_SIZE => BUF_SIZE as u32,
            CMD_LADDR | RSP_ADDR => data,
            CTRL_START => self.busy as u32,
            CMD_HADDR | RSP_ADDR_HI | CTRL_EXT | CTRL_REQ | CTRL_CANCEL | INT_STS => 0,
            _ => 0,
        }
    }

    fn write_reg(&mut self, off: u64, v: u32) {
        match off {
            LOC_CTRL => {
                if v & 1 != 0 {
                    self.granted = true;
                }
                if v & 2 != 0 {
                    self.granted = false;
                }
            }
            CTRL_REQ => {
                if v & 1 != 0 {
                    self.idle = false; // cmdReady
                }
                if v & 2 != 0 {
                    self.idle = true; // goIdle
                }
            }
            CTRL_START if v & 1 != 0 && !self.busy => self.start(),
            INT_ENABLE => self.int_enable = v,
            _ => {}
        }
    }

    fn start(&mut self) {
        self.idle = false;
        let len = u32::from_be_bytes(self.buf[2..6].try_into().unwrap()) as usize;
        if !(10..=BUF_SIZE).contains(&len) {
            log::warn!("TPM: malformed command of {len} bytes");
            let r = error_response(TPM_RC_FAILURE);
            self.buf[..r.len()].copy_from_slice(&r);
            return;
        }
        if self.to_worker.send(self.buf[..len].to_vec()).is_ok() {
            self.busy = true;
        }
    }
}

impl BusDevice for TpmCrb {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        self.poll();
        if offset >= PAGE {
            // Localities 1–4 aren't implemented.
            data.fill(0xff);
            return;
        }
        if offset >= DATA {
            let o = (offset - DATA) as usize;
            let n = data.len().min(BUF_SIZE.saturating_sub(o));
            data[..n].copy_from_slice(&self.buf[o..o + n]);
            data[n..].fill(0);
            return;
        }
        let base = offset & !3;
        let mut bytes = self.reg(base).to_le_bytes().to_vec();
        bytes.extend_from_slice(&self.reg(base + 4).to_le_bytes());
        let s = (offset - base) as usize;
        let n = data.len().min(8 - s);
        data[..n].copy_from_slice(&bytes[s..s + n]);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if offset >= PAGE {
            return;
        }
        self.poll();
        if offset >= DATA {
            if self.busy {
                return; // the buffer belongs to the TPM until START clears
            }
            let o = (offset - DATA) as usize;
            let n = data.len().min(BUF_SIZE.saturating_sub(o));
            self.buf[o..o + n].copy_from_slice(&data[..n]);
            return;
        }
        if offset & 3 == 0 {
            for (k, chunk) in data.chunks(4).enumerate() {
                let mut v = [0u8; 4];
                v[..chunk.len()].copy_from_slice(chunk);
                self.write_reg(offset + 4 * k as u64, u32::from_le_bytes(v));
            }
        } else if data.len() == 1 {
            // Byte writes into a register (e.g. LOC_CTRL as a byte).
            let shift = (offset & 3) * 8;
            self.write_reg(offset & !3, (data[0] as u32) << shift);
        }
    }
}

/// A swtpm left over from a VMM that didn't shut down cleanly still holds
/// the state folder's lock: stop it, if it really is swtpm for this folder.
fn stop_stale(pid_file: &Path, state_dir: &Path) {
    // The pid file, then any swtpm whose command line names this folder
    // (older builds didn't write a pid file).
    let mut pids: Vec<i32> = std::fs::read_to_string(pid_file)
        .ok()
        .and_then(|p| p.trim().parse().ok())
        .into_iter()
        .collect();
    if let Ok(procs) = std::fs::read_dir("/proc") {
        pids.extend(
            procs
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok()),
        );
    }
    let wanted = format!("dir={}\0", state_dir.display());
    pids.sort_unstable();
    pids.dedup();
    for pid in pids {
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&cmdline);
        let is_swtpm = cmdline
            .split('\0')
            .next()
            .is_some_and(|a| a == "swtpm" || a.ends_with("/swtpm"));
        if is_swtpm && cmdline.contains(&wanted) {
            stop_pid(pid);
        }
    }
}

fn stop_pid(pid: i32) {
    log::info!("TPM: stopping the previous swtpm (pid {pid}) first");
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    // Gone, or a zombie waiting for its parent to notice.
    let alive = || {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
            s.rsplit(')')
                .next()
                .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
        })
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    while alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if alive() {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// swtpm running as our child, talking raw TPM 2.0 commands over a Unix socket.
pub struct Swtpm {
    child: Child,
    stream: UnixStream,
    socket: PathBuf,
    ctrl: PathBuf,
}

impl Swtpm {
    /// Start swtpm with its state in `state_dir` (created if needed).
    pub fn spawn(state_dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(state_dir)?;
        {
            // Its keys (BitLocker's, Windows Hello's): the user's alone.
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700));
        }
        // Sockets beside the state: Ubuntu's AppArmor profile for swtpm lets
        // it use files under $HOME and /tmp, but not $XDG_RUNTIME_DIR. Unix
        // socket paths are limited to 107 bytes, so long folders use /tmp.
        let pid = std::process::id();
        let run = if state_dir.as_os_str().len() < 80 {
            state_dir.to_path_buf()
        } else {
            std::env::temp_dir()
        };
        let socket = run.join(format!("gw-tpm-{pid}.sock"));
        let ctrl = run.join(format!("gw-tpm-{pid}.ctrl"));
        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_file(&ctrl);
        let pid_file = state_dir.join("swtpm.pid");
        stop_stale(&pid_file, state_dir);
        let log_file = state_dir.join("swtpm.log");
        let mut cmd = Command::new("swtpm");
        cmd.arg("socket")
            .arg("--tpm2")
            .arg("--tpmstate")
            .arg(format!("dir={}", state_dir.display()))
            .arg("--server")
            .arg(format!("type=unixio,path={},mode=0600", socket.display()))
            .arg("--ctrl")
            .arg(format!("type=unixio,path={},mode=0600", ctrl.display()))
            // Ready straight away; firmware's own TPM2_Startup then gets
            // TPM_RC_INITIALIZE, which firmware accepts.
            .arg("--flags")
            .arg("not-need-init,startup-clear")
            .arg("--pid")
            .arg(format!("file={}", pid_file.display()))
            .arg("--log")
            .arg(format!("level=1,file={}", log_file.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // If the VMM dies, however it dies, take swtpm with it.
        unsafe {
            cmd.pre_exec(|| {
                // The VMM blocks SIGTERM and friends (it handles them on one
                // thread); children inherit the mask, which would leave
                // swtpm deaf to both signals below. Unblock everything.
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                std::io::Error::new(e.kind(), "swtpm isn't installed (sudo apt install swtpm)")
            } else {
                e
            }
        })?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match UnixStream::connect(&socket) {
                Ok(s) => break s,
                Err(e) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        let mut err = String::new();
                        if let Some(mut s) = child.stderr.take() {
                            let _ = s.read_to_string(&mut err);
                        }
                        // swtpm reports most problems in its log file.
                        let logged = std::fs::read_to_string(&log_file).unwrap_or_default();
                        let tail: Vec<&str> = logged.lines().rev().take(4).collect();
                        let tail: Vec<&str> = tail.into_iter().rev().collect();
                        return Err(std::io::Error::other(format!(
                            "swtpm exited ({status}): {} {}",
                            err.trim(),
                            tail.join(" | ")
                        )));
                    }
                    if Instant::now() > deadline {
                        let _ = child.kill();
                        return Err(std::io::Error::new(
                            e.kind(),
                            format!("swtpm didn't start: {e}"),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        };
        // Key generation can take a few seconds.
        stream.set_read_timeout(Some(Duration::from_secs(120)))?;
        log::info!("TPM 2.0: swtpm, state in {}", state_dir.display());
        Ok(Self {
            child,
            stream,
            socket,
            ctrl,
        })
    }

    fn transact(&mut self, command: &[u8]) -> std::io::Result<Vec<u8>> {
        self.stream.write_all(command)?;
        let mut header = [0u8; 10];
        self.stream.read_exact(&mut header)?;
        let len = u32::from_be_bytes(header[2..6].try_into().unwrap()) as usize;
        if !(10..=BUF_SIZE).contains(&len) {
            return Err(std::io::Error::other(format!("bad response length {len}")));
        }
        let mut response = header.to_vec();
        response.resize(len, 0);
        self.stream.read_exact(&mut response[10..])?;
        Ok(response)
    }
}

impl TpmBackend for Swtpm {
    fn execute(&mut self, command: &[u8]) -> Vec<u8> {
        match self.transact(command) {
            Ok(r) => r,
            Err(e) => {
                log::error!("TPM: swtpm failed: {e}");
                error_response(TPM_RC_FAILURE)
            }
        }
    }
}

impl Drop for Swtpm {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_file(&self.ctrl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo(Vec<Vec<u8>>);
    impl TpmBackend for Echo {
        fn execute(&mut self, command: &[u8]) -> Vec<u8> {
            self.0.push(command.to_vec());
            let mut r = error_response(0);
            r.extend_from_slice(&[0xaa, 0xbb]);
            r[2..6].copy_from_slice(&12u32.to_be_bytes());
            r
        }
    }

    fn wait(t: &mut TpmCrb) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while rd(t, CTRL_START) != 0 {
            assert!(Instant::now() < deadline, "TPM command never finished");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn rd(t: &mut TpmCrb, off: u64) -> u32 {
        let mut b = [0u8; 4];
        t.read(off, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn identifies_as_crb() {
        let mut t = TpmCrb::new(Box::new(Echo(vec![])));
        let id = rd(&mut t, INTF_ID);
        assert_eq!(id & 0xf, 1);
        assert_ne!(id & (1 << 14), 0);
        assert_eq!(rd(&mut t, CMD_LADDR) as u64, TPM_CRB_BASE + DATA);
        assert_eq!(rd(&mut t, CMD_SIZE) as usize, BUF_SIZE);
        let mut q = [0u8; 8];
        t.read(RSP_ADDR, &mut q);
        assert_eq!(u64::from_le_bytes(q), TPM_CRB_BASE + DATA);
    }

    #[test]
    fn locality_and_command_flow() {
        let mut t = TpmCrb::new(Box::new(Echo(vec![])));
        assert_eq!(rd(&mut t, LOC_STS), 0);
        t.write(LOC_CTRL, &1u32.to_le_bytes());
        assert_eq!(rd(&mut t, LOC_STS) & 1, 1);
        assert_ne!(rd(&mut t, LOC_STATE) & 2, 0);
        t.write(CTRL_REQ, &1u32.to_le_bytes());
        assert_eq!(rd(&mut t, CTRL_STS) & 2, 0);
        // TPM2_GetRandom(8).
        let cmd = [0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x7b, 0, 8];
        t.write(DATA, &cmd);
        t.write(CTRL_START, &1u32.to_le_bytes());
        wait(&mut t);
        let mut resp = [0u8; 12];
        t.read(DATA, &mut resp);
        assert_eq!(&resp[10..], &[0xaa, 0xbb]);
        t.write(CTRL_REQ, &2u32.to_le_bytes());
        assert_ne!(rd(&mut t, CTRL_STS) & 2, 0);
    }

    #[test]
    fn malformed_command_fails_cleanly() {
        let mut t = TpmCrb::new(Box::new(Echo(vec![])));
        t.write(DATA, &[0x80, 0x01, 0xff, 0xff, 0xff, 0xff]);
        t.write(CTRL_START, &1u32.to_le_bytes());
        let mut resp = [0u8; 10];
        t.read(DATA, &mut resp);
        assert_eq!(
            u32::from_be_bytes(resp[6..10].try_into().unwrap()),
            TPM_RC_FAILURE
        );
    }

    /// The VMM spawns swtpm with SIGTERM blocked; it must still stop.
    #[test]
    fn swtpm_stops_even_when_parent_blocks_sigterm() {
        if Command::new("swtpm").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let s = std::thread::spawn({
            let d = dir.path().to_path_buf();
            move || unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGTERM);
                libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
                let s = Swtpm::spawn(&d).unwrap();
                let pid = s.child.id();
                drop(s);
                pid
            }
        })
        .join()
        .unwrap();
        assert!(
            !Path::new(&format!("/proc/{s}")).exists(),
            "swtpm still running"
        );
    }

    /// Against a real swtpm, when the host has one.
    #[test]
    fn real_swtpm_get_random() {
        if Command::new("swtpm").arg("--version").output().is_err() {
            eprintln!("swtpm not installed; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut s = Swtpm::spawn(dir.path()).unwrap();
        let r = s.execute(&[0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x7b, 0, 8]);
        assert_eq!(&r[6..10], &[0, 0, 0, 0], "response {r:02x?}");
        assert_eq!(r.len(), 10 + 2 + 8);
        // Firmware's TPM2_Startup(CLEAR) gets TPM_RC_INITIALIZE, which it accepts.
        let r = s.execute(&[0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x44, 0, 0]);
        assert_eq!(&r[6..10], &[0, 0, 1, 0]);
        // A leftover swtpm (its VMM killed without cleanup) is stopped, even
        // without its pid file.
        std::mem::forget(s);
        std::fs::remove_file(dir.path().join("swtpm.pid")).unwrap();
        let s = Swtpm::spawn(dir.path()).unwrap();
        // Restarting on the same state works (the lock is released).
        drop(s);
        let mut s = Swtpm::spawn(dir.path()).unwrap();
        let r = s.execute(&[0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x7b, 0, 8]);
        assert_eq!(&r[6..10], &[0, 0, 0, 0]);
    }
}
