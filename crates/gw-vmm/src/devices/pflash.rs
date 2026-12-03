//! The UEFI variable store as a CFI flash chip (Intel command set, 8 bits
//! wide), the way QEMU's pflash presents it. OVMF detects it as flash and
//! keeps its variables there, and every change lands in the VM's
//! `uefi-vars.fd`, so boot entries, Secure Boot keys and the like survive a
//! power-off.
//!
//! In read-array mode the file is mapped into the guest read-only, so reads
//! cost nothing and only writes (commands) reach us. For any other mode the
//! mapping is taken away so reads come here too (status, ID, CFI query).

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;

use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::VmFd;

use crate::devices::bus::BusDevice;

const SECTOR: usize = 4096;

const CMD_READ_ARRAY: u8 = 0xff;
const CMD_READ_ARRAY_ALT: u8 = 0x00;
const CMD_PROGRAM: u8 = 0x10;
const CMD_PROGRAM_ALT: u8 = 0x40;
const CMD_ERASE: u8 = 0x20;
const CMD_ERASE_CONFIRM: u8 = 0xd0;
const CMD_CLEAR_STATUS: u8 = 0x50;
const CMD_READ_STATUS: u8 = 0x70;
const CMD_READ_ID: u8 = 0x90;
const CMD_CFI_QUERY: u8 = 0x98;

const STATUS_READY: u8 = 0x80;
const STATUS_ERASE_ERROR: u8 = 0x20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    ReadArray,
    /// Reads give the status register.
    Status,
    ReadId,
    Cfi,
    /// The next write is the byte to program.
    Program,
    /// The next write should confirm the erase.
    EraseConfirm,
}

/// Something that can show or hide the read-only guest mapping.
pub trait Mapper: Send {
    fn map(&mut self, on: bool);
}

pub struct Pflash {
    ptr: *mut u8,
    len: usize,
    mode: Mode,
    status: u8,
    mapper: Option<Box<dyn Mapper>>,
    /// Only take commands from a vCPU in SMM (QEMU's `secure=on`): with
    /// Secure Boot, the guest OS mustn't be able to rewrite the keys.
    secure: bool,
    refused: u64,
    _file: Option<File>,
    /// Bytes programmed and sectors erased, for the log.
    pub writes: u64,
}

// SAFETY: the mapping is only touched through &mut self (behind the bus mutex).
unsafe impl Send for Pflash {}

impl Pflash {
    /// Open `path` (its size is the chip's) and map it shared, so writes go
    /// straight to the file.
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let len = file.metadata()?.len() as usize;
        if len == 0 || !len.is_multiple_of(SECTOR) {
            return Err(std::io::Error::other(
                "the UEFI variable store isn't a whole number of 4 KiB sectors",
            ));
        }
        // SAFETY: a shared mapping of a file we keep open; checked for failure.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            ptr: ptr as *mut u8,
            len,
            mode: Mode::ReadArray,
            status: 0,
            mapper: None,
            secure: false,
            refused: 0,
            _file: Some(file),
            writes: 0,
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The host address of the contents, for the guest mapping.
    pub fn host_addr(&self) -> u64 {
        self.ptr as u64
    }

    pub fn set_secure(&mut self, on: bool) {
        self.secure = on;
    }

    /// May this access touch the chip? (Always, unless it's secure and the
    /// vCPU isn't in SMM.)
    fn allowed(&mut self) -> bool {
        if !self.secure || crate::vcpu::in_smm() {
            return true;
        }
        self.refused += 1;
        if self.refused == 1 {
            log::warn!("UEFI variable store: refused a write from outside SMM");
        }
        false
    }

    pub fn set_mapper(&mut self, m: Box<dyn Mapper>) {
        self.mapper = Some(m);
    }

    fn data(&mut self) -> &mut [u8] {
        // SAFETY: ptr/len describe our live mapping.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    fn set_mode(&mut self, mode: Mode) {
        let was = self.mode == Mode::ReadArray;
        self.mode = mode;
        let now = mode == Mode::ReadArray;
        if was != now {
            if let Some(m) = &mut self.mapper {
                m.map(now);
            }
        }
    }

    fn read_byte(&mut self, off: usize) -> u8 {
        match self.mode {
            Mode::ReadArray => self.data().get(off).copied().unwrap_or(0xff),
            Mode::Status | Mode::Program | Mode::EraseConfirm => self.status,
            // Intel, 28F128J3-alike.
            Mode::ReadId => match off & 0xff {
                0 => 0x89,
                1 => 0x18,
                _ => 0,
            },
            Mode::Cfi => self.cfi(off & 0xff),
        }
    }

    /// The CFI query table, enough for anyone who asks.
    fn cfi(&self, q: usize) -> u8 {
        let sectors = (self.len / SECTOR) as u32 - 1;
        let size_log2 = self.len.next_power_of_two().trailing_zeros() as u8;
        match q {
            0x10 => b'Q',
            0x11 => b'R',
            0x12 => b'Y',
            0x13 => 0x01, // Intel command set
            0x1b => 0x45,
            0x1c => 0x55,
            0x1f => 0x01, // typical byte program: 2^1 µs
            0x21 => 0x01, // typical sector erase: 2^1 ms
            0x27 => size_log2,
            0x28 => 0x00, // 8-bit interface
            0x2c => 0x01, // one erase region
            0x2d => sectors as u8,
            0x2e => (sectors >> 8) as u8,
            0x2f => (SECTOR >> 8) as u8,
            0x30 => (SECTOR >> 16) as u8,
            _ => 0,
        }
    }

    fn write_byte(&mut self, off: usize, v: u8) {
        match self.mode {
            Mode::Program => {
                if let Some(b) = self.data().get_mut(off) {
                    // Programming can only clear bits on real flash, but OVMF
                    // (like QEMU) expects the byte to be stored as given.
                    *b = v;
                    self.writes += 1;
                }
                self.status |= STATUS_READY;
                self.set_mode(Mode::Status);
            }
            Mode::EraseConfirm => match v {
                CMD_ERASE_CONFIRM => {
                    let start = off & !(SECTOR - 1);
                    if start < self.len {
                        self.data()[start..start + SECTOR].fill(0xff);
                        self.writes += 1;
                    } else {
                        self.status |= STATUS_ERASE_ERROR;
                    }
                    self.status |= STATUS_READY;
                    self.set_mode(Mode::Status);
                }
                CMD_READ_ARRAY => self.set_mode(Mode::ReadArray),
                _ => {
                    self.status |= STATUS_ERASE_ERROR | STATUS_READY;
                    self.set_mode(Mode::Status);
                }
            },
            _ => match v {
                CMD_READ_ARRAY | CMD_READ_ARRAY_ALT => self.set_mode(Mode::ReadArray),
                CMD_PROGRAM | CMD_PROGRAM_ALT => self.set_mode(Mode::Program),
                CMD_ERASE => self.set_mode(Mode::EraseConfirm),
                CMD_CLEAR_STATUS => {
                    self.status = 0;
                    self.set_mode(Mode::ReadArray);
                }
                CMD_READ_STATUS => self.set_mode(Mode::Status),
                CMD_READ_ID => self.set_mode(Mode::ReadId),
                CMD_CFI_QUERY => self.set_mode(Mode::Cfi),
                _ => self.set_mode(Mode::ReadArray),
            },
        }
    }

    /// Flush changes to disk now (also done by the kernel in its own time).
    pub fn sync(&self) {
        // SAFETY: ptr/len describe our live mapping.
        unsafe { libc::msync(self.ptr as *mut libc::c_void, self.len, libc::MS_SYNC) };
    }
}

impl Drop for Pflash {
    fn drop(&mut self) {
        self.sync();
        // SAFETY: ptr/len came from mmap in open(). The guest mapping is
        // gone by now (the VM fd is closed before devices are dropped), or
        // the process is exiting.
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
    }
}

impl BusDevice for Pflash {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        // Outside read-array mode reads reach us; from outside SMM on a
        // secure chip they float.
        if self.secure && !crate::vcpu::in_smm() {
            data.fill(0xff);
            return;
        }
        for (i, b) in data.iter_mut().enumerate() {
            *b = self.read_byte(offset as usize + i);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        // An 8-bit chip: wider writes are taken a byte at a time, as the
        // command goes in the low byte.
        if let Some(&v) = data.first() {
            if self.allowed() {
                self.write_byte(offset as usize, v);
            }
        }
    }
}

/// Shows or hides the flash contents in the guest with a KVM memory slot.
pub struct KvmMapper {
    pub vm: Arc<VmFd>,
    /// The slot in each address space (normal, and SMM's if there is one).
    pub slots: Vec<u32>,
    pub gpa: u64,
    pub host: u64,
    pub len: u64,
}

impl KvmMapper {
    pub fn apply(&self, on: bool) -> Result<(), kvm_ioctls::Error> {
        for &slot in &self.slots {
            let region = kvm_userspace_memory_region {
                slot,
                flags: kvm_bindings::KVM_MEM_READONLY,
                guest_phys_addr: self.gpa,
                memory_size: if on { self.len } else { 0 },
                userspace_addr: self.host,
            };
            // SAFETY: the Pflash mapping behind `host` outlives the VM.
            unsafe { self.vm.set_user_memory_region(region) }?;
        }
        Ok(())
    }
}

impl Mapper for KvmMapper {
    fn map(&mut self, on: bool) {
        if let Err(e) = self.apply(on) {
            log::error!(
                "UEFI variable store: {} the guest mapping failed: {e}",
                if on { "restoring" } else { "removing" }
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<bool>>>);
    impl Mapper for Log {
        fn map(&mut self, on: bool) {
            self.0.lock().unwrap().push(on);
        }
    }

    fn flash(len: usize) -> (Pflash, tempfile::TempPath, Log) {
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), vec![0x5a; len]).unwrap();
        let path = f.into_temp_path();
        let mut p = Pflash::open(&path).unwrap();
        let log = Log::default();
        p.set_mapper(Box::new(log.clone()));
        (p, path, log)
    }

    fn rd(p: &mut Pflash, off: u64) -> u8 {
        let mut b = [0];
        p.read(off, &mut b);
        b[0]
    }

    /// OVMF's QemuFlashDetected, step by step.
    #[test]
    fn ovmf_detects_flash() {
        let (mut p, _path, log) = flash(0x4000);
        let original = rd(&mut p, 0x10);
        p.write(0x10, &[CMD_CLEAR_STATUS]);
        assert_eq!(
            rd(&mut p, 0x10),
            original,
            "clear status goes back to reading the array"
        );
        p.write(0x10, &[CMD_READ_STATUS]);
        assert_eq!(
            rd(&mut p, 0x10),
            0x00,
            "a cleared status register reads 0: flash"
        );
        // Then it checks the chip is writable by programming the same byte.
        p.write(0x10, &[CMD_PROGRAM]);
        p.write(0x10, &[original]);
        p.write(0x10, &[CMD_READ_STATUS]);
        assert_eq!(rd(&mut p, 0x10) & 0x10, 0, "no programming error: writable");
        p.write(0x10, &[CMD_READ_ARRAY]);
        assert_eq!(rd(&mut p, 0x10), original);
        assert_eq!(*log.0.lock().unwrap(), vec![false, true]);
    }

    /// OVMF's QemuFlashWrite and QemuFlashEraseBlock, then the bytes on disk.
    #[test]
    fn program_and_erase_reach_the_file() {
        let (mut p, path, log) = flash(0x4000);
        p.write(0x1000, &[CMD_ERASE]);
        p.write(0x1000, &[CMD_ERASE_CONFIRM]);
        assert_eq!(rd(&mut p, 0x1000) & STATUS_READY, STATUS_READY);
        p.write(0x1000, &[CMD_READ_ARRAY]);
        assert_eq!(rd(&mut p, 0x1fff), 0xff);
        assert_eq!(rd(&mut p, 0x2000), 0x5a, "only one sector erased");
        for (i, b) in b"Boot0001".iter().enumerate() {
            p.write(0x1100 + i as u64, &[CMD_PROGRAM]);
            p.write(0x1100 + i as u64, &[*b]);
        }
        p.write(0x1107, &[CMD_READ_ARRAY]);
        let mut got = [0u8; 8];
        p.read(0x1100, &mut got);
        assert_eq!(&got, b"Boot0001");
        assert_eq!(log.0.lock().unwrap().last(), Some(&true));
        drop(p);
        let disk = std::fs::read(&path).unwrap();
        assert_eq!(&disk[0x1100..0x1108], b"Boot0001");
        assert!(disk[0x1000..0x1100].iter().all(|&b| b == 0xff));
    }

    #[test]
    fn id_and_cfi() {
        let (mut p, _path, _) = flash(0x84000);
        p.write(0, &[CMD_READ_ID]);
        assert_eq!((rd(&mut p, 0), rd(&mut p, 1)), (0x89, 0x18));
        p.write(0, &[CMD_CFI_QUERY]);
        assert_eq!(
            [rd(&mut p, 0x10), rd(&mut p, 0x11), rd(&mut p, 0x12)],
            *b"QRY"
        );
        assert_eq!(
            rd(&mut p, 0x2d) as usize + (rd(&mut p, 0x2e) as usize) * 256 + 1,
            0x84
        );
        p.write(0, &[CMD_READ_ARRAY]);
        assert_eq!(rd(&mut p, 0), 0x5a);
    }

    #[test]
    fn a_secure_chip_ignores_the_os() {
        let (mut p, path, log) = flash(0x2000);
        p.set_secure(true);
        // Not in SMM (this test thread never is): nothing changes.
        p.write(0, &[CMD_ERASE]);
        p.write(0, &[CMD_ERASE_CONFIRM]);
        assert!(
            log.0.lock().unwrap().is_empty(),
            "never left read-array mode"
        );
        drop(p);
        assert_eq!(std::fs::read(&path).unwrap()[0], 0x5a);
    }

    #[test]
    fn a_bad_erase_confirm_sets_the_error_bit() {
        let (mut p, _path, _) = flash(0x2000);
        p.write(0, &[CMD_ERASE]);
        p.write(0, &[0x42]);
        assert_eq!(rd(&mut p, 0) & STATUS_ERASE_ERROR, STATUS_ERASE_ERROR);
        assert_eq!(rd(&mut p, 1), STATUS_READY | STATUS_ERASE_ERROR);
        p.write(0, &[CMD_CLEAR_STATUS]);
        assert_eq!(rd(&mut p, 0), 0x5a, "nothing was erased");
    }
}
