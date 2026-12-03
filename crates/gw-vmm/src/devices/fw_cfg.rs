//! QEMU's firmware configuration interface (fw_cfg), I/O-port flavour.
//!
//! OVMF reads the CPU count, memory map, and ACPI tables through it. Port
//! 0x510 selects an item (16-bit write); port 0x511 streams the item's bytes.
//! We don't offer the DMA interface, so firmware uses plain port reads.
//! See QEMU's docs/specs/fw_cfg.rst.

use std::collections::BTreeMap;

use super::bus::BusDevice;

pub const PORT: u64 = 0x510;
pub const LEN: u64 = 2;

pub const SIGNATURE: u16 = 0x0000;
pub const INTERFACE_VERSION: u16 = 0x0001;
pub const RAM_SIZE: u16 = 0x0003;
pub const NB_CPUS: u16 = 0x0005;
pub const BOOT_MENU: u16 = 0x000e;
pub const MAX_CPUS: u16 = 0x000f;
pub const FILE_DIR: u16 = 0x0019;
const FIRST_FILE: u16 = 0x0020;
const NAME_LEN: usize = 56;

#[derive(Default)]
pub struct FwCfg {
    selector: u16,
    offset: usize,
    items: BTreeMap<u16, Vec<u8>>,
    files: Vec<(String, u16, usize)>,
    /// Files firmware has opened, logged once each to show how far it got.
    seen: std::collections::HashSet<u16>,
}

impl FwCfg {
    pub fn new() -> Self {
        let mut f = Self::default();
        f.items.insert(SIGNATURE, b"QEMU".to_vec());
        // Bit 0: traditional I/O interface. No DMA (bit 1).
        f.items
            .insert(INTERFACE_VERSION, 1u32.to_le_bytes().to_vec());
        f.rebuild_dir();
        f
    }

    pub fn add_item(&mut self, key: u16, data: Vec<u8>) {
        self.items.insert(key, data);
    }

    pub fn add_file(&mut self, name: &str, data: Vec<u8>) {
        assert!(name.len() < NAME_LEN, "fw_cfg file name too long: {name}");
        let key = match self.files.iter().position(|(n, _, _)| n == name) {
            Some(i) => self.files[i].1,
            None => FIRST_FILE + self.files.len() as u16,
        };
        let size = data.len();
        self.items.insert(key, data);
        if let Some(f) = self.files.iter_mut().find(|(n, _, _)| n == name) {
            f.2 = size;
        } else {
            self.files.push((name.to_string(), key, size));
        }
        self.rebuild_dir();
    }

    /// The directory is big-endian: count, then (size, select, reserved, name[56]).
    fn rebuild_dir(&mut self) {
        let mut d = (self.files.len() as u32).to_be_bytes().to_vec();
        let mut sorted = self.files.clone();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, key, size) in sorted {
            d.extend_from_slice(&(size as u32).to_be_bytes());
            d.extend_from_slice(&key.to_be_bytes());
            d.extend_from_slice(&0u16.to_be_bytes());
            let mut n = [0u8; NAME_LEN];
            n[..name.len()].copy_from_slice(name.as_bytes());
            d.extend_from_slice(&n);
        }
        self.items.insert(FILE_DIR, d);
    }
}

/// `etc/e820`: little-endian (address u64, length u64, type u32) entries.
pub fn e820_file(entries: &[(u64, u64, u32)]) -> Vec<u8> {
    let mut v = vec![];
    for (addr, len, kind) in entries {
        v.extend_from_slice(&addr.to_le_bytes());
        v.extend_from_slice(&len.to_le_bytes());
        v.extend_from_slice(&kind.to_le_bytes());
    }
    v
}

impl BusDevice for FwCfg {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if offset != 1 {
            data.fill(0);
            return;
        }
        // Data port: stream bytes; past the end reads as zero.
        let item = self.items.get(&self.selector);
        for b in data.iter_mut() {
            *b = item.and_then(|v| v.get(self.offset)).copied().unwrap_or(0);
            self.offset += 1;
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if offset == 0 {
            let mut b = [0u8; 2];
            b[..data.len().min(2)].copy_from_slice(&data[..data.len().min(2)]);
            self.selector = u16::from_le_bytes(b);
            self.offset = 0;
            if self.seen.insert(self.selector) {
                if let Some((name, _, _)) = self.files.iter().find(|f| f.1 == self.selector) {
                    log::info!("firmware: reading {name}");
                }
            }
        }
        // Writes to the data port are ignored (deprecated in QEMU too).
    }
}

/// Port 0x402: OVMF's debug console. Lines go to the VMM log.
#[derive(Default)]
pub struct DebugCon {
    line: Vec<u8>,
}

impl BusDevice for DebugCon {
    fn read(&mut self, _: u64, data: &mut [u8]) {
        // Reading 0xE9 tells firmware the port exists (Bochs convention).
        data.fill(0xe9);
    }
    fn write(&mut self, _: u64, data: &[u8]) {
        for &b in data {
            match b {
                b'\n' => {
                    let s = String::from_utf8_lossy(&self.line).trim_end().to_string();
                    if !s.is_empty() {
                        log::info!("firmware: {s}");
                    }
                    self.line.clear();
                }
                b'\r' => {}
                _ if self.line.len() < 4096 => self.line.push(b),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(f: &mut FwCfg, key: u16) {
        f.write(0, &key.to_le_bytes());
    }

    fn read(f: &mut FwCfg, n: usize) -> Vec<u8> {
        let mut v = vec![0u8; n];
        f.read(1, &mut v);
        v
    }

    #[test]
    fn signature_and_interface() {
        let mut f = FwCfg::new();
        select(&mut f, SIGNATURE);
        assert_eq!(read(&mut f, 4), b"QEMU");
        select(&mut f, INTERFACE_VERSION);
        let id = u32::from_le_bytes(read(&mut f, 4).try_into().unwrap());
        assert_eq!(id & 1, 1);
        assert_eq!(id & 2, 0, "no DMA");
    }

    #[test]
    fn byte_at_a_time_and_rep_insb_agree() {
        let mut f = FwCfg::new();
        f.add_item(NB_CPUS, 4u16.to_le_bytes().to_vec());
        select(&mut f, NB_CPUS);
        let a = [read(&mut f, 1)[0], read(&mut f, 1)[0]];
        select(&mut f, NB_CPUS);
        let b = read(&mut f, 2);
        assert_eq!(a.to_vec(), b);
        assert_eq!(u16::from_le_bytes(a), 4);
        assert_eq!(read(&mut f, 2), vec![0, 0], "past the end reads zero");
    }

    /// Find a file the way OVMF's QemuFwCfgFindFile does.
    fn find(f: &mut FwCfg, name: &str) -> Option<(u16, u32)> {
        select(f, FILE_DIR);
        let count = u32::from_be_bytes(read(f, 4).try_into().unwrap());
        for _ in 0..count {
            let size = u32::from_be_bytes(read(f, 4).try_into().unwrap());
            let sel = u16::from_be_bytes(read(f, 2).try_into().unwrap());
            read(f, 2);
            let n = read(f, NAME_LEN);
            let n =
                String::from_utf8_lossy(&n[..n.iter().position(|c| *c == 0).unwrap()]).into_owned();
            if n == name {
                return Some((sel, size));
            }
        }
        None
    }

    #[test]
    fn files_are_found_through_the_directory() {
        let mut f = FwCfg::new();
        f.add_file("etc/e820", e820_file(&[(0, 0x8000_0000, 1)]));
        f.add_file("etc/acpi/rsdp", vec![7; 36]);
        let (sel, size) = find(&mut f, "etc/e820").unwrap();
        assert_eq!(size, 20);
        select(&mut f, sel);
        let e = read(&mut f, 20);
        assert_eq!(
            u64::from_le_bytes(e[8..16].try_into().unwrap()),
            0x8000_0000
        );
        assert_eq!(u32::from_le_bytes(e[16..20].try_into().unwrap()), 1);
        assert_eq!(find(&mut f, "etc/acpi/rsdp").map(|x| x.1), Some(36));
        assert!(find(&mut f, "bootorder").is_none());

        // Replacing a file keeps its selector and updates the size.
        f.add_file("etc/acpi/rsdp", vec![1; 20]);
        assert_eq!(find(&mut f, "etc/acpi/rsdp").map(|x| x.1), Some(20));
    }

    #[test]
    fn debugcon_splits_lines() {
        let mut d = DebugCon::default();
        d.write(0, b"PlatformPei: hello\r\n");
        assert!(d.line.is_empty());
        d.write(0, b"part");
        assert_eq!(d.line, b"part");
        let mut b = [0u8];
        d.read(0, &mut b);
        assert_eq!(b[0], 0xe9);
    }
}
