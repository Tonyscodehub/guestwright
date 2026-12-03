//! Shared memory between guest and host: an IVSHMEM "plain" device, as QEMU
//! has (PCI 1af4:1110, RAM controller), so Red Hat's signed Windows IVSHMEM
//! driver (from virtio-win) drives it.
//!
//! BAR0 is the 256-byte register block (interrupt mask and status, the
//! peer's position, a doorbell: all unused without a server), BAR2 the
//! memory, backed by a file the Manager maps too and put straight into the
//! guest with a KVM memory slot that follows the BAR.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::VmFd;

use super::pci::{ConfigSpace, PciDevice};

const REG_BAR_SIZE: u32 = 0x100;

/// The shared memory: a mapping of a file.
pub struct SharedMem {
    ptr: *mut u8,
    len: usize,
    _file: File,
}

// SAFETY: plain memory, shared with the guest and the Manager by design.
unsafe impl Send for SharedMem {}
unsafe impl Sync for SharedMem {}

impl SharedMem {
    /// A fresh file of `len` bytes at `path` (renamed into place, so a
    /// reader with the old one mapped isn't cut short), or anonymous memory.
    pub fn create(path: Option<&Path>, len: usize) -> std::io::Result<Self> {
        let file = match path {
            Some(p) => {
                use std::os::unix::fs::OpenOptionsExt;
                let tmp = p.with_extension(format!("new-{}", std::process::id()));
                let f = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)?;
                f.set_len(len as u64)?;
                std::fs::rename(&tmp, p)?;
                f
            }
            None => {
                // SAFETY: memfd_create with a static NUL-terminated name.
                let fd =
                    unsafe { libc::memfd_create(c"guestwright-shm".as_ptr(), libc::MFD_CLOEXEC) };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // SAFETY: a fresh descriptor we own.
                let f = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
                f.set_len(len as u64)?;
                f
            }
        };
        // SAFETY: mapping the whole file shared; checked for failure.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                std::os::fd::AsRawFd::as_raw_fd(&file),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            ptr: ptr as *mut u8,
            len,
            _file: file,
        })
    }
}

impl Drop for SharedMem {
    fn drop(&mut self) {
        // SAFETY: unmapping what create() mapped.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

pub struct Ivshmem {
    /// KVM slot for the memory. Declared first so the VM goes before the memory.
    vm: Option<(Arc<VmFd>, u32)>,
    config: ConfigSpace,
    mem: Arc<SharedMem>,
    window: (u64, u64),
    mapped_at: Option<u64>,
    intr_mask: u32,
    intr_status: u32,
}

impl Ivshmem {
    /// `mem.len` must be a power of two.
    pub fn new(mem: Arc<SharedMem>, vm: Option<(Arc<VmFd>, u32)>, window: (u64, u64)) -> Self {
        assert!(mem.len.is_power_of_two() && mem.len <= u32::MAX as usize);
        // Red Hat's vendor id, IVSHMEM, class 05/00 (RAM), revision 1.
        let mut config = ConfigSpace::new(0x1af4, 0x1110, 0x05_0000, 0x01, (0x1af4, 0x1100));
        config.add_mem_bar(0, REG_BAR_SIZE);
        config.add_prefetchable_bar(2, mem.len as u32);
        Self {
            vm,
            config,
            mem,
            window,
            mapped_at: None,
            intr_mask: 0,
            intr_status: 0,
        }
    }

    /// Put the memory slot where BAR2 now says (or take it away).
    fn sync_mapping(&mut self) {
        let addr = self.config.bar_address(2);
        let len = self.mem.len as u64;
        let want =
            (self.config.memory_enabled() && addr >= self.window.0 && addr + len <= self.window.1)
                .then_some(addr);
        if want == self.mapped_at {
            return;
        }
        let Some((vm, slot)) = &self.vm else {
            self.mapped_at = want;
            return;
        };
        let region = |gpa: u64, size: u64| kvm_userspace_memory_region {
            slot: *slot,
            flags: 0,
            guest_phys_addr: gpa,
            memory_size: size,
            userspace_addr: self.mem.ptr as u64,
        };
        if let Some(old) = self.mapped_at.take() {
            // SAFETY: size 0 deletes the slot.
            if let Err(e) = unsafe { vm.set_user_memory_region(region(old, 0)) } {
                log::warn!("shared memory: unmapping: {e}");
            }
        }
        if let Some(new) = want {
            // SAFETY: the mapping lives as long as `mem`, which outlives the VM.
            match unsafe { vm.set_user_memory_region(region(new, len)) } {
                Ok(()) => {
                    log::info!("shared memory: {} MiB at {new:#x}", len >> 20);
                    self.mapped_at = Some(new);
                }
                Err(e) => log::warn!("shared memory: mapping at {new:#x}: {e}"),
            }
        }
    }
}

impl PciDevice for Ivshmem {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }
    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if bar == 2 {
            // Only reached while the slot isn't mapped.
            let off = offset as usize;
            if off < self.mem.len {
                let n = data.len().min(self.mem.len - off);
                // SAFETY: bounds checked.
                unsafe {
                    std::ptr::copy_nonoverlapping(self.mem.ptr.add(off), data.as_mut_ptr(), n)
                };
            }
            return;
        }
        let v: u32 = match offset {
            0 => self.intr_mask,
            4 => std::mem::take(&mut self.intr_status),
            // IVPosition: our peer number (there are no others).
            8 => 0,
            _ => 0,
        };
        let b = v.to_le_bytes();
        let n = data.len().min(4);
        data[..n].copy_from_slice(&b[..n]);
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
        if bar == 2 {
            let off = offset as usize;
            if off < self.mem.len {
                let n = data.len().min(self.mem.len - off);
                // SAFETY: bounds checked.
                unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.mem.ptr.add(off), n) };
            }
            return;
        }
        let mut b = [0u8; 4];
        let n = data.len().min(4);
        b[..n].copy_from_slice(&data[..n]);
        match offset {
            0 => self.intr_mask = u32::from_le_bytes(b),
            4 => self.intr_status = u32::from_le_bytes(b),
            // Doorbell (12): nobody to ring.
            _ => {}
        }
    }

    fn config_written(&mut self, reg: usize) {
        if reg == 1 || reg == 6 {
            self.sync_mapping();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_as_ivshmem_with_two_bars() {
        let mem = Arc::new(SharedMem::create(None, 1 << 20).unwrap());
        let mut d = Ivshmem::new(mem.clone(), None, (0x8000_0000, 0xfec0_0000));
        assert_eq!(d.config().read(0), 0x1110_1af4);
        assert_eq!(d.config().read(2) >> 8, 0x05_0000);
        let bars: Vec<(usize, u32)> = d.config().mem_bars().collect();
        assert_eq!(bars, vec![(0, 0x100), (2, 1 << 20)]);
        // Before it's mapped, BAR2 accesses reach the memory.
        d.bar_write(2, 16, &[1, 2, 3, 4]);
        let mut b = [0u8; 4];
        d.bar_read(2, 16, &mut b);
        assert_eq!(b, [1, 2, 3, 4]);
        // SAFETY: inside the mapping.
        assert_eq!(unsafe { *mem.ptr.add(17) }, 2);
    }
}
