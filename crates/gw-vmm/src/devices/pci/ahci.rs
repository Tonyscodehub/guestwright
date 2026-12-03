//! An AHCI SATA controller (Intel ICH9, 8086:2922) with hard disks and an
//! ATAPI DVD drive.
//!
//! Windows has an inbox driver for this (storahci), and so does OVMF, so a
//! Windows installer can see both its DVD and the disk it installs to
//! without any extra drivers. Commands run synchronously when the guest
//! writes PxCI; there's no NCQ.
//!
//! BAR5 (ABAR, 4 KiB): generic host control at 0x00, port n at 0x100 + 0x80n.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use super::{ConfigSpace, PciDevice};
use crate::devices::irq::LevelIrq;

pub const MAX_PORTS: usize = 6;
const ABAR: usize = 5;
const ABAR_SIZE: u32 = 0x1000;

// Generic host control.
const CAP: u64 = 0x00;
const GHC: u64 = 0x04;
const IS: u64 = 0x08;
const PI: u64 = 0x0c;
const VS: u64 = 0x10;
const GHC_HR: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;

// Port registers (offsets within a port's 0x80 bytes).
const P_CLB: u64 = 0x00;
const P_CLBU: u64 = 0x04;
const P_FB: u64 = 0x08;
const P_FBU: u64 = 0x0c;
const P_IS: u64 = 0x10;
const P_IE: u64 = 0x14;
const P_CMD: u64 = 0x18;
const P_TFD: u64 = 0x20;
const P_SIG: u64 = 0x24;
const P_SSTS: u64 = 0x28;
const P_SCTL: u64 = 0x2c;
const P_SERR: u64 = 0x30;
const P_SACT: u64 = 0x34;
const P_CI: u64 = 0x38;

const CMD_ST: u32 = 1 << 0;
const CMD_SUD: u32 = 1 << 1;
const CMD_POD: u32 = 1 << 2;
const CMD_CLO: u32 = 1 << 3;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
const CMD_ATAPI: u32 = 1 << 24;
// ICC (31:28) isn't kept: it reads 0, meaning "the interface power change is done".
const CMD_WRITABLE: u32 = CMD_ST | CMD_FRE | CMD_ATAPI | (1 << 25) | (1 << 26) | (1 << 27);

const IS_DHRS: u32 = 1 << 0;
const IS_PSS: u32 = 1 << 1;
const IS_TFES: u32 = 1 << 30;

const SIG_ATA: u32 = 0x0000_0101;
const SIG_ATAPI: u32 = 0xeb14_0101;

// ATA status and error bits.
const ST_ERR: u8 = 0x01;
const ST_DSC: u8 = 0x10;
const ST_DRDY: u8 = 0x40;
const ST_OK: u8 = ST_DRDY | ST_DSC;
const ERR_ABRT: u8 = 0x04;

// Received-FIS area offsets.
const RFIS_PIO: u64 = 0x20;
const RFIS_D2H: u64 = 0x40;

const SECTOR: u64 = 512;
const CD_SECTOR: u64 = 2048;
/// Largest transfer we'll stage in one go (a 65536-sector EXT command).
const MAX_XFER: u64 = 32 << 20;

fn ata_string(s: &str, words: usize) -> Vec<u16> {
    let mut bytes = s.as_bytes().to_vec();
    bytes.resize(words * 2, b' ');
    bytes
        .chunks(2)
        .map(|c| (c[0] as u16) << 8 | c[1] as u16)
        .collect()
}

/// What's plugged into a port.
pub struct Drive {
    /// None: a DVD drive with no disc in it. Shared with the I/O worker.
    file: Option<Arc<File>>,
    path: Option<PathBuf>,
    atapi: bool,
    read_only: bool,
    /// In the drive's own units: 512-byte sectors, or 2048 for the DVD.
    blocks: u64,
    name: String,
    serial: String,
    sense: (u8, u8, u8),
    read_bytes: u64,
    written_bytes: u64,
    /// The disc changed and the guest hasn't been told yet (unit attention).
    attention: bool,
    /// Media event for GET EVENT STATUS NOTIFICATION: 0 none, 2 new
    /// media, 3 media removal.
    media_event: u8,
}

/// Told when the guest ejects a disc itself: (port, new image or None).
pub type MediaListener = Box<dyn Fn(usize, Option<&Path>) + Send>;

impl Drive {
    pub fn open(path: &Path, read_only: bool, atapi: bool, index: usize) -> std::io::Result<Self> {
        let read_only = read_only || atapi;
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let len = file.metadata()?.len();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(Self {
            file: Some(Arc::new(file)),
            path: Some(path.to_path_buf()),
            atapi,
            read_only,
            blocks: len / if atapi { CD_SECTOR } else { SECTOR },
            name,
            serial: format!("GW{index:04}{:08X}", len as u32 ^ (len >> 32) as u32),
            sense: (0, 0, 0),
            read_bytes: 0,
            written_bytes: 0,
            attention: false,
            media_event: 0,
        })
    }

    /// A DVD drive with nothing in it.
    pub fn empty_dvd(index: usize) -> Self {
        Self {
            file: None,
            path: None,
            atapi: true,
            read_only: true,
            blocks: 0,
            name: String::new(),
            serial: format!("GW{index:04}00000000"),
            sense: (0, 0, 0),
            read_bytes: 0,
            written_bytes: 0,
            attention: false,
            media_event: 0,
        }
    }

    pub fn is_dvd(&self) -> bool {
        self.atapi
    }

    /// The disc image in the drive, if any.
    pub fn media(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Put `path` in this DVD drive (None ejects), telling the guest.
    fn change_media(&mut self, path: Option<&Path>) -> std::io::Result<()> {
        match path {
            Some(p) => {
                let file = OpenOptions::new().read(true).open(p)?;
                let len = file.metadata()?.len();
                if len < CD_SECTOR {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "that file is too small to be a disc image",
                    ));
                }
                self.blocks = len / CD_SECTOR;
                self.file = Some(Arc::new(file));
                self.path = Some(p.to_path_buf());
                self.name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.media_event = 2;
            }
            None => {
                self.file = None;
                self.path = None;
                self.blocks = 0;
                self.name.clear();
                self.media_event = 3;
            }
        }
        self.attention = true;
        Ok(())
    }

    fn identify(&self) -> [u8; 512] {
        let mut w = [0u16; 256];
        let put = |w: &mut [u16; 256], at: usize, s: &[u16]| w[at..at + s.len()].copy_from_slice(s);
        put(&mut w, 10, &ata_string(&self.serial, 10));
        put(&mut w, 23, &ata_string("1.0", 4));
        if self.atapi {
            put(&mut w, 27, &ata_string("Guestwright DVD-ROM", 20));
            w[0] = 0x85c0; // ATAPI, CD/DVD, removable, 12-byte packets
            w[49] = 0x0300; // LBA, DMA
            w[82] = 0x4210; // NOP, PACKET, DEVICE RESET
            w[83] = 0x4000;
            w[84] = 0x4000;
            w[85] = 0x4210;
            w[87] = 0x4000;
        } else {
            put(&mut w, 27, &ata_string("Guestwright SATA Disk", 20));
            let total = self.blocks;
            w[0] = 0x0040;
            w[1] = (total / (16 * 63)).min(16383) as u16;
            w[3] = 16;
            w[6] = 63;
            w[47] = 0x8010;
            w[49] = 0x0300;
            w[59] = 0x0110;
            let lba28 = total.min(0x0fff_ffff) as u32;
            w[60] = lba28 as u16;
            w[61] = (lba28 >> 16) as u16;
            w[82] = 0x4060; // NOP, write cache, look-ahead
            w[83] = 0x7400; // LBA48, FLUSH CACHE (EXT)
            w[84] = 0x4000;
            w[85] = 0x4060;
            w[86] = 0x3400;
            w[87] = 0x4000;
            for i in 0..4 {
                w[100 + i] = (total >> (16 * i)) as u16;
            }
            w[106] = 0x4000;
            w[217] = 1; // non-rotating
        }
        w[50] = 0x4000;
        w[53] = 0x0006;
        w[63] = 0x0007;
        w[64] = 0x0003;
        w[65..69].fill(120);
        w[76] = 0x0006; // SATA gen 1 and 2
        w[80] = 0x01f0;
        w[88] = 0x203f; // UDMA 0–5, mode 5 selected
        let mut out = [0u8; 512];
        for (i, v) in w.iter().enumerate() {
            out[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        out
    }

}

/// One command's outcome.
enum Outcome {
    /// Done; `bytes` moved through the PRDT.
    Ok { bytes: u32, pio_in: bool },
    /// ATA error: (status, error) for the task file.
    Err(u8, u8),
    /// Reading or writing the image: done by the I/O worker, so the vCPU
    /// that issued it goes straight back to the guest. (A vCPU held up by a
    /// slow disk, a NAS say, misses the firmware's SMM rendezvous, and the
    /// boot can then hang on a CPU that never starts.)
    Io(IoReq),
}

/// Work for the I/O worker.
enum IoOp {
    Read { offset: u64, len: usize },
    Write { offset: u64, data: Vec<u8> },
    Flush,
}

struct IoReq {
    file: Arc<File>,
    op: IoOp,
    /// For the outcome: a PIO data-in transfer, and a packet (ATAPI) one.
    pio: bool,
    atapi: bool,
}

struct Job {
    port: usize,
    slot: u32,
    hdr_addr: u64,
    /// The port's generation when issued: a reset in between drops it.
    gen: u64,
    code: u16,
    prdt: Vec<(u64, u32)>,
    req: IoReq,
}

/// Do a job's I/O (no locks held). Bytes moved, or None on an I/O error.
fn do_io(mem: &GuestMemoryMmap, job: &Job) -> Option<u32> {
    match &job.req.op {
        IoOp::Read { offset, len } => {
            let mut buf = vec![0u8; *len];
            job.req.file.read_exact_at(&mut buf, *offset).ok()?;
            Some(scatter_into(mem, &buf, &job.prdt))
        }
        IoOp::Write { offset, data } => {
            job.req.file.write_all_at(data, *offset).ok()?;
            Some(data.len() as u32)
        }
        IoOp::Flush => {
            let _ = job.req.file.sync_data();
            Some(0)
        }
    }
}

/// Scatter `data` into a PRDT. Returns bytes moved.
fn scatter_into(mem: &GuestMemoryMmap, data: &[u8], prdt: &[(u64, u32)]) -> u32 {
    let mut done = 0usize;
    for &(addr, len) in prdt {
        if done >= data.len() {
            break;
        }
        let n = (len as usize).min(data.len() - done);
        if mem.write_slice(&data[done..done + n], GuestAddress(addr)).is_err() {
            break;
        }
        done += n;
    }
    done as u32
}

#[derive(Default)]
struct Port {
    clb: u64,
    fb: u64,
    is: u32,
    ie: u32,
    cmd: u32,
    tfd: u32,
    sig: u32,
    sctl: u32,
    serr: u32,
    ci: u32,
    /// The slot whose I/O the worker is doing.
    busy: u32,
    /// Bumped by resets, so late completions are dropped.
    gen: u64,
    /// The device's signature FIS hasn't been delivered yet.
    sig_pending: bool,
}

pub struct Ahci {
    config: ConfigSpace,
    mem: GuestMemoryMmap,
    line: Arc<LevelIrq>,
    ghc: u32,
    is: u32,
    ports: Vec<Port>,
    drives: Vec<Drive>,
    last_report: Instant,
    reported: (u64, u64),
    diag: Diag,
    media_listener: Option<MediaListener>,
    /// The I/O worker (None: I/O is done in place, as in tests).
    worker: Option<std::sync::mpsc::Sender<Job>>,
}

/// Counters and first-sight logging, for working out where a guest's driver
/// gives up.
#[derive(Default)]
struct Diag {
    seen: std::collections::HashSet<(usize, u16)>,
    config_seen: std::collections::HashSet<u64>,
    lines: u32,
    commands: u64,
    errors: u64,
    irqs: u64,
    /// Register accesses, to show whether a driver is talking to us at all.
    regs: u64,
    resets: u64,
    last: (u64, u64, u64, u64),
}

impl Diag {
    const MAX_LINES: u32 = 300;

    fn event(&mut self, msg: impl FnOnce() -> String) {
        if self.lines < Self::MAX_LINES {
            self.lines += 1;
            log::info!("SATA: {}", msg());
        }
    }

    /// Log the first time each port sees each command and outcome.
    fn command(&mut self, port: usize, code: u16, what: &str, ok: bool) {
        self.commands += 1;
        if !ok {
            self.errors += 1;
        }
        let key = (port, code | if ok { 0 } else { 0x8000 });
        if self.seen.insert(key) {
            self.event(|| {
                format!(
                    "port {port}: {what} {:#04x} {}",
                    code & 0xff,
                    if ok { "ok" } else { "FAILED" }
                )
            });
        }
    }
}

impl Ahci {
    pub fn new(drives: Vec<Drive>, mem: GuestMemoryMmap, line: Arc<LevelIrq>) -> Self {
        assert!(!drives.is_empty() && drives.len() <= MAX_PORTS);
        // Mass storage, SATA, AHCI 1.0.
        let mut config = ConfigSpace::new(0x8086, 0x2922, 0x01_0601, 0x02, (0x1af4, 0x1100));
        config.add_mem_bar(ABAR, ABAR_SIZE);
        // PCI power management, D0 only.
        config.add_capability(&[0x01, 0, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let mut s = Self {
            config,
            mem,
            line,
            ghc: GHC_AE,
            is: 0,
            ports: drives.iter().map(|_| Port::default()).collect(),
            drives,
            last_report: Instant::now(),
            reported: (0, 0),
            diag: Diag::default(),
            media_listener: None,
            worker: None,
        };
        s.reset();
        s
    }

    /// Do disk and DVD I/O on a thread of its own from now on.
    pub fn start_worker(this: &Arc<std::sync::Mutex<Ahci>>) {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        let me = Arc::downgrade(this);
        let mem = this.lock().unwrap().mem.clone();
        let spawned = std::thread::Builder::new().name("sata-io".into()).spawn(move || {
            for job in rx {
                let moved = do_io(&mem, &job);
                let Some(a) = me.upgrade() else { return };
                a.lock().unwrap().finish(job, moved);
            }
        });
        match spawned {
            Ok(_) => this.lock().unwrap().worker = Some(tx),
            Err(e) => log::warn!("SATA: no I/O thread ({e}); disk I/O runs on the vCPUs"),
        }
    }

    /// Called whenever the guest ejects a disc itself.
    pub fn set_media_listener(&mut self, l: MediaListener) {
        self.media_listener = Some(l);
    }

    /// The DVD drives: (port, disc image or None when empty).
    pub fn dvd_drives(&self) -> Vec<(usize, Option<PathBuf>)> {
        self.drives
            .iter()
            .enumerate()
            .filter(|(_, d)| d.is_dvd())
            .map(|(i, d)| (i, d.media().map(Path::to_path_buf)))
            .collect()
    }

    /// Insert `path` into the DVD drive on `port`, or eject with None.
    pub fn change_media(&mut self, port: usize, path: Option<&Path>) -> std::io::Result<()> {
        let d = self
            .drives
            .get_mut(port)
            .filter(|d| d.is_dvd())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("there's no DVD drive on port {port}"),
                )
            })?;
        d.change_media(path)?;
        match path {
            Some(p) => log::info!("SATA port {port}: DVD now holds {}", p.display()),
            None => log::info!("SATA port {port}: DVD ejected"),
        }
        Ok(())
    }

    /// Does the controller want its INTx line asserted?
    pub fn interrupt_pending(&self) -> bool {
        self.ghc & GHC_IE != 0 && self.is != 0
    }

    fn reset(&mut self) {
        self.diag.resets += 1;
        let n = self.diag.resets;
        self.diag.event(|| format!("controller reset #{n}"));
        self.ghc = GHC_AE;
        self.is = 0;
        for i in 0..self.ports.len() {
            let gen = self.ports[i].gen + 1;
            self.ports[i] = Port { gen, ..Port::default() };
            self.reset_port(i);
        }
    }

    fn reset_port(&mut self, i: usize) {
        let atapi = self.drives[i].atapi;
        let p = &mut self.ports[i];
        p.tfd = (1 << 8) | ST_OK as u32;
        p.sig = if atapi { SIG_ATAPI } else { SIG_ATA };
        p.ci = 0;
        p.busy = 0;
        p.gen += 1;
        p.sig_pending = true;
        self.post_signature(i);
    }

    fn post_signature(&mut self, i: usize) {
        if !self.ports[i].sig_pending || self.ports[i].cmd & CMD_FRE == 0 {
            return;
        }
        self.ports[i].sig_pending = false;
        let sig = self.ports[i].sig;
        let mut fis = [0u8; 20];
        fis[0] = 0x34;
        fis[2] = ST_OK;
        fis[3] = 0x01;
        fis[4] = (sig >> 8) as u8; // LBA low
        fis[5] = (sig >> 16) as u8; // LBA mid
        fis[6] = (sig >> 24) as u8; // LBA high
        fis[12] = sig as u8; // count
        let _ = self
            .mem
            .write_slice(&fis, GuestAddress(self.ports[i].fb + RFIS_D2H));
        self.ports[i].is |= IS_DHRS;
        self.update_irq();
    }

    /// IS is a level: the ports with an enabled interrupt pending. Drivers
    /// clear IS and PxIS in either order, so IS is recomputed rather than
    /// latched, or a bit could stay set with nothing behind it and the line
    /// would never drop.
    fn update_irq(&mut self) {
        let was = self.interrupt_pending();
        self.is = 0;
        for (i, p) in self.ports.iter().enumerate() {
            if p.is & p.ie != 0 {
                self.is |= 1 << i;
            }
        }
        if self.interrupt_pending() && !was {
            self.diag.irqs += 1;
            self.line.raise();
        }
    }

    fn read_reg(&mut self, off: u64) -> u32 {
        self.diag.regs += 1;
        self.report();
        if off < 0x100 {
            let n = self.ports.len() as u32;
            return match off {
                // 64-bit, AHCI-only, Gen 3, 32 command slots.
                CAP => (1 << 31) | (1 << 18) | (3 << 20) | (31 << 8) | (n - 1),
                GHC => self.ghc,
                IS => self.is,
                PI => (1 << n) - 1,
                VS => 0x0001_0300,
                _ => 0,
            };
        }
        let (i, r) = (((off - 0x100) / 0x80) as usize, (off - 0x100) % 0x80);
        let Some(p) = self.ports.get(i) else { return 0 };
        match r {
            P_CLB => p.clb as u32,
            P_CLBU => (p.clb >> 32) as u32,
            P_FB => p.fb as u32,
            P_FBU => (p.fb >> 32) as u32,
            P_IS => p.is,
            P_IE => p.ie,
            P_CMD => {
                let mut c = p.cmd | CMD_SUD | CMD_POD;
                if c & CMD_ST != 0 {
                    c |= CMD_CR;
                }
                if c & CMD_FRE != 0 {
                    c |= CMD_FR;
                }
                c
            }
            P_TFD => p.tfd,
            P_SIG => p.sig,
            // Device present, Gen 2, active.
            P_SSTS => {
                if p.sctl & 0xf == 1 {
                    0
                } else {
                    0x123
                }
            }
            P_SCTL => p.sctl,
            P_SERR => p.serr,
            P_SACT => 0,
            P_CI => p.ci,
            _ => 0,
        }
    }

    fn write_reg(&mut self, off: u64, v: u32) {
        if off < 0x100 {
            match off {
                GHC => {
                    if v & GHC_HR != 0 {
                        self.reset();
                        return;
                    }
                    if (self.ghc ^ v) & GHC_IE != 0 {
                        let on = v & GHC_IE != 0;
                        self.diag.event(|| {
                            format!("interrupts {}", if on { "enabled" } else { "disabled" })
                        });
                    }
                    self.ghc = GHC_AE | (v & GHC_IE);
                    self.update_irq();
                }
                IS => self.update_irq(),
                _ => {}
            }
            return;
        }
        let (i, r) = (((off - 0x100) / 0x80) as usize, (off - 0x100) % 0x80);
        if i >= self.ports.len() {
            return;
        }
        let p = &mut self.ports[i];
        match r {
            P_CLB => p.clb = (p.clb & !0xffff_ffff) | (v & !0x3ff) as u64,
            P_CLBU => p.clb = (p.clb & 0xffff_ffff) | (v as u64) << 32,
            P_FB => p.fb = (p.fb & !0xffff_ffff) | (v & !0xff) as u64,
            P_FBU => p.fb = (p.fb & 0xffff_ffff) | (v as u64) << 32,
            P_IS => {
                p.is &= !v;
                self.update_irq();
            }
            P_IE => {
                p.ie = v & 0xfdc0_007f;
                self.update_irq();
            }
            P_CMD => {
                let old = p.cmd;
                let p = &mut self.ports[i];
                p.cmd = (old & !CMD_WRITABLE) | (v & CMD_WRITABLE);
                if v & CMD_CLO != 0 {
                    p.tfd &= !0x88; // clear BSY and DRQ
                }
                if old & CMD_ST != 0 && p.cmd & CMD_ST == 0 {
                    p.ci = 0;
                    p.busy = 0;
                    p.gen += 1;
                }
                if p.cmd & CMD_FRE != 0 {
                    self.post_signature(i);
                }
            }
            P_SCTL => {
                let was_reset = p.sctl & 0xf == 1;
                p.sctl = v & 0xfff;
                if was_reset && v & 0xf != 1 {
                    self.diag
                        .event(|| format!("port {i}: link reset (COMRESET)"));
                    self.reset_port(i);
                }
            }
            P_SERR => p.serr &= !v,
            P_CI if p.cmd & CMD_ST != 0 => {
                p.ci |= v;
                self.run_commands(i);
            }
            _ => {}
        }
    }

    fn run_commands(&mut self, i: usize) {
        // One at a time per port, in order; while the worker has one, the
        // rest wait for it.
        while self.ports[i].ci != 0 && self.ports[i].busy == 0 {
            let slot = self.ports[i].ci.trailing_zeros();
            match self.run_slot(i, slot) {
                Some(true) => self.ports[i].ci &= !(1 << slot),
                Some(false) => self.ports[i].busy |= 1 << slot,
                None => return,
            }
        }
    }

    /// The worker finished a job: complete its command.
    fn finish(&mut self, job: Job, moved: Option<u32>) {
        let i = job.port;
        if self.ports[i].gen != job.gen {
            return; // reset since: the guest has forgotten it
        }
        self.ports[i].busy &= !(1 << job.slot);
        let outcome = self.io_outcome(i, &job.req, moved);
        let ok = matches!(outcome, Outcome::Ok { .. });
        self.diag.command(i, job.code, if job.code & 0x100 != 0 { "SCSI" } else { "ATA" }, ok);
        self.complete(i, job.hdr_addr, outcome);
        self.report();
        if ok {
            self.ports[i].ci &= !(1 << job.slot);
            self.run_commands(i);
        }
    }

    /// What finished I/O means for the task file (and counters).
    fn io_outcome(&mut self, i: usize, req: &IoReq, moved: Option<u32>) -> Outcome {
        match (moved, &req.op) {
            (Some(bytes), op) => {
                match op {
                    IoOp::Read { len, .. } => self.drives[i].read_bytes += *len as u64,
                    IoOp::Write { data, .. } => self.drives[i].written_bytes += data.len() as u64,
                    IoOp::Flush => {}
                }
                if req.atapi {
                    self.drives[i].sense = (0, 0, 0);
                }
                Outcome::Ok { bytes, pio_in: req.pio }
            }
            (None, _) if req.atapi => self.check_condition(i, 3, 0x11, 0),
            (None, _) => Outcome::Err(ST_OK | ST_ERR, 0x40), // UNC
        }
    }

    /// Execute command slot `slot`. Some(true): done; Some(false): handed
    /// to the I/O worker; None: failed (CI stays set).
    fn run_slot(&mut self, i: usize, slot: u32) -> Option<bool> {
        let hdr_addr = self.ports[i].clb + slot as u64 * 32;
        let mut hdr = [0u8; 16];
        self.mem.read_slice(&mut hdr, GuestAddress(hdr_addr)).ok()?;
        let dw0 = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let prdtl = (dw0 >> 16) as usize;
        let ctba = u64::from_le_bytes(hdr[8..16].try_into().unwrap()) & !0x7f;
        let mut table = [0u8; 0x80];
        self.mem.read_slice(&mut table, GuestAddress(ctba)).ok()?;
        let mut prdt = Vec::with_capacity(prdtl);
        for k in 0..prdtl {
            let mut e = [0u8; 16];
            self.mem
                .read_slice(&mut e, GuestAddress(ctba + 0x80 + k as u64 * 16))
                .ok()?;
            let addr = u64::from_le_bytes(e[0..8].try_into().unwrap()) & !1;
            let len = (u32::from_le_bytes(e[12..16].try_into().unwrap()) & 0x3f_ffff) + 1;
            prdt.push((addr, len));
        }
        let cfis = &table[0..20];
        if cfis[0] != 0x27 || cfis[1] & 0x80 == 0 {
            // Not a command (e.g. a device-control FIS for soft reset).
            if cfis[0] == 0x27 && cfis[15] & 0x04 == 0 {
                // SRST released: the device answers with its signature.
                self.ports[i].sig_pending = true;
                self.post_signature(i);
            }
            self.complete(
                i,
                hdr_addr,
                Outcome::Ok {
                    bytes: 0,
                    pio_in: false,
                },
            );
            return Some(true);
        }
        let acmd: [u8; 16] = table[0x40..0x50].try_into().unwrap();
        let code = if cfis[2] == 0xa0 { 0x100 | acmd[0] as u16 } else { cfis[2] as u16 };
        let mut outcome = self.execute(i, cfis.try_into().unwrap(), &acmd, &prdt);
        if let Outcome::Io(req) = outcome {
            let job = Job { port: i, slot, hdr_addr, gen: self.ports[i].gen, code, prdt, req };
            match &self.worker {
                Some(w) => match w.send(job) {
                    Ok(()) => return Some(false),
                    // The worker's gone: do it here.
                    Err(std::sync::mpsc::SendError(job)) => {
                        let moved = do_io(&self.mem, &job);
                        outcome = self.io_outcome(i, &job.req, moved);
                    }
                },
                None => {
                    let moved = do_io(&self.mem, &job);
                    outcome = self.io_outcome(i, &job.req, moved);
                }
            }
        }
        let ok = matches!(outcome, Outcome::Ok { .. });
        self.diag.command(i, code, if code & 0x100 != 0 { "SCSI" } else { "ATA" }, ok);
        self.complete(i, hdr_addr, outcome);
        self.report();
        ok.then_some(true)
    }

    fn complete(&mut self, i: usize, hdr_addr: u64, outcome: Outcome) {
        let (status, error, bytes, pio_in) = match outcome {
            Outcome::Ok { bytes, pio_in } => (ST_OK, 0u8, bytes, pio_in),
            Outcome::Err(s, e) => (s, e, 0, false),
            Outcome::Io(_) => unreachable!("I/O is finished before completing"),
        };
        let _ = self.mem.write_obj(bytes, GuestAddress(hdr_addr + 4));
        let p = &mut self.ports[i];
        p.tfd = (error as u32) << 8 | status as u32;
        if p.cmd & CMD_FRE != 0 {
            if pio_in {
                let mut fis = [0u8; 20];
                fis[0] = 0x5f;
                fis[1] = 0x60; // device to host, interrupt
                fis[2] = status;
                fis[15] = status;
                fis[16..18].copy_from_slice(&(bytes.min(0xffff) as u16).to_le_bytes());
                let _ = self.mem.write_slice(&fis, GuestAddress(p.fb + RFIS_PIO));
                p.is |= IS_PSS;
            }
            let mut fis = [0u8; 20];
            fis[0] = 0x34;
            fis[1] = 0x40; // interrupt
            fis[2] = status;
            fis[3] = error;
            let _ = self.mem.write_slice(&fis, GuestAddress(p.fb + RFIS_D2H));
        }
        p.is |= IS_DHRS;
        if status & ST_ERR != 0 {
            p.is |= IS_TFES;
        }
        self.update_irq();
    }

    fn execute(&mut self, i: usize, f: &[u8; 20], acmd: &[u8; 16], prdt: &[(u64, u32)]) -> Outcome {
        let cmd = f[2];
        let lba48 = (f[4] as u64)
            | (f[5] as u64) << 8
            | (f[6] as u64) << 16
            | (f[8] as u64) << 24
            | (f[9] as u64) << 32
            | (f[10] as u64) << 40;
        let lba28 =
            (f[4] as u64) | (f[5] as u64) << 8 | (f[6] as u64) << 16 | ((f[7] & 0xf) as u64) << 24;
        let count48 = match u16::from_le_bytes([f[12], f[13]]) {
            0 => 65536,
            n => n as u64,
        };
        let count28 = match f[12] {
            0 => 256,
            n => n as u64,
        };
        let abort = Outcome::Err(ST_OK | ST_ERR, ERR_ABRT);
        let atapi = self.drives[i].atapi;
        match (cmd, atapi) {
            (0xec, false) | (0xa1, true) => {
                let id = self.drives[i].identify();
                Outcome::Ok {
                    bytes: self.scatter(&id, prdt),
                    pio_in: true,
                }
            }
            // IDENTIFY DEVICE to a packet device aborts, with its signature.
            (0xec, true) => {
                self.ports[i].sig = SIG_ATAPI;
                abort
            }
            (0x25, false) => self.disk_read(i, lba48, count48, prdt),
            (0xc8, false) | (0x20, false) => self.disk_read(i, lba28, count28, prdt),
            (0x35, false) => self.disk_write(i, lba48, count48, prdt),
            (0xca, false) | (0x30, false) => self.disk_write(i, lba28, count28, prdt),
            (0xe7, false) | (0xea, false) => match &self.drives[i].file {
                Some(f) => Outcome::Io(IoReq { file: f.clone(), op: IoOp::Flush, pio: false, atapi: false }),
                None => Outcome::Ok {
                    bytes: 0,
                    pio_in: false,
                },
            },
            // SET FEATURES, SET MULTIPLE, IDLE/STANDBY, READ VERIFY, NOP-ish.
            (0xef | 0xc6 | 0xe0 | 0xe1 | 0xe2 | 0xe3 | 0x40 | 0x42 | 0x91, _) => Outcome::Ok {
                bytes: 0,
                pio_in: false,
            },
            // CHECK POWER MODE: active.
            (0xe5, _) => Outcome::Ok {
                bytes: 0,
                pio_in: false,
            },
            (0x08, true) => {
                self.ports[i].sig_pending = true;
                self.post_signature(i);
                Outcome::Ok {
                    bytes: 0,
                    pio_in: false,
                }
            }
            (0xa0, true) => self.packet(i, acmd, f[3] & 1 == 0, prdt),
            _ => {
                log::debug!("AHCI port {i}: unsupported ATA command {cmd:#04x}");
                abort
            }
        }
    }

    fn prdt_capacity(prdt: &[(u64, u32)]) -> u64 {
        prdt.iter().map(|e| e.1 as u64).sum()
    }

    /// Scatter `data` into the PRDT. Returns bytes moved.
    fn scatter(&self, data: &[u8], prdt: &[(u64, u32)]) -> u32 {
        scatter_into(&self.mem, data, prdt)
    }

    fn gather(&self, len: usize, prdt: &[(u64, u32)]) -> Option<Vec<u8>> {
        let mut out = vec![0u8; len];
        let mut done = 0usize;
        for &(addr, l) in prdt {
            if done >= len {
                break;
            }
            let n = (l as usize).min(len - done);
            self.mem
                .read_slice(&mut out[done..done + n], GuestAddress(addr))
                .ok()?;
            done += n;
        }
        (done == len).then_some(out)
    }

    fn disk_read(&mut self, i: usize, lba: u64, count: u64, prdt: &[(u64, u32)]) -> Outcome {
        let bytes = count * SECTOR;
        if lba + count > self.drives[i].blocks
            || bytes > MAX_XFER
            || bytes > Self::prdt_capacity(prdt)
        {
            return Outcome::Err(ST_OK | ST_ERR, ERR_ABRT | 0x10);
        }
        match &self.drives[i].file {
            Some(f) => Outcome::Io(IoReq {
                file: f.clone(),
                op: IoOp::Read { offset: lba * SECTOR, len: bytes as usize },
                pio: false,
                atapi: false,
            }),
            None => Outcome::Err(ST_OK | ST_ERR, 0x40), // UNC
        }
    }

    fn disk_write(&mut self, i: usize, lba: u64, count: u64, prdt: &[(u64, u32)]) -> Outcome {
        let bytes = count * SECTOR;
        let d = &self.drives[i];
        if d.read_only || lba + count > d.blocks || bytes > MAX_XFER {
            return Outcome::Err(ST_OK | ST_ERR, ERR_ABRT | 0x10);
        }
        let Some(buf) = self.gather(bytes as usize, prdt) else {
            return Outcome::Err(ST_OK | ST_ERR, ERR_ABRT);
        };
        match &self.drives[i].file {
            Some(f) => Outcome::Io(IoReq {
                file: f.clone(),
                op: IoOp::Write { offset: lba * SECTOR, data: buf },
                pio: false,
                atapi: false,
            }),
            None => Outcome::Err(ST_OK | ST_ERR, 0x40),
        }
    }

    // ---- ATAPI (SCSI MMC over PACKET) ----

    fn check_condition(&mut self, i: usize, key: u8, asc: u8, ascq: u8) -> Outcome {
        self.drives[i].sense = (key, asc, ascq);
        Outcome::Err(ST_DRDY | ST_ERR, key << 4)
    }

    fn packet(&mut self, i: usize, cdb: &[u8; 16], pio: bool, prdt: &[(u64, u32)]) -> Outcome {
        let op = cdb[0];
        let blocks = self.drives[i].blocks;
        let be16 = |o: usize| u16::from_be_bytes([cdb[o], cdb[o + 1]]) as usize;
        let be32 = |o: usize| u32::from_be_bytes(cdb[o..o + 4].try_into().unwrap()) as u64;
        let present = self.drives[i].file.is_some();
        // Commands that report on the drive rather than the disc go through
        // whatever the tray holds; the rest first hear about a disc change,
        // then fail while the drive is empty.
        let about_drive = matches!(
            op,
            0x03 | 0x12 | 0x46 | 0x4a | 0x1a | 0x5a | 0x1e | 0x1b | 0xbd | 0xbb
        );
        if !about_drive {
            if std::mem::take(&mut self.drives[i].attention) {
                return self.check_condition(i, 6, 0x28, 0); // medium may have changed
            }
            if !present {
                return self.check_condition(i, 2, 0x3a, 0); // medium not present
            }
        }
        let reply: Vec<u8> = match op {
            0x1b if cdb[4] & 3 == 2 => {
                // START STOP UNIT with eject: Windows' "Eject".
                if present {
                    let _ = self.drives[i].change_media(None);
                    self.drives[i].attention = false;
                    self.diag
                        .event(|| format!("port {i}: the guest ejected the disc"));
                    if let Some(l) = &self.media_listener {
                        l(i, None);
                    }
                }
                vec![]
            }
            0x00 | 0x1e | 0x1b | 0xbb | 0xb6 | 0x35 => vec![], // TUR, lock, start/stop, speed, streaming, sync
            0x03 => {
                let (k, a, q) = std::mem::take(&mut self.drives[i].sense);
                let mut s = vec![0u8; 18];
                s[0] = 0x70;
                s[2] = k;
                s[7] = 10;
                s[12] = a;
                s[13] = q;
                s.truncate(cdb[4] as usize);
                s
            }
            0x12 if cdb[1] & 1 != 0 => {
                // Vital product data: only the list of pages, which is empty.
                if cdb[2] != 0 {
                    return self.check_condition(i, 5, 0x24, 0);
                }
                vec![0x05, 0x00, 0x00, 0x01, 0x00]
            }
            0x12 => {
                let mut d = vec![0u8; 36];
                d[0] = 0x05; // CD/DVD
                d[1] = 0x80; // removable
                d[2] = 0x05;
                d[3] = 0x32;
                d[4] = 31;
                d[8..16].copy_from_slice(b"GUESTWRT");
                d[16..32].copy_from_slice(b"Virtual DVD-ROM ");
                d[32..36].copy_from_slice(b"1.0 ");
                d.truncate(be16(3).min(36));
                d
            }
            0x25 => {
                let mut d = ((blocks.max(1) - 1) as u32).to_be_bytes().to_vec();
                d.extend_from_slice(&(CD_SECTOR as u32).to_be_bytes());
                d
            }
            0x28 | 0xa8 | 0xbe => {
                let lba = be32(2);
                let count = match op {
                    0x28 => be16(7) as u64,
                    0xa8 => be32(6),
                    _ => (cdb[6] as u64) << 16 | (cdb[7] as u64) << 8 | cdb[8] as u64,
                };
                if op == 0xbe && cdb[9] & 0xf8 != 0x10 && count != 0 {
                    // READ CD for anything but plain user data.
                    return self.check_condition(i, 5, 0x24, 0);
                }
                if lba + count > blocks {
                    return self.check_condition(i, 5, 0x21, 0);
                }
                let bytes = count * CD_SECTOR;
                if bytes > MAX_XFER || bytes > Self::prdt_capacity(prdt) {
                    return self.check_condition(i, 5, 0x24, 0);
                }
                let Some(f) = &self.drives[i].file else {
                    return self.check_condition(i, 3, 0x11, 0);
                };
                return Outcome::Io(IoReq {
                    file: f.clone(),
                    op: IoOp::Read { offset: lba * CD_SECTOR, len: bytes as usize },
                    pio,
                    atapi: true,
                });
            }
            0x43 => match self.read_toc(cdb, blocks) {
                Some(d) => d,
                None => return self.check_condition(i, 5, 0x24, 0),
            },
            0x46 => Self::get_configuration(cdb, present),
            0x4a => {
                if cdb[1] & 1 == 0 {
                    return self.check_condition(i, 5, 0x24, 0);
                }
                if cdb[4] & 0x10 != 0 {
                    // Media class: any change since last asked, and whether
                    // there's a disc.
                    let event = std::mem::take(&mut self.drives[i].media_event);
                    vec![
                        0,
                        6,
                        0x04,
                        0x10,
                        event,
                        if present { 0x02 } else { 0x00 },
                        0,
                        0,
                    ]
                } else {
                    vec![0, 2, 0x80, 0x10]
                }
            }
            0x51 => {
                let mut d = vec![0u8; 34];
                d[1] = 32;
                d[2] = 0x0e; // complete session, finalised disc
                d[3] = 1;
                d[4] = 1;
                d[5] = 1;
                d[6] = 1;
                d
            }
            0x5a | 0x1a => match Self::mode_sense(cdb) {
                Some(d) => d,
                None => return self.check_condition(i, 5, 0x24, 0),
            },
            0xad => {
                if cdb[7] != 0 {
                    return self.check_condition(i, 5, 0x24, 0);
                }
                // Physical format: DVD-ROM, 120 mm, one embossed layer.
                let mut d = vec![0u8; 4 + 2048];
                d[0..2].copy_from_slice(&(2048u16 + 2).to_be_bytes());
                d[4] = 0x01;
                d[5] = 0x0f;
                d[6] = 0x01;
                d[8..12].copy_from_slice(&0x0003_0000u32.to_be_bytes());
                d[12..16]
                    .copy_from_slice(&((0x0003_0000 + blocks.max(1) - 1) as u32).to_be_bytes());
                d
            }
            0xbd => vec![0, 0, 0, 0, 0, 0, 0, 0],
            _ => {
                log::debug!("ATAPI port {i}: unsupported command {op:#04x}");
                return self.check_condition(i, 5, 0x20, 0);
            }
        };
        self.drives[i].sense = (0, 0, 0);
        // Pad to what the driver set up: some (OVMF) expect the full count.
        let cap = Self::prdt_capacity(prdt).min(0x10000) as usize;
        let mut data = reply;
        let alloc = match op {
            0x43 | 0x46 | 0x4a | 0x51 | 0x5a | 0xad => be16(7),
            0x1a => cdb[4] as usize,
            _ => usize::MAX,
        };
        data.truncate(alloc);
        if data.len() < cap && !data.is_empty() {
            data.resize(cap.min(alloc), 0);
        }
        Outcome::Ok {
            bytes: self.scatter(&data, prdt),
            pio_in: pio && !data.is_empty(),
        }
    }

    fn read_toc(&self, cdb: &[u8; 16], blocks: u64) -> Option<Vec<u8>> {
        let msf = cdb[1] & 2 != 0;
        let format = cdb[2] & 0xf;
        let addr = |lba: u64| -> [u8; 4] {
            if msf {
                let l = lba + 150;
                [0, (l / 4500) as u8, (l / 75 % 60) as u8, (l % 75) as u8]
            } else {
                (lba as u32).to_be_bytes()
            }
        };
        let mut d = vec![0, 0, 1, 1];
        match format {
            0 => {
                if cdb[6] <= 1 {
                    d.extend_from_slice(&[0, 0x14, 1, 0]);
                    d.extend_from_slice(&addr(0));
                }
                d.extend_from_slice(&[0, 0x14, 0xaa, 0]);
                d.extend_from_slice(&addr(blocks));
            }
            1 => {
                d.extend_from_slice(&[0, 0x14, 1, 0]);
                d.extend_from_slice(&addr(0));
            }
            _ => return None,
        }
        let len = (d.len() - 2) as u16;
        d[0..2].copy_from_slice(&len.to_be_bytes());
        Some(d)
    }

    fn get_configuration(cdb: &[u8; 16], present: bool) -> Vec<u8> {
        let rt = cdb[1] & 3;
        let start = u16::from_be_bytes([cdb[2], cdb[3]]);
        let features: [(u16, Vec<u8>); 5] = [
            (
                0x0000,
                vec![0x00, 0x10, present as u8, 0x00, 0x00, 0x08, 0x00, 0x00],
            ), // DVD-ROM (current if loaded), CD-ROM
            (0x0001, vec![0, 0, 0, 2, 1, 0, 0, 0]), // core: ATAPI, DBE
            (0x0003, vec![0x29, 0, 0, 0]),          // removable: tray, eject, lock
            (0x0010, {
                let mut v = (CD_SECTOR as u32).to_be_bytes().to_vec();
                v.extend_from_slice(&[0, 1, 0, 0]);
                v
            }),
            (0x001f, vec![0, 0, 0, 0]), // DVD read
        ];
        let mut d = vec![0u8; 8];
        if present {
            d[6..8].copy_from_slice(&0x0010u16.to_be_bytes());
        }
        for (code, body) in features {
            let wanted = match rt {
                2 => code == start,
                _ => code >= start,
            };
            if !wanted {
                continue;
            }
            d.extend_from_slice(&code.to_be_bytes());
            // Version/persistent/current.
            d.push(match code {
                0x0001 => 0x0b,
                0x0010 | 0x001f => 0x01,
                _ => 0x03,
            });
            d.push(body.len() as u8);
            d.extend_from_slice(&body);
        }
        let len = (d.len() - 4) as u32;
        d[0..4].copy_from_slice(&len.to_be_bytes());
        d
    }

    fn mode_sense(cdb: &[u8; 16]) -> Option<Vec<u8>> {
        let page = cdb[2] & 0x3f;
        // CD/DVD capabilities and mechanical status (0x2A).
        let caps: Vec<u8> = vec![
            0x2a, 0x12, 0x3b, 0x00, 0x71, 0x00, 0x29, 0x00, 0x02, 0xc2, 0x00, 0x02, 0x00, 0x00,
            0x02, 0xc2, 0x00, 0x00, 0x00, 0x00,
        ];
        let errors: Vec<u8> = vec![0x01, 0x06, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00];
        let body = match page {
            0x2a => caps,
            0x01 => errors,
            0x3f => [errors, caps].concat(),
            _ => return None,
        };
        let six = cdb[0] == 0x1a;
        let mut d = if six { vec![0u8; 4] } else { vec![0u8; 8] };
        d.extend_from_slice(&body);
        if six {
            d[0] = (d.len() - 1) as u8;
        } else {
            let len = (d.len() - 2) as u16;
            d[0..2].copy_from_slice(&len.to_be_bytes());
        }
        Some(d)
    }

    fn report(&mut self) {
        if self.last_report.elapsed().as_secs() < 10 {
            return;
        }
        let totals = self
            .drives
            .iter()
            .fold((0, 0), |a, d| (a.0 + d.read_bytes, a.1 + d.written_bytes));
        let counts = (
            self.diag.commands,
            self.diag.errors,
            self.diag.irqs,
            self.diag.regs,
        );
        if totals == self.reported && counts == self.diag.last {
            return;
        }
        self.last_report = Instant::now();
        self.reported = totals;
        self.diag.last = counts;
        log::info!(
            "health: SATA – {} commands, {} failed, {} interrupts, {} register reads; GHC {:#x} IS {:#x}",
            counts.0, counts.1, counts.2, counts.3, self.ghc, self.is
        );
        for (i, (d, p)) in self.drives.iter().zip(&self.ports).enumerate() {
            log::info!(
                "health: SATA port {i} {} – {:.1} MB read, {:.1} MB written; CMD {:#x} IS {:#x} IE {:#x} CI {:#x} TFD {:#x}",
                d.name,
                d.read_bytes as f64 / 1e6,
                d.written_bytes as f64 / 1e6,
                p.cmd, p.is, p.ie, p.ci, p.tfd
            );
        }
    }
}

impl PciDevice for Ahci {
    fn config(&self) -> &ConfigSpace {
        &self.config
    }
    fn config_mut(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }
    fn config_written(&mut self, reg: usize) {
        // How the guest's PCI driver sets us up: command register and ABAR.
        let (cmd, abar) = (self.config.read(1) & 0xffff, self.config.read(4 + ABAR));
        let key = (cmd as u64) << 32 | abar as u64;
        if reg <= 15 && self.diag.config_seen.insert(key) {
            self.diag
                .event(|| format!("PCI command {cmd:#06x}, ABAR {abar:#010x}"));
        }
    }
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        if bar != ABAR {
            data.fill(0xff);
            return;
        }
        let mut off = offset & !3;
        let mut bytes = Vec::with_capacity(8);
        while bytes.len() < (offset - off) as usize + data.len() {
            bytes.extend_from_slice(&self.read_reg(off).to_le_bytes());
            off += 4;
        }
        let s = (offset & 3) as usize;
        data.copy_from_slice(&bytes[s..s + data.len()]);
    }
    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
        if bar != ABAR || offset & 3 != 0 {
            return;
        }
        for (k, chunk) in data.chunks(4).enumerate() {
            let mut v = [0u8; 4];
            v[..chunk.len()].copy_from_slice(chunk);
            if chunk.len() < 4 {
                // Sub-dword write: keep the other bytes.
                let cur = self.read_reg(offset + k as u64 * 4).to_le_bytes();
                v[chunk.len()..].copy_from_slice(&cur[chunk.len()..]);
            }
            self.write_reg(offset + k as u64 * 4, u32::from_le_bytes(v));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_memory::GuestMemoryMmap;

    const CLB: u64 = 0x10000;
    const FB: u64 = 0x11000;
    const CT: u64 = 0x12000;
    const BUF: u64 = 0x20000;

    fn setup(atapi: bool, len: u64) -> (Ahci, GuestMemoryMmap, tempfile::NamedTempFile) {
        let f = tempfile::NamedTempFile::new().unwrap();
        let mut data = vec![0u8; len as usize];
        for (k, b) in data.iter_mut().enumerate() {
            *b = (k / 512) as u8;
        }
        std::fs::write(f.path(), &data).unwrap();
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x100000)]).unwrap();
        let drive = Drive::open(f.path(), false, atapi, 0).unwrap();
        let mut a = Ahci::new(vec![drive], mem.clone(), Arc::new(LevelIrq::disconnected()));
        a.write_reg(0x100 + P_CLB, CLB as u32);
        a.write_reg(0x100 + P_FB, FB as u32);
        a.write_reg(0x100 + P_CMD, CMD_FRE | CMD_ST);
        (a, mem, f)
    }

    fn issue(a: &mut Ahci, mem: &GuestMemoryMmap, cfis: [u8; 20], acmd: [u8; 16], len: u32) {
        let mut hdr = [0u8; 32];
        hdr[0] = 5;
        hdr[2] = 1;
        hdr[8..16].copy_from_slice(&CT.to_le_bytes());
        mem.write_slice(&hdr, GuestAddress(CLB)).unwrap();
        mem.write_slice(&cfis, GuestAddress(CT)).unwrap();
        mem.write_slice(&acmd, GuestAddress(CT + 0x40)).unwrap();
        let mut prd = [0u8; 16];
        prd[0..8].copy_from_slice(&BUF.to_le_bytes());
        prd[12..16].copy_from_slice(&(len - 1).to_le_bytes());
        mem.write_slice(&prd, GuestAddress(CT + 0x80)).unwrap();
        a.write_reg(0x100 + P_CI, 1);
    }

    #[test]
    fn disk_identify_and_read() {
        let (mut a, mem, _f) = setup(false, 1 << 20);
        assert_eq!(a.read_reg(0x100 + P_SIG), SIG_ATA);
        assert_eq!(a.read_reg(0x100 + P_SSTS) & 0xf, 3);
        let mut f = [0u8; 20];
        f[0] = 0x27;
        f[1] = 0x80;
        f[2] = 0xec;
        issue(&mut a, &mem, f, [0; 16], 512);
        assert_eq!(a.read_reg(0x100 + P_CI), 0);
        let total: u32 = mem.read_obj(GuestAddress(BUF + 120)).unwrap();
        assert_eq!(total, 2048);
        assert_eq!(
            mem.read_obj::<u8>(GuestAddress(FB + RFIS_PIO)).unwrap(),
            0x5f
        );
        // READ DMA EXT, LBA 3, 2 sectors.
        f[2] = 0x25;
        f[4] = 3;
        f[12] = 2;
        issue(&mut a, &mem, f, [0; 16], 1024);
        assert_eq!(mem.read_obj::<u8>(GuestAddress(BUF)).unwrap(), 3);
        assert_eq!(mem.read_obj::<u8>(GuestAddress(BUF + 512)).unwrap(), 4);
        assert_eq!(mem.read_obj::<u32>(GuestAddress(CLB + 4)).unwrap(), 1024);
        assert_ne!(a.read_reg(0x100 + P_IS) & IS_DHRS, 0);
    }

    #[test]
    fn io_runs_on_the_worker_and_completes_later() {
        let (a, mem, _f) = setup(false, 1 << 20);
        let a = Arc::new(std::sync::Mutex::new(a));
        Ahci::start_worker(&a);
        let mut f = [0u8; 20];
        f[0] = 0x27;
        f[1] = 0x80;
        // READ DMA EXT, LBA 7, 1 sector.
        f[2] = 0x25;
        f[4] = 7;
        f[12] = 1;
        issue(&mut a.lock().unwrap(), &mem, f, [0; 16], 512);
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while a.lock().unwrap().read_reg(0x100 + P_CI) != 0 {
            assert!(Instant::now() < deadline, "never completed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(mem.read_obj::<u8>(GuestAddress(BUF)).unwrap(), 7);
        assert_ne!(a.lock().unwrap().read_reg(0x100 + P_IS) & IS_DHRS, 0);
        // A reset while the worker has a command: its completion is dropped.
        f[4] = 9;
        {
            let mut g = a.lock().unwrap();
            issue(&mut g, &mem, f, [0; 16], 512);
            g.write_reg(GHC, GHC_HR);
            assert_eq!(g.read_reg(0x100 + P_CI), 0);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(a.lock().unwrap().read_reg(0x100 + P_CI), 0);
    }

    #[test]
    fn disk_write_round_trip() {
        let (mut a, mem, file) = setup(false, 1 << 20);
        mem.write_slice(&[0xab; 512], GuestAddress(BUF)).unwrap();
        let mut f = [0u8; 20];
        f[0] = 0x27;
        f[1] = 0x80;
        f[2] = 0x35;
        f[4] = 7;
        f[12] = 1;
        issue(&mut a, &mem, f, [0; 16], 512);
        let data = std::fs::read(file.path()).unwrap();
        assert!(data[7 * 512..8 * 512].iter().all(|b| *b == 0xab));
    }

    #[test]
    fn unsupported_command_errors_and_restart_recovers() {
        let (mut a, mem, _f) = setup(false, 1 << 20);
        a.write_reg(0x100 + P_IE, u32::MAX);
        a.write_reg(GHC, GHC_IE);
        let mut f = [0u8; 20];
        f[0] = 0x27;
        f[1] = 0x80;
        f[2] = 0x2f; // READ LOG EXT
        issue(&mut a, &mem, f, [0; 16], 512);
        assert_eq!(a.read_reg(0x100 + P_CI), 1);
        assert_ne!(a.read_reg(0x100 + P_IS) & IS_TFES, 0);
        assert!(a.interrupt_pending());
        // Driver recovery: stop, clear errors, restart.
        a.write_reg(0x100 + P_CMD, CMD_FRE);
        assert_eq!(a.read_reg(0x100 + P_CI), 0);
        a.write_reg(0x100 + P_IS, u32::MAX);
        a.write_reg(0x100 + P_CMD, CMD_FRE | CMD_CLO);
        a.write_reg(0x100 + P_CMD, CMD_FRE | CMD_ST);
        f[2] = 0xec;
        issue(&mut a, &mem, f, [0; 16], 512);
        assert_eq!(a.read_reg(0x100 + P_CI), 0);
    }

    #[test]
    fn atapi_inquiry_capacity_read() {
        let (mut a, mem, _f) = setup(true, 64 * 2048);
        assert_eq!(a.read_reg(0x100 + P_SIG), SIG_ATAPI);
        let mut f = [0u8; 20];
        f[0] = 0x27;
        f[1] = 0x80;
        f[2] = 0xa0;
        f[3] = 1; // DMA
        let mut c = [0u8; 16];
        c[0] = 0x12;
        c[4] = 96;
        issue(&mut a, &mem, f, c, 96);
        assert_eq!(mem.read_obj::<u8>(GuestAddress(BUF)).unwrap(), 5);
        c = [0; 16];
        c[0] = 0x25;
        issue(&mut a, &mem, f, c, 8);
        assert_eq!(
            mem.read_obj::<u32>(GuestAddress(BUF)).unwrap(),
            63u32.to_be()
        );
        c = [0; 16];
        c[0] = 0x28;
        c[5] = 2;
        c[8] = 1;
        issue(&mut a, &mem, f, c, 2048);
        // Sector 2 of the CD is bytes 4096.., which the fill pattern marks 8.
        assert_eq!(mem.read_obj::<u8>(GuestAddress(BUF)).unwrap(), 8);
        // Past the end: CHECK CONDITION, then REQUEST SENSE reports it.
        c[5] = 200;
        issue(&mut a, &mem, f, c, 2048);
        assert_ne!(a.read_reg(0x100 + P_TFD) & 1, 0);
        a.write_reg(0x100 + P_CMD, CMD_FRE);
        a.write_reg(0x100 + P_CMD, CMD_FRE | CMD_ST);
        c = [0; 16];
        c[0] = 0x03;
        c[4] = 18;
        issue(&mut a, &mem, f, c, 18);
        assert_eq!(mem.read_obj::<u8>(GuestAddress(BUF + 2)).unwrap(), 5);
        assert_eq!(mem.read_obj::<u8>(GuestAddress(BUF + 12)).unwrap(), 0x21);
    }

    #[test]
    fn atapi_toc_and_configuration() {
        let (mut a, mem, _f) = setup(true, 64 * 2048);
        let mut f = [0u8; 20];
        f[0] = 0x27;
        f[1] = 0x80;
        f[2] = 0xa0;
        let mut c = [0u8; 16];
        c[0] = 0x43;
        c[8] = 100;
        issue(&mut a, &mem, f, c, 100);
        assert_eq!(a.read_reg(0x100 + P_CI), 0);
        assert_eq!(mem.read_obj::<u8>(GuestAddress(BUF + 14)).unwrap(), 0xaa);
        c = [0; 16];
        c[0] = 0x46;
        c[8] = 0xff;
        issue(&mut a, &mem, f, c, 255);
        assert_eq!(
            mem.read_obj::<u16>(GuestAddress(BUF + 6)).unwrap(),
            0x10u16.to_be()
        );
    }

    #[test]
    fn global_status_follows_ports_whatever_the_clearing_order() {
        let (mut a, mem, _f) = setup(false, 1 << 20);
        a.write_reg(0x100 + P_IE, u32::MAX);
        a.write_reg(GHC, GHC_IE);
        let mut f = [0u8; 20];
        f[0] = 0x27;
        f[1] = 0x80;
        f[2] = 0xe7;
        issue(&mut a, &mem, f, [0; 16], 512);
        assert!(a.interrupt_pending());
        // IS first, then PxIS (Windows' order): the line must drop.
        a.write_reg(IS, 1);
        a.write_reg(0x100 + P_IS, u32::MAX);
        assert!(!a.interrupt_pending());
        assert_eq!(a.read_reg(IS), 0);
    }

    #[test]
    fn hba_reset_and_comreset() {
        let (mut a, _mem, _f) = setup(false, 1 << 20);
        a.write_reg(GHC, GHC_HR | GHC_IE);
        assert_eq!(a.read_reg(GHC), GHC_AE);
        a.write_reg(0x100 + P_SCTL, 1);
        assert_eq!(a.read_reg(0x100 + P_SSTS), 0);
        a.write_reg(0x100 + P_SCTL, 0);
        assert_eq!(a.read_reg(0x100 + P_SSTS) & 0xf, 3);
        assert_eq!(a.read_reg(CAP) & 0x1f, 0);
        assert_eq!(a.read_reg(PI), 1);
    }

    #[test]
    fn dvd_eject_and_insert_tell_the_guest() {
        let (mut a, mem, f) = setup(true, 2048 * 16);
        let tur = |a: &mut Ahci, mem: &GuestMemoryMmap| {
            let mut c = [0u8; 16];
            c[0] = 0x00;
            let mut cfis = [0u8; 20];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0xa0;
            issue(a, mem, cfis, c, 512);
            a.drives[0].sense
        };
        assert_eq!(tur(&mut a, &mem), (0, 0, 0));
        a.change_media(0, None).unwrap();
        assert_eq!(tur(&mut a, &mem), (6, 0x28, 0));
        assert_eq!(tur(&mut a, &mem), (2, 0x3a, 0));
        assert_eq!(a.dvd_drives(), vec![(0, None)]);
        a.change_media(0, Some(f.path())).unwrap();
        assert_eq!(a.drives[0].media_event, 2);
        assert_eq!(tur(&mut a, &mem), (6, 0x28, 0));
        assert_eq!(tur(&mut a, &mem), (0, 0, 0));
        assert_eq!(a.drives[0].blocks, 16);
    }
}
