//! "QEMU Standard VGA (secondary)": PCI 1234:1111, class 03/80.
//!
//! BAR0 is a 16 MiB linear framebuffer, backed by a shared file and mapped
//! straight into the guest with a KVM memory slot that follows the BAR, so
//! drawing costs no VM exits. BAR2 holds the Bochs DISPI mode registers at
//! 0x500, a few VGA registers at 0x400 (which OVMF pokes), and QEMU's
//! extended registers at 0x600.
//!
//! OVMF's QemuVideoDxe drives it and hands Windows a GOP framebuffer, which
//! Windows' Basic Display driver keeps using. Linux's bochs-drm also works.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use gw_core::display::{Mode, FB_SIZE, FILE_SIZE, POINTER_FLAGS_OFFSET};
use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::VmFd;

use super::pci::{ConfigSpace, PciDevice};

const DISPI_ID: usize = 0;
const XRES: usize = 1;
const YRES: usize = 2;
const BPP: usize = 3;
const ENABLE: usize = 4;
const VIRT_WIDTH: usize = 6;
const VIRT_HEIGHT: usize = 7;
const X_OFFSET: usize = 8;
const Y_OFFSET: usize = 9;
const VIDEO_MEMORY_64K: usize = 10;
const DISPI_ID5: u16 = 0xb0c5;
const DISPI_ENABLED: u16 = 0x01;

const MMIO_BAR_SIZE: u32 = 0x1000;

/// A minimal EDID 1.3 block for a monitor whose preferred (first detailed)
/// mode is `w`×`h` at 60 Hz. OVMF reads it from BAR2 offset 0 (as QEMU's
/// `edid=on` provides) and boots at that resolution, which Windows' basic
/// display driver then keeps.
pub fn edid(w: u32, h: u32) -> [u8; 128] {
    let mut e = [0u8; 128];
    e[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    // Manufacturer "GWR", product 1, serial 1, week 1 of 2026.
    let id = ((b'G' - b'@') as u16) << 10 | ((b'W' - b'@') as u16) << 5 | (b'R' - b'@') as u16;
    e[8..10].copy_from_slice(&id.to_be_bytes());
    e[10] = 1;
    e[12] = 1;
    e[16] = 1;
    e[17] = (2026 - 1990) as u8;
    e[18] = 1; // EDID 1.3
    e[19] = 3;
    e[20] = 0x80; // digital input
    e[21] = (w / 40).min(255) as u8; // size in cm, roughly 96 dpi
    e[22] = (h / 40).min(255) as u8;
    e[23] = 120; // gamma 2.2
    e[24] = 0x0a; // RGB colour, preferred timing is the first detailed one
                  // No standard timings.
    for i in (38..54).step_by(2) {
        e[i] = 1;
        e[i + 1] = 1;
    }
    // Detailed timing: w×h, CVT-ish reduced blanking, 60 Hz.
    let (hb, vb) = (160u32, 35u32);
    let clock = ((w + hb) as u64 * (h + vb) as u64 * 60 / 10_000) as u32; // in 10 kHz
    let d = &mut e[54..72];
    d[0..2].copy_from_slice(&(clock.min(0xffff) as u16).to_le_bytes());
    d[2] = w as u8;
    d[3] = hb as u8;
    d[4] = (((w >> 8) & 0xf) << 4 | ((hb >> 8) & 0xf)) as u8;
    d[5] = h as u8;
    d[6] = vb as u8;
    d[7] = (((h >> 8) & 0xf) << 4 | ((vb >> 8) & 0xf)) as u8;
    d[8] = 48; // h sync offset
    d[9] = 32; // h sync width
    d[10] = 3 << 4 | 6; // v sync offset 3, width 6
    d[12] = (w / 4) as u8; // image size in mm, low bits
    d[13] = (h / 4) as u8;
    d[14] = ((((w / 4) >> 8) & 0xf) << 4 | (((h / 4) >> 8) & 0xf)) as u8;
    d[17] = 0x1e; // digital separate sync
                  // Monitor name.
    let n = &mut e[72..90];
    n[3] = 0xfc;
    let name = b"Guestwright\n ";
    n[5..5 + name.len()].copy_from_slice(name);
    // Two unused descriptors.
    e[93] = 0x10;
    e[111] = 0x10;
    let sum: u32 = e[..127].iter().map(|b| *b as u32).sum();
    e[127] = (256 - sum % 256) as u8;
    e
}

/// The framebuffer's host memory: a shared mapping of the display file.
pub struct SharedFb {
    ptr: *mut u8,
    _file: File,
}

// SAFETY: the mapping is plain memory; concurrent access is the same as the
// guest's (unsynchronised pixel writes), which is fine for a framebuffer.
unsafe impl Send for SharedFb {}
unsafe impl Sync for SharedFb {}

impl SharedFb {
    /// Create (or truncate) the display file at `path`, or an anonymous
    /// memfd if there's no path (nobody watching).
    pub fn create(path: Option<&Path>) -> std::io::Result<Self> {
        let file = match path {
            // A fresh file renamed into place, never the old one truncated:
            // the Manager may still have the previous run's file mapped, and
            // shrinking a mapped file kills the reader with SIGBUS.
            Some(p) => {
                let tmp = p.with_extension(format!("new-{}", std::process::id()));
                use std::os::unix::fs::OpenOptionsExt;
                // Only the user: it's what's on the VM's screen.
                let f = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)?;
                f.set_len(FILE_SIZE as u64)?;
                std::fs::rename(&tmp, p)?;
                f
            }
            None => {
                // SAFETY: memfd_create with a static NUL-terminated name.
                let fd =
                    unsafe { libc::memfd_create(c"guestwright-fb".as_ptr(), libc::MFD_CLOEXEC) };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // SAFETY: fd is a fresh descriptor we own.
                unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) }
            }
        };
        file.set_len(FILE_SIZE as u64)?;
        // SAFETY: mapping the whole file shared; checked for failure.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                FILE_SIZE,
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
            _file: file,
        })
    }

    pub fn fb_ptr(&self) -> *mut u8 {
        self.ptr
    }

    fn write_header(&self, mode: &Mode) {
        let h = mode.encode();
        // SAFETY: the header page follows the framebuffer inside the mapping.
        unsafe { std::ptr::copy_nonoverlapping(h.as_ptr(), self.ptr.add(FB_SIZE), h.len()) };
    }

    /// Tell the Manager how the guest takes pointer input (`POINTER_*` flags).
    pub fn set_pointer_flags(&self, flags: u32) {
        let b = flags.to_le_bytes();
        // SAFETY: the header page follows the framebuffer inside the mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(
                b.as_ptr(),
                self.ptr.add(FB_SIZE + POINTER_FLAGS_OFFSET),
                4,
            )
        };
    }

    fn read_fb(&self, off: usize, data: &mut [u8]) {
        let n = data.len().min(FB_SIZE.saturating_sub(off));
        // SAFETY: bounds checked against FB_SIZE.
        unsafe { std::ptr::copy_nonoverlapping(self.ptr.add(off), data.as_mut_ptr(), n) };
    }

    fn write_fb(&self, off: usize, data: &[u8]) {
        let n = data.len().min(FB_SIZE.saturating_sub(off));
        // SAFETY: bounds checked against FB_SIZE.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(off), n) };
    }
}

impl Drop for SharedFb {
    fn drop(&mut self) {
        // SAFETY: unmapping what create() mapped.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, FILE_SIZE);
        }
    }
}

pub struct BochsDisplay {
    /// The monitor description at BAR2 offset 0.
    edid: [u8; 128],
    /// KVM slot for the framebuffer. Declared first so the VM is released
    /// before the framebuffer memory it points at.
    vm: Option<(Arc<VmFd>, u32)>,
    config: ConfigSpace,
    fb: Arc<SharedFb>,
    regs: [u16; 16],
    generation: u32,
    window: (u64, u64),
    mapped_at: Option<u64>,
}

impl BochsDisplay {
    /// `vm`/`slot`: where to map the framebuffer (None in tests: accesses
    /// then go through `bar_read`/`bar_write`). `window`: the PCI memory
    /// window, to tell a real BAR address from a sizing probe.
    /// `screen`: the monitor to describe to the guest (its preferred mode).
    pub fn new(
        fb: Arc<SharedFb>,
        vm: Option<(Arc<VmFd>, u32)>,
        window: (u64, u64),
        screen: (u32, u32),
    ) -> Self {
        let mut config = ConfigSpace::new(0x1234, 0x1111, 0x03_8000, 0x02, (0x1af4, 0x1100));
        config.add_prefetchable_bar(0, FB_SIZE as u32);
        config.add_mem_bar(2, MMIO_BAR_SIZE);
        let mut regs = [0u16; 16];
        regs[DISPI_ID] = DISPI_ID5;
        regs[VIDEO_MEMORY_64K] = (FB_SIZE >> 16) as u16;
        let (w, h) = gw_core::display::fit_screen(screen);
        let d = Self {
            vm,
            config,
            fb,
            regs,
            generation: 0,
            window,
            mapped_at: None,
            edid: edid(w, h),
        };
        d.publish();
        d
    }

    pub fn mode(&self) -> Mode {
        let width = self.regs[XRES] as u32;
        let virt = (self.regs[VIRT_WIDTH] as u32).max(width);
        let bpp = self.regs[BPP] as u32;
        Mode {
            enabled: self.regs[ENABLE] & DISPI_ENABLED != 0,
            width,
            height: self.regs[YRES] as u32,
            bpp,
            stride: virt * bpp.div_ceil(8),
            generation: self.generation,
        }
    }

    fn publish(&self) {
        self.fb.write_header(&self.mode());
    }

    fn dispi_write(&mut self, index: usize, v: u16) {
        match index {
            DISPI_ID | VIDEO_MEMORY_64K => {}
            XRES | YRES | BPP | ENABLE | VIRT_WIDTH | VIRT_HEIGHT | X_OFFSET | Y_OFFSET => {
                if self.regs[index] != v {
                    self.regs[index] = v;
                    self.generation = self.generation.wrapping_add(1);
                    if index == ENABLE && v & DISPI_ENABLED != 0 {
                        let m = self.mode();
                        log::info!("display: {}x{} at {} bpp", m.width, m.height, m.bpp);
                    }
                    self.publish();
                }
            }
            i if i < self.regs.len() => self.regs[i] = v,
            _ => {}
        }
    }

    /// Put the framebuffer memory slot where BAR0 now says (or remove it).
    fn sync_mapping(&mut self) {
        let addr = self.config.bar_address(0);
        let want = (self.config.memory_enabled()
            && addr >= self.window.0
            && addr + FB_SIZE as u64 <= self.window.1)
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
            userspace_addr: self.fb.fb_ptr() as u64,
        };
        if let Some(old) = self.mapped_at.take() {
            // SAFETY: size 0 deletes the slot.
            if let Err(e) = unsafe { vm.set_user_memory_region(region(old, 0)) } {
                log::warn!("display: unmapping framebuffer: {e}");
            }
        }
        if let Some(new) = want {
            // SAFETY: the shared mapping lives as long as `fb`, which outlives the VM.
            match unsafe { vm.set_user_memory_region(region(new, FB_SIZE as u64)) } {
                Ok(()) => {
                    log::info!("display: framebuffer at {new:#x}");
                    self.mapped_at = Some(new);
                }
                Err(e) => log::warn!("display: mapping framebuffer at {new:#x}: {e}"),
            }
        }
    }
}

impl PciDevice for BochsDisplay {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }
    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        let off = offset as usize;
        if bar == 0 {
            // Only reached while the memory slot isn't mapped.
            self.fb.read_fb(off, data);
            return;
        }
        data.fill(0);
        match off {
            0..=0x3ff => {
                for (i, b) in data.iter_mut().enumerate() {
                    *b = self.edid.get(off + i).copied().unwrap_or(0);
                }
            }
            0x500..=0x51f => {
                let r = self.regs[(off - 0x500) / 2];
                let bytes = r.to_le_bytes();
                for (i, b) in data.iter_mut().enumerate() {
                    *b = bytes.get((off - 0x500) % 2 + i).copied().unwrap_or(0);
                }
            }
            // QEMU extended registers: region size, then framebuffer endianness (little).
            0x600..=0x603 => data.copy_from_slice(&8u32.to_le_bytes()[..data.len().min(4)]),
            0x604..=0x607 => {
                data.copy_from_slice(&0x1e1e_1e1eu32.to_le_bytes()[..data.len().min(4)])
            }
            _ => {}
        }
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
        let off = offset as usize;
        if bar == 0 {
            self.fb.write_fb(off, data);
            return;
        }
        if (0x500..0x520).contains(&off) && data.len() == 2 {
            self.dispi_write((off - 0x500) / 2, u16::from_le_bytes([data[0], data[1]]));
        }
        // VGA registers at 0x400 (palette, attribute controller): nothing to do.
    }

    fn config_written(&mut self, reg: usize) {
        if reg == 1 || reg == 4 {
            self.sync_mapping();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display() -> BochsDisplay {
        BochsDisplay::new(
            Arc::new(SharedFb::create(None).unwrap()),
            None,
            (0x8000_0000, 0xfec0_0000),
            (1280, 800),
        )
    }

    fn w16(d: &mut BochsDisplay, idx: usize, v: u16) {
        d.bar_write(2, 0x500 + 2 * idx as u64, &v.to_le_bytes());
    }

    fn r16(d: &mut BochsDisplay, idx: usize) -> u16 {
        let mut b = [0u8; 2];
        d.bar_read(2, 0x500 + 2 * idx as u64, &mut b);
        u16::from_le_bytes(b)
    }

    #[test]
    fn identity_matches_what_ovmf_looks_for() {
        let mut d = display();
        assert_eq!(d.config().read(0), 0x1111_1234);
        assert_eq!(
            d.config().read(2) >> 8,
            0x03_8000,
            "display, other: no legacy VGA needed"
        );
        assert_eq!(r16(&mut d, DISPI_ID) & 0xfff0, 0xb0c0);
        assert_eq!(r16(&mut d, VIDEO_MEMORY_64K) as usize, FB_SIZE >> 16);
        assert_eq!(d.config().read(4) & 0x8, 0x8, "BAR0 prefetchable");
    }

    /// OVMF's InitializeBochsGraphicsMode sequence.
    #[test]
    fn mode_set_is_published_to_the_shared_file() {
        let mut d = display();
        w16(&mut d, ENABLE, 0);
        w16(&mut d, BPP, 32);
        w16(&mut d, XRES, 1280);
        w16(&mut d, VIRT_WIDTH, 1280);
        w16(&mut d, YRES, 800);
        w16(&mut d, VIRT_HEIGHT, 800);
        w16(&mut d, ENABLE, 0x41);
        let mut hdr = [0u8; 32];
        // SAFETY: test reads the header page we just wrote.
        unsafe { std::ptr::copy_nonoverlapping(d.fb.fb_ptr().add(FB_SIZE), hdr.as_mut_ptr(), 32) };
        let m = Mode::decode(&hdr).unwrap();
        assert!(m.drawable());
        assert_eq!((m.width, m.height, m.stride), (1280, 800, 5120));
        assert_eq!(r16(&mut d, XRES), 1280);
    }

    #[test]
    fn framebuffer_reads_back_through_the_bar() {
        let mut d = display();
        d.bar_write(0, 4096, &[1, 2, 3, 4]);
        let mut b = [0u8; 4];
        d.bar_read(0, 4096, &mut b);
        assert_eq!(b, [1, 2, 3, 4]);
        // Writes past the end are dropped, not a crash.
        d.bar_write(0, FB_SIZE as u64 - 2, &[9, 9, 9, 9]);
    }

    #[test]
    fn mapping_follows_bar_without_kvm() {
        let mut d = display();
        d.config_mut().set_bar_address(0, 0xc000_0000);
        d.config_mut().write(1, 0, &[0x02]);
        d.config_written(4);
        assert_eq!(d.mapped_at, Some(0xc000_0000));
        d.config_mut().write(4, 0, &0xffff_ffffu32.to_le_bytes());
        d.config_written(4);
        assert_eq!(d.mapped_at, None, "sizing probe unmaps");
    }

    #[test]
    fn qemu_extended_registers() {
        let mut d = display();
        let mut b = [0u8; 4];
        d.bar_read(2, 0x604, &mut b);
        assert_eq!(
            u32::from_le_bytes(b),
            0x1e1e_1e1e,
            "little-endian framebuffer"
        );
    }

    #[test]
    fn edid_gives_firmware_our_resolution() {
        let e = edid(2560, 1600);
        assert_eq!(&e[..8], &[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        assert_eq!(
            e.iter().map(|b| *b as u32).sum::<u32>() % 256,
            0,
            "checksum"
        );
        // As OVMF's QemuVideoBochsEdid reads it.
        let x = e[56] as u32 | ((e[58] as u32 & 0xf0) << 4);
        let y = e[59] as u32 | ((e[61] as u32 & 0xf0) << 4);
        assert_eq!((x, y), (2560, 1600));
        let mut d = display();
        let mut b = [0u8; 4];
        d.bar_read(2, 56, &mut b);
        assert_eq!(b[0], (1280 & 0xff) as u8);
    }

    #[test]
    fn screens_fit_the_framebuffer() {
        assert_eq!(gw_core::display::fit_screen((1920, 1080)), (1920, 1080));
        assert_eq!(gw_core::display::fit_screen((2560, 1600)), (2560, 1600));
        let (w, h) = gw_core::display::fit_screen((3840, 2160));
        assert!(w as usize * h as usize * 4 <= gw_core::display::FB_SIZE && w > 3000);
    }
}
