//! virtio-blk backed by a raw image file.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

use virtio_queue::{Queue, QueueOwnedT, QueueT};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use super::{
    read_config_bytes, Interrupt, VirtioDevice, INT_USED_RING, TYPE_BLOCK, VIRTIO_F_VERSION_1,
};

const SECTOR_SHIFT: u64 = 9;
const SECTOR_SIZE: u64 = 1 << SECTOR_SHIFT;

const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;

const S_OK: u8 = 0;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;

const QUEUE_SIZE: u16 = 256;
const ID_BYTES: usize = 20;

pub struct Block {
    file: File,
    sectors: u64,
    read_only: bool,
    id: [u8; ID_BYTES],
    mem: Option<GuestMemoryMmap>,
    interrupt: Option<Arc<Interrupt>>,
    acked: u64,
    /// Logical block size advertised to the driver (2048 for ISO images).
    block_size: Option<u32>,
    name: String,
    read_bytes: u64,
    written_bytes: u64,
    last_report: Option<std::time::Instant>,
}

impl Block {
    pub fn open(path: &Path, read_only: bool) -> std::io::Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let len = file.metadata()?.len();
        let mut id = [0u8; ID_BYTES];
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let n = name.len().min(ID_BYTES);
        id[..n].copy_from_slice(&name.as_bytes()[..n]);
        Ok(Self {
            file,
            sectors: len >> SECTOR_SHIFT,
            read_only,
            id,
            mem: None,
            interrupt: None,
            acked: 0,
            block_size: None,
            name,
            read_bytes: 0,
            written_bytes: 0,
            last_report: Some(std::time::Instant::now()),
        })
    }

    /// Advertise a logical block size, e.g. 2048 so firmware treats an ISO
    /// image like a CD (El Torito boot needs that).
    pub fn with_block_size(mut self, size: u32) -> Self {
        self.block_size = Some(size);
        self
    }

    fn config(&self) -> [u8; 24] {
        // capacity (u64, in 512-byte sectors), size_max, seg_max, geometry, blk_size
        let mut c = [0u8; 24];
        c[..8].copy_from_slice(&self.sectors.to_le_bytes());
        c[20..24].copy_from_slice(&self.block_size.unwrap_or(512).to_le_bytes());
        c
    }

    /// Handle one request; returns (status, bytes written into the guest).
    fn handle(&self, mem: &GuestMemoryMmap, descs: &[(GuestAddress, u32, bool)]) -> (u8, u32) {
        let Some((&(hdr_addr, hdr_len, _), rest)) = descs.split_first() else {
            return (S_IOERR, 0);
        };
        if hdr_len < 16 || rest.is_empty() {
            return (S_IOERR, 0);
        }
        let mut hdr = [0u8; 16];
        if mem.read_slice(&mut hdr, hdr_addr).is_err() {
            return (S_IOERR, 0);
        }
        let kind = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
        let data = &rest[..rest.len() - 1];

        let total: u64 = data.iter().map(|d| d.1 as u64).sum();
        let in_range = |total: u64| {
            sector
                .checked_mul(SECTOR_SIZE)
                .and_then(|s| s.checked_add(total))
                .is_some_and(|end| end <= self.sectors * SECTOR_SIZE)
        };

        match kind {
            T_IN => {
                if !in_range(total) {
                    return (S_IOERR, 0);
                }
                let mut off = sector * SECTOR_SIZE;
                let mut written = 0u32;
                for &(addr, len, write_only) in data {
                    if !write_only {
                        return (S_IOERR, written);
                    }
                    let mut buf = vec![0u8; len as usize];
                    if self.file.read_exact_at(&mut buf, off).is_err()
                        || mem.write_slice(&buf, addr).is_err()
                    {
                        return (S_IOERR, written);
                    }
                    off += len as u64;
                    written += len;
                }
                (S_OK, written)
            }
            T_OUT => {
                if self.read_only {
                    return (S_IOERR, 0);
                }
                if !in_range(total) {
                    return (S_IOERR, 0);
                }
                let mut off = sector * SECTOR_SIZE;
                for &(addr, len, write_only) in data {
                    if write_only {
                        return (S_IOERR, 0);
                    }
                    let mut buf = vec![0u8; len as usize];
                    if mem.read_slice(&mut buf, addr).is_err()
                        || self.file.write_all_at(&buf, off).is_err()
                    {
                        return (S_IOERR, 0);
                    }
                    off += len as u64;
                }
                (S_OK, 0)
            }
            T_FLUSH => match self.file.sync_data() {
                Ok(()) => (S_OK, 0),
                Err(_) => (S_IOERR, 0),
            },
            T_GET_ID => match data.first() {
                Some(&(addr, len, true)) => {
                    let n = (len as usize).min(ID_BYTES);
                    if mem.write_slice(&self.id[..n], addr).is_err() {
                        return (S_IOERR, 0);
                    }
                    (S_OK, n as u32)
                }
                _ => (S_IOERR, 0),
            },
            _ => (S_UNSUPP, 0),
        }
    }
}

impl VirtioDevice for Block {
    fn device_type(&self) -> u32 {
        TYPE_BLOCK
    }
    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE]
    }
    fn features(&self) -> u64 {
        let mut f = VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH;
        if self.read_only {
            f |= VIRTIO_BLK_F_RO;
        }
        if self.block_size.is_some() {
            f |= VIRTIO_BLK_F_BLK_SIZE;
        }
        f
    }
    fn ack_features(&mut self, features: u64) {
        self.acked = features;
    }
    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&self.config(), offset, data);
    }
    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}
    fn activate(&mut self, mem: GuestMemoryMmap, interrupt: Arc<Interrupt>) {
        self.mem = Some(mem);
        self.interrupt = Some(interrupt);
    }

    fn process_queue(&mut self, _index: usize, queue: &mut Queue) {
        let Some(mem) = self.mem.clone() else { return };
        let mut used_any = false;
        loop {
            let chains: Vec<_> = match queue.iter(&mem) {
                Ok(iter) => iter.collect(),
                Err(e) => {
                    log::warn!("virtio-blk: bad queue: {e}");
                    return;
                }
            };
            if chains.is_empty() {
                break;
            }
            for chain in chains {
                let head = chain.head_index();
                let descs: Vec<_> = chain
                    .clone()
                    .map(|d| (d.addr(), d.len(), d.is_write_only()))
                    .collect();
                let (status, written) = self.handle(&mem, &descs);
                if status == S_OK {
                    let data: u64 = descs[1..descs.len().saturating_sub(1)]
                        .iter()
                        .map(|d| d.1 as u64)
                        .sum();
                    if written > 0 {
                        self.read_bytes += data;
                    } else {
                        self.written_bytes += data;
                    }
                }
                if let Some(&(status_addr, _, true)) = descs.last() {
                    let _ = mem.write_obj(status, status_addr);
                }
                if let Err(e) = queue.add_used(&mem, head, written + 1) {
                    log::warn!("virtio-blk: add_used failed: {e}");
                }
                used_any = true;
            }
        }
        if used_any {
            if let Some(i) = &self.interrupt {
                i.signal(INT_USED_RING);
            }
            // Activity for the health log, at most every 10 s.
            let now = std::time::Instant::now();
            if self
                .last_report
                .is_none_or(|t| now.duration_since(t).as_secs() >= 10)
            {
                self.last_report = Some(now);
                log::info!(
                    "health: {} – {:.1} MB read, {:.1} MB written so far",
                    self.name,
                    self.read_bytes as f64 / 1e6,
                    self.written_bytes as f64 / 1e6
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::bus::BusDevice;
    use crate::devices::virtio::mmio::MmioTransport;
    use std::io::Write;

    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x2000;
    const USED: u64 = 0x3000;
    const HDR: u64 = 0x4000;
    const DATA: u64 = 0x5000;
    const STATUS: u64 = 0x6000;

    fn reg_w(t: &mut MmioTransport, off: u64, v: u32) {
        t.write(off, &v.to_le_bytes());
    }
    fn reg_r(t: &mut MmioTransport, off: u64) -> u32 {
        let mut b = [0u8; 4];
        t.read(off, &mut b);
        u32::from_le_bytes(b)
    }

    fn write_desc(mem: &GuestMemoryMmap, i: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let base = GuestAddress(DESC + i as u64 * 16);
        mem.write_obj(addr, base).unwrap();
        mem.write_obj(len, GuestAddress(base.0 + 8)).unwrap();
        mem.write_obj(flags, GuestAddress(base.0 + 12)).unwrap();
        mem.write_obj(next, GuestAddress(base.0 + 14)).unwrap();
    }

    /// Drive the full driver handshake over MMIO registers, then submit a
    /// three-descriptor request and check the result.
    fn setup(
        image: &[u8],
    ) -> (
        MmioTransport,
        GuestMemoryMmap,
        Arc<Interrupt>,
        tempfile::NamedTempFile,
    ) {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(image).unwrap();
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 1 << 20)]).unwrap();
        let irq = Interrupt::new(None);
        let blk = Block::open(f.path(), false).unwrap();
        let mut t = MmioTransport::new(Box::new(blk), mem.clone(), irq.clone());

        assert_eq!(reg_r(&mut t, 0x000), 0x7472_6976);
        assert_eq!(reg_r(&mut t, 0x008), TYPE_BLOCK);
        reg_w(&mut t, 0x070, 1);
        reg_w(&mut t, 0x070, 1 | 2);
        reg_w(&mut t, 0x014, 1);
        let hi = reg_r(&mut t, 0x010);
        assert_eq!(hi & 1, 1, "VERSION_1 offered");
        reg_w(&mut t, 0x024, 1);
        reg_w(&mut t, 0x020, 1);
        reg_w(&mut t, 0x070, 1 | 2 | 8);
        assert_eq!(reg_r(&mut t, 0x070) & 8, 8, "FEATURES_OK accepted");

        reg_w(&mut t, 0x030, 0);
        assert_eq!(reg_r(&mut t, 0x034), QUEUE_SIZE as u32);
        reg_w(&mut t, 0x038, 16);
        reg_w(&mut t, 0x080, DESC as u32);
        reg_w(&mut t, 0x090, AVAIL as u32);
        reg_w(&mut t, 0x0a0, USED as u32);
        reg_w(&mut t, 0x044, 1);
        reg_w(&mut t, 0x070, 1 | 2 | 8 | 4);
        (t, mem, irq, f)
    }

    fn submit(
        t: &mut MmioTransport,
        mem: &GuestMemoryMmap,
        kind: u32,
        sector: u64,
        len: u32,
        avail_idx: u16,
    ) {
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&kind.to_le_bytes());
        hdr[8..16].copy_from_slice(&sector.to_le_bytes());
        mem.write_slice(&hdr, GuestAddress(HDR)).unwrap();
        const NEXT: u16 = 1;
        const WRITE: u16 = 2;
        let data_flags = if kind == T_IN { NEXT | WRITE } else { NEXT };
        write_desc(mem, 0, HDR, 16, NEXT, 1);
        write_desc(mem, 1, DATA, len, data_flags, 2);
        write_desc(mem, 2, STATUS, 1, WRITE, 0);
        // avail ring: flags, idx, ring[]
        mem.write_obj(
            0u16,
            GuestAddress(AVAIL + 4 + 2 * (avail_idx as u64 - 1) % 32),
        )
        .unwrap();
        mem.write_obj(avail_idx, GuestAddress(AVAIL + 2)).unwrap();
        reg_w(t, 0x050, 0);
    }

    #[test]
    fn read_write_round_trip_through_the_transport() {
        let mut image = vec![0u8; 8 * 512];
        image[512..516].copy_from_slice(b"GWRT");
        let (mut t, mem, irq, f) = setup(&image);

        // Read sector 1.
        mem.write_obj(0xffu8, GuestAddress(STATUS)).unwrap();
        submit(&mut t, &mem, T_IN, 1, 512, 1);
        let status: u8 = mem.read_obj(GuestAddress(STATUS)).unwrap();
        assert_eq!(status, S_OK);
        let mut got = [0u8; 4];
        mem.read_slice(&mut got, GuestAddress(DATA)).unwrap();
        assert_eq!(&got, b"GWRT");
        let used_idx: u16 = mem.read_obj(GuestAddress(USED + 2)).unwrap();
        assert_eq!(used_idx, 1);
        let used_len: u32 = mem.read_obj(GuestAddress(USED + 4 + 4)).unwrap();
        assert_eq!(used_len, 513);
        assert_eq!(irq.status.load(std::sync::atomic::Ordering::SeqCst) & 1, 1);
        reg_w(&mut t, 0x064, 1);
        assert_eq!(reg_r(&mut t, 0x060), 0);

        // Write sector 3.
        mem.write_slice(&[0xabu8; 512], GuestAddress(DATA)).unwrap();
        submit(&mut t, &mem, T_OUT, 3, 512, 2);
        assert_eq!(mem.read_obj::<u8>(GuestAddress(STATUS)).unwrap(), S_OK);
        let on_disk = std::fs::read(f.path()).unwrap();
        assert!(on_disk[3 * 512..4 * 512].iter().all(|b| *b == 0xab));
    }

    #[test]
    fn out_of_range_and_unknown_requests_fail_cleanly() {
        let (mut t, mem, _irq, _f) = setup(&vec![0u8; 4 * 512]);
        submit(&mut t, &mem, T_IN, 4, 512, 1);
        assert_eq!(mem.read_obj::<u8>(GuestAddress(STATUS)).unwrap(), S_IOERR);
        submit(&mut t, &mem, 99, 0, 512, 2);
        assert_eq!(mem.read_obj::<u8>(GuestAddress(STATUS)).unwrap(), S_UNSUPP);
    }

    #[test]
    fn capacity_in_config_space() {
        let (mut t, _mem, _irq, _f) = setup(&vec![0u8; 10 * 512]);
        let mut b = [0u8; 8];
        t.read(0x100, &mut b);
        assert_eq!(u64::from_le_bytes(b), 10);
    }

    #[test]
    fn iso_block_size_is_advertised() {
        let f = tempfile::NamedTempFile::new().unwrap();
        f.as_file().set_len(2048 * 4).unwrap();
        let b = Block::open(f.path(), true).unwrap().with_block_size(2048);
        assert_ne!(b.features() & VIRTIO_BLK_F_BLK_SIZE, 0);
        assert_ne!(b.features() & VIRTIO_BLK_F_RO, 0);
        let mut v = [0u8; 4];
        b.read_config(20, &mut v);
        assert_eq!(u32::from_le_bytes(v), 2048);
        let mut cap = [0u8; 8];
        b.read_config(0, &mut cap);
        assert_eq!(
            u64::from_le_bytes(cap),
            16,
            "capacity stays in 512-byte sectors"
        );
    }

    #[test]
    fn rejects_drivers_without_version_1() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 1 << 20)]).unwrap();
        let blk = Block::open(f.path(), false).unwrap();
        let mut t = MmioTransport::new(Box::new(blk), mem, Interrupt::new(None));
        reg_w(&mut t, 0x070, 1 | 2);
        reg_w(&mut t, 0x070, 1 | 2 | 8);
        assert_eq!(reg_r(&mut t, 0x070) & 8, 0);
    }
}
