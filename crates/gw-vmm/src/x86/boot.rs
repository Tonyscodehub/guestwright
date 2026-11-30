//! Linux direct kernel boot (bzImage or ELF vmlinux) following the x86 boot protocol.

use std::fs::File;
use std::path::Path;

use linux_loader::cmdline::Cmdline;
use linux_loader::loader::bootparam::boot_params;
use linux_loader::loader::{bzimage::BzImage, elf::Elf, load_cmdline, KernelLoader};
use vm_memory::{Address, ByteValued, Bytes, GuestAddress, GuestMemoryMmap};

use crate::layout::*;
use crate::{Error, Result};

const KERNEL_BOOT_FLAG_MAGIC: u16 = 0xaa55;
const KERNEL_HDR_MAGIC: u32 = 0x5372_6448; // "HdrS"
const KERNEL_LOADER_OTHER: u8 = 0xff;
const KERNEL_MIN_ALIGNMENT_BYTES: u32 = 0x100_0000;
/// Offset of the 64-bit entry point from the start of a protected-mode bzImage.
const BZIMAGE_64BIT_ENTRY_OFFSET: u64 = 0x200;

/// `boot_params` is plain data; let vm-memory read and write it.
#[derive(Copy, Clone, Default)]
#[repr(transparent)]
pub struct BootParams(pub boot_params);
// SAFETY: boot_params is a repr(C) POD struct with no implicit padding issues
// for reading/writing raw bytes.
unsafe impl ByteValued for BootParams {}

pub struct KernelSpec<'a> {
    pub kernel: &'a Path,
    pub initrd: Option<&'a Path>,
    pub cmdline: &'a str,
    /// Where the ACPI RSDP is, if we built tables.
    pub rsdp: Option<u64>,
}

/// Load the kernel, initrd and command line; write the zero page.
/// Returns the 64-bit entry address.
pub fn load_linux(mem: &GuestMemoryMmap, spec: &KernelSpec, mem_bytes: u64) -> Result<u64> {
    let mut kernel = File::open(spec.kernel).map_err(|e| Error::Io("opening kernel", e))?;

    // Try bzImage first, then a raw ELF vmlinux (handy for custom guest kernels).
    let (entry, setup_header) =
        match BzImage::load(mem, None, &mut kernel, Some(HIMEM_START)) {
            Ok(r) => (
                r.kernel_load.raw_value() + BZIMAGE_64BIT_ENTRY_OFFSET,
                r.setup_header,
            ),
            Err(_) => {
                let r = Elf::load(mem, None, &mut kernel, Some(HIMEM_START))
                    .map_err(|e| Error::Kernel(e.to_string()))?;
                (r.kernel_load.raw_value(), None)
            }
        };

    let mut params = boot_params::default();
    if let Some(hdr) = setup_header {
        params.hdr = hdr;
    }
    params.hdr.type_of_loader = KERNEL_LOADER_OTHER;
    params.hdr.boot_flag = KERNEL_BOOT_FLAG_MAGIC;
    params.hdr.header = KERNEL_HDR_MAGIC;
    params.hdr.kernel_alignment = KERNEL_MIN_ALIGNMENT_BYTES;

    // Command line.
    let mut cmdline = Cmdline::new(CMDLINE_MAX_SIZE).map_err(|e| Error::Kernel(e.to_string()))?;
    cmdline
        .insert_str(spec.cmdline)
        .map_err(|e| Error::Kernel(e.to_string()))?;
    load_cmdline(mem, CMDLINE_START, &cmdline).map_err(|e| Error::Kernel(e.to_string()))?;
    params.hdr.cmd_line_ptr = CMDLINE_START.raw_value() as u32;
    params.hdr.cmdline_size = spec.cmdline.len() as u32 + 1;

    // Initrd: as high as the kernel allows, below the MMIO hole, page aligned.
    if let Some(path) = spec.initrd {
        let data = std::fs::read(path).map_err(|e| Error::Io("reading initrd", e))?;
        let low_end = mem_bytes.min(MMIO_HOLE_START);
        let max = if params.hdr.initrd_addr_max != 0 {
            (params.hdr.initrd_addr_max as u64 + 1).min(low_end)
        } else {
            low_end
        };
        let addr = max
            .checked_sub(data.len() as u64)
            .ok_or(Error::Setup("initrd larger than guest RAM"))?
            & !0xfff;
        if addr < HIMEM_START.raw_value() + 0x100_0000 {
            return Err(Error::Setup("initrd does not fit; give the guest more memory"));
        }
        mem.write_slice(&data, GuestAddress(addr))
            .map_err(|_| Error::Setup("writing initrd"))?;
        params.hdr.ramdisk_image = addr as u32;
        params.hdr.ramdisk_size = data.len() as u32;
    }

    // E820.
    let map = e820_map(mem_bytes);
    if map.len() > params.e820_table.len() {
        return Err(Error::Setup("too many E820 entries"));
    }
    for (i, (addr, size, kind)) in map.iter().enumerate() {
        params.e820_table[i].addr = *addr;
        params.e820_table[i].size = *size;
        params.e820_table[i].r#type = *kind;
    }
    params.e820_entries = map.len() as u8;
    if let Some(rsdp) = spec.rsdp {
        params.acpi_rsdp_addr = rsdp;
    }

    mem.write_obj(BootParams(params), ZERO_PAGE_START)
        .map_err(|_| Error::Setup("writing zero page"))?;

    // Sanity: the zero page must not overlap the command line.
    debug_assert!(
        ZERO_PAGE_START.raw_value() + std::mem::size_of::<boot_params>() as u64
            <= CMDLINE_START.raw_value()
    );
    Ok(entry)
}

/// Default kernel command line. Everything else (PCI, ACPI power-off and
/// reset) comes from the ACPI tables, so the guest needs no hints.
/// Deliberately no `panic=`: Ubuntu's initramfs refuses to give a rescue
/// shell when it's set.
pub fn default_cmdline() -> String {
    String::from("console=ttyS0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_params_is_one_page() {
        assert_eq!(std::mem::size_of::<BootParams>(), 4096);
    }

    #[test]
    fn default_cmdline_has_no_panic_setting() {
        let c = default_cmdline();
        assert!(c.starts_with("console=ttyS0"));
        assert!(!c.contains("panic="));
        assert!(!c.contains("pci=off"));
    }

    #[test]
    fn rejects_garbage_kernel() {
        let dir = std::env::temp_dir().join("gw-boot-test");
        std::fs::create_dir_all(&dir).unwrap();
        let k = dir.join("not-a-kernel");
        std::fs::write(&k, vec![0u8; 8192]).unwrap();
        let mem =
            GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 64 << 20)]).unwrap();
        let spec = KernelSpec {
            kernel: &k,
            initrd: None,
            cmdline: "console=ttyS0",
            rsdp: None,
        };
        assert!(load_linux(&mem, &spec, 64 << 20).is_err());
    }
}
