//! ACPI tables: RSDP, XSDT, FADT, FACS, DSDT and MADT.
//!
//! These tell the guest what hardware it has (CPUs, interrupt controllers,
//! the PCI host bridge and its windows, legacy devices) and how to power
//! off and reset. Windows will not boot without them; Linux uses them in
//! preference to the MP table.

pub mod aml;

use aml::*;
use vm_memory::{Bytes, GuestAddress, GuestMemory};

use crate::layout::*;
use crate::{Error, Result};

pub const OEM_ID: &[u8; 6] = b"GSTWRT";
pub const OEM_TABLE_ID: &[u8; 8] = b"GUESTWRT";
const CREATOR_ID: &[u8; 4] = b"GWRT";

/// Values written to PM1a_CNT.SLP_TYP for S5 (soft off).
pub const SLP_TYP_S5: u16 = 5;

fn checksum(b: &[u8]) -> u8 {
    b.iter().fold(0u8, |a, x| a.wrapping_add(*x)).wrapping_neg()
}

/// Standard 36-byte system description table header followed by `body`,
/// with length and checksum filled in.
pub fn table(sig: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
    let len = 36 + body.len();
    let mut t = Vec::with_capacity(len);
    t.extend_from_slice(sig);
    t.extend_from_slice(&(len as u32).to_le_bytes());
    t.push(revision);
    t.push(0); // checksum
    t.extend_from_slice(OEM_ID);
    t.extend_from_slice(OEM_TABLE_ID);
    t.extend_from_slice(&1u32.to_le_bytes()); // OEM revision
    t.extend_from_slice(CREATOR_ID);
    t.extend_from_slice(&1u32.to_le_bytes()); // creator revision
    t.extend_from_slice(body);
    t[9] = checksum(&t);
    t
}

/// Generic Address Structure in system I/O space.
fn gas_io(port: u16, bit_width: u8, access_size: u8) -> [u8; 12] {
    let mut g = [0u8; 12];
    g[0] = 1; // SystemIO
    g[1] = bit_width;
    g[2] = 0;
    g[3] = access_size; // 1 byte, 2 word, 3 dword
    g[4..12].copy_from_slice(&(port as u64).to_le_bytes());
    g
}

pub fn fadt(dsdt: u64, facs: u64) -> Vec<u8> {
    let mut b = vec![0u8; 276 - 36];
    let mut put =
        |off: usize, bytes: &[u8]| b[off - 36..off - 36 + bytes.len()].copy_from_slice(bytes);

    put(36, &(facs as u32).to_le_bytes()); // FIRMWARE_CTRL
    put(40, &(dsdt as u32).to_le_bytes()); // DSDT
    put(45, &[1]); // preferred PM profile: desktop
    put(46, &(SCI_IRQ as u16).to_le_bytes());
    // SMI_CMD = 0: ACPI is always enabled, there is no SMM handover.
    put(56, &(PM_BASE as u32).to_le_bytes()); // PM1a_EVT_BLK
    put(64, &((PM_BASE + PM1_CNT_OFFSET) as u32).to_le_bytes()); // PM1a_CNT_BLK
    put(76, &((PM_BASE + PM_TMR_OFFSET) as u32).to_le_bytes()); // PM_TMR_BLK
    put(88, &[4, 2, 0, 4]); // PM1_EVT_LEN, PM1_CNT_LEN, PM2_CNT_LEN, PM_TMR_LEN
    put(96, &0x65u16.to_le_bytes()); // P_LVL2_LAT > 100: C2 not supported
    put(98, &0x3e9u16.to_le_bytes()); // P_LVL3_LAT > 1000: C3 not supported
    put(108, &[0x32]); // CENTURY register in CMOS
                       // IAPC_BOOT_ARCH: legacy devices, an 8042 PS/2 controller, no VGA.
    put(109, &(0x0001u16 | 0x0002 | 0x0004).to_le_bytes());
    // Flags: WBINVD, PROC_C1, SLP_BUTTON (no fixed sleep button),
    // RESET_REG_SUP. PWR_BUTTON stays clear: we have a fixed power button.
    let flags: u32 = (1 << 0) | (1 << 2) | (1 << 5) | (1 << 10);
    put(112, &flags.to_le_bytes());
    put(116, &gas_io(RESET_PORT, 8, 1)); // RESET_REG
    put(128, &[RESET_VALUE]);
    put(131, &[0]); // FADT minor version
    put(132, &facs.to_le_bytes()); // X_FIRMWARE_CTRL
    put(140, &dsdt.to_le_bytes()); // X_DSDT
    put(148, &gas_io(PM_BASE, 32, 2)); // X_PM1a_EVT_BLK
    put(172, &gas_io(PM_BASE + PM1_CNT_OFFSET, 16, 2)); // X_PM1a_CNT_BLK
    put(208, &gas_io(PM_BASE + PM_TMR_OFFSET, 32, 3)); // X_PM_TMR_BLK
    put(268, b"GWRTKVM "); // hypervisor vendor identity
    table(b"FACP", 6, &b)
}

pub fn facs() -> Vec<u8> {
    let mut f = vec![0u8; 64];
    f[0..4].copy_from_slice(b"FACS");
    f[4..8].copy_from_slice(&64u32.to_le_bytes());
    f[32] = 2; // version
    f
}

pub fn madt(num_cpus: u8) -> Vec<u8> {
    let mut b = vec![];
    b.extend_from_slice(&(APIC_START as u32).to_le_bytes());
    b.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT: there are 8259s too
    for cpu in 0..num_cpus {
        b.extend_from_slice(&[0, 8, cpu, cpu]);
        b.extend_from_slice(&1u32.to_le_bytes()); // enabled
    }
    // IOAPIC: id after the CPUs, GSI base 0.
    b.extend_from_slice(&[1, 12, num_cpus, 0]);
    b.extend_from_slice(&(IOAPIC_START as u32).to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    // SCI: ISA IRQ 9 is level-triggered, active-high.
    b.extend_from_slice(&[2, 10, 0, SCI_IRQ as u8]);
    b.extend_from_slice(&SCI_IRQ.to_le_bytes());
    b.extend_from_slice(&0x000du16.to_le_bytes());
    // LINT1 is NMI on every processor.
    b.extend_from_slice(&[4, 6, 0xff, 0, 0, 1]);
    table(b"APIC", 5, &b)
}

/// The DSDT: PCI host bridge, legacy devices, and the S5 sleep state.
/// ACPI names for the processor devices, C000–C01F.
const CPU_NAMES: [&str; 32] = [
    "C000", "C001", "C002", "C003", "C004", "C005", "C006", "C007", "C008", "C009", "C00A", "C00B",
    "C00C", "C00D", "C00E", "C00F", "C010", "C011", "C012", "C013", "C014", "C015", "C016", "C017",
    "C018", "C019", "C01A", "C01B", "C01C", "C01D", "C01E", "C01F",
];

pub fn dsdt(num_cpus: u8, pci_slots: u8, window: (u64, u64), tpm: bool) -> Vec<u8> {
    dsdt_for(num_cpus, pci_slots, window, tpm, false, false)
}

/// The DSDT for a PC (440FX) or, with `q35`, a Q35 machine: a PCI Express
/// root (PNP0A08, compatible with PNP0A03) with the legacy devices behind
/// the ICH9 LPC bridge at 00:1f.0.
pub fn dsdt_for(
    num_cpus: u8,
    pci_slots: u8,
    window: (u64, u64),
    tpm: bool,
    q35: bool,
    com2: bool,
) -> Vec<u8> {
    // PCI host bridge.
    let hid = if q35 {
        EisaId("PNP0A08")
    } else {
        EisaId("PNP0A03")
    };
    let cid = EisaId("PNP0A03");
    let zero = Int(0);
    let crs = ResourceTemplate(vec![
        Resource::BusRange { min: 0, max: 0 },
        Resource::Io {
            base: PCI_CONFIG_PORT,
            len: 8,
        },
        Resource::IoRange {
            min: 0x0000,
            max: 0x0cf7,
        },
        Resource::IoRange {
            min: 0x0d00,
            max: 0xffff,
        },
        Resource::MemRange32 {
            min: window.0 as u32,
            max: (window.1 - 1) as u32,
        },
    ]);
    // _PRT: INTA# of each slot goes straight to an IOAPIC pin.
    let prt = OwnedPackage(
        (1..pci_slots)
            .map(|slot| {
                Box::new(OwnedPackage(vec![
                    Box::new(Int(((slot as u64) << 16) | 0xffff)),
                    Box::new(Int(0)), // INTA#
                    Box::new(Int(0)), // no link device: GSI follows
                    Box::new(Int(pci_intx_gsi(slot) as u64)),
                ])) as Box<dyn Aml>
            })
            .collect(),
    );
    let n_hid = Name(Path("_HID"), &hid);
    let n_cid = Name(Path("_CID"), &cid);
    let n_adr = Name(Path("_ADR"), &zero);
    let n_seg = Name(Path("_SEG"), &zero);
    let n_uid = Name(Path("_UID"), &zero);
    let n_bbn = Name(Path("_BBN"), &zero);
    let n_crs = Name(Path("_CRS"), &crs);
    let n_prt = Name(Path("_PRT"), &prt);

    // COM1.
    let com_hid = EisaId("PNP0501");
    let one = Int(1);
    let com_crs = ResourceTemplate(vec![
        Resource::Io {
            base: 0x3f8,
            len: 8,
        },
        Resource::Irq(4),
    ]);
    let c_hid = Name(Path("_HID"), &com_hid);
    let c_uid = Name(Path("_UID"), &one);
    let c_crs = Name(Path("_CRS"), &com_crs);
    let com1 = Device(Path("COM1"), vec![&c_hid, &c_uid, &c_crs]);
    // COM2: the guest agent's line to the host.
    let two = Int(2);
    let com2_crs = ResourceTemplate(vec![
        Resource::Io {
            base: 0x2f8,
            len: 8,
        },
        Resource::Irq(3),
    ]);
    let c2_hid = Name(Path("_HID"), &com_hid);
    let c2_uid = Name(Path("_UID"), &two);
    let c2_crs = Name(Path("_CRS"), &com2_crs);
    let com2_dev = Device(Path("COM2"), vec![&c2_hid, &c2_uid, &c2_crs]);

    // CMOS RTC.
    let rtc_hid = EisaId("PNP0B00");
    let rtc_crs = ResourceTemplate(vec![Resource::Io { base: 0x70, len: 2 }, Resource::Irq(8)]);
    let r_hid = Name(Path("_HID"), &rtc_hid);
    let r_crs = Name(Path("_CRS"), &rtc_crs);
    let rtc = Device(Path("RTC"), vec![&r_hid, &r_crs]);

    // PS/2 keyboard and mouse behind the 8042.
    let kbd_hid = EisaId("PNP0303");
    let kbd_crs = ResourceTemplate(vec![
        Resource::Io { base: 0x60, len: 1 },
        Resource::Io { base: 0x64, len: 1 },
        Resource::Irq(1),
    ]);
    let k_hid = Name(Path("_HID"), &kbd_hid);
    let k_crs = Name(Path("_CRS"), &kbd_crs);
    let ps2k = Device(Path("PS2K"), vec![&k_hid, &k_crs]);
    let mouse_hid = EisaId("PNP0F13");
    let mouse_crs = ResourceTemplate(vec![Resource::Irq(12)]);
    let m_hid = Name(Path("_HID"), &mouse_hid);
    let m_crs = Name(Path("_CRS"), &mouse_crs);
    let ps2m = Device(Path("PS2M"), vec![&m_hid, &m_crs]);

    // TPM 2.0, command/response buffer interface.
    let tpm_hid = Str("MSFT0101");
    let sta = Int(0x0f);
    let tpm_crs = ResourceTemplate(vec![Resource::Memory32Fixed {
        base: TPM_CRB_BASE as u32,
        len: TPM_CRB_SIZE as u32,
    }]);
    let t_hid = Name(Path("_HID"), &tpm_hid);
    let t_sta = Name(Path("_STA"), &sta);
    let t_crs = Name(Path("_CRS"), &tpm_crs);
    let tpm0 = Device(Path("TPM0"), vec![&t_hid, &t_sta, &t_crs]);

    // The legacy devices sit behind the PIIX ISA bridge (00:01.0), inside
    // the I/O ranges PCI0 produces. As siblings of PCI0 their ports would
    // overlap PCI0's own window, and Windows then refuses to start the PCI
    // bus at all (Code 12, a resource conflict) and with it every PCI device.
    let isa_adr = Int(if q35 { 0x001f_0000 } else { 0x0001_0000 });
    let i_adr = Name(Path("_ADR"), &isa_adr);
    let mut isa_parts: Vec<&dyn Aml> = vec![&i_adr, &com1, &rtc, &ps2k, &ps2m];
    if com2 {
        isa_parts.push(&com2_dev);
    }
    let isa = Device(Path("ISA_"), isa_parts);
    let mut pci0_parts: Vec<&dyn Aml> = vec![&n_hid];
    if q35 {
        pci0_parts.push(&n_cid);
    }
    pci0_parts.extend([
        &n_adr as &dyn Aml,
        &n_seg,
        &n_uid,
        &n_bbn,
        &n_crs,
        &n_prt,
        &isa,
    ]);
    let pci0 = Device(Path("PCI0"), pci0_parts);

    // One processor device per vCPU, matched to the MADT by _UID (= the
    // ACPI processor UID there). Windows expects these alongside the MADT.
    let cpu_hid = Str("ACPI0007");
    let cpu_uids: Vec<Int> = (0..num_cpus as u64).map(Int).collect();
    let cpu_parts: Vec<(Name, Name)> = cpu_uids
        .iter()
        .map(|u| (Name(Path("_HID"), &cpu_hid), Name(Path("_UID"), u)))
        .collect();
    let cpus: Vec<Device> = cpu_parts
        .iter()
        .enumerate()
        .map(|(i, (h, u))| Device(Path(CPU_NAMES[i]), vec![h as &dyn Aml, u]))
        .collect();

    let mut devices: Vec<&dyn Aml> = vec![&pci0];
    devices.extend(cpus.iter().map(|d| d as &dyn Aml));
    if tpm {
        devices.push(&tpm0);
    }
    let sb = Scope(Path("\\_SB"), devices);

    // \_S5: SLP_TYP for soft-off.
    let s5v = Int(SLP_TYP_S5 as u64);
    let s5pkg = Package(vec![&s5v, &s5v, &zero, &zero]);
    let s5 = Name(Path("\\_S5"), &s5pkg);

    let mut body = sb.aml_bytes();
    s5.to_aml(&mut body);
    table(b"DSDT", 2, &body)
}

/// MCFG: where PCI Express configuration space (MMCONFIG) is, for bus 0–255
/// of segment 0.
pub fn mcfg(base: u64) -> Vec<u8> {
    let mut b = vec![0u8; 8]; // reserved
    b.extend_from_slice(&base.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes()); // segment
    b.extend_from_slice(&[0, 255]); // buses
    b.extend_from_slice(&[0u8; 4]);
    table(b"MCFG", 1, &b)
}

/// TPM2 table (revision 4) for a CRB interface: start method 7.
pub fn tpm2() -> Vec<u8> {
    let mut b = vec![];
    b.extend_from_slice(&0u16.to_le_bytes()); // client platform
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&(TPM_CRB_BASE + 0x40).to_le_bytes()); // control area
    b.extend_from_slice(&7u32.to_le_bytes()); // command response buffer
    b.extend_from_slice(&[0u8; 12]);
    table(b"TPM2", 4, &b)
}

pub fn xsdt(entries: &[u64]) -> Vec<u8> {
    let body: Vec<u8> = entries.iter().flat_map(|e| e.to_le_bytes()).collect();
    table(b"XSDT", 1, &body)
}

pub fn rsdp(xsdt: u64) -> Vec<u8> {
    let mut r = vec![0u8; 36];
    r[0..8].copy_from_slice(b"RSD PTR ");
    r[9..15].copy_from_slice(OEM_ID);
    r[15] = 2; // revision: ACPI 2.0+
    r[16..20].copy_from_slice(&0u32.to_le_bytes()); // no RSDT
    r[20..24].copy_from_slice(&36u32.to_le_bytes());
    r[24..32].copy_from_slice(&xsdt.to_le_bytes());
    r[8] = checksum(&r[..20]);
    r[32] = checksum(&r);
    r
}

fn align(v: usize, a: usize) -> usize {
    v.div_ceil(a) * a
}

/// The two fw_cfg files QEMU-style firmware expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blob {
    Rsdp,
    Tables,
}

impl Blob {
    pub fn fw_cfg_name(self) -> &'static str {
        match self {
            Blob::Rsdp => "etc/acpi/rsdp",
            Blob::Tables => "etc/acpi/tables",
        }
    }
}

/// A pointer field (in `blob` at `offset`, `size` bytes) holding an offset
/// into the tables blob, to be turned into an address once it's placed.
#[derive(Debug, Clone, Copy)]
pub struct Pointer {
    pub blob: Blob,
    pub offset: usize,
    pub size: u8,
}

/// Checksum byte at `result` covering `start..start+len` of `blob`.
#[derive(Debug, Clone, Copy)]
pub struct Checksum {
    pub blob: Blob,
    pub result: usize,
    pub start: usize,
    pub len: usize,
}

/// Position-independent ACPI tables: what QEMU's "table-loader" protocol
/// hands to firmware, and what we relocate ourselves for direct boot.
pub struct Blobs {
    pub rsdp: Vec<u8>,
    pub tables: Vec<u8>,
    pub pointers: Vec<Pointer>,
    pub checksums: Vec<Checksum>,
}

pub fn build_blobs(num_cpus: u8, pci_slots: u8, window: (u64, u64), tpm: bool) -> Blobs {
    build_blobs_for(num_cpus, pci_slots, window, tpm, None, false)
}

/// As `build_blobs`; `ecam` (Q35) adds an MCFG table and the Q35 DSDT.
pub fn build_blobs_for(
    num_cpus: u8,
    pci_slots: u8,
    window: (u64, u64),
    tpm: bool,
    ecam: Option<u64>,
    com2: bool,
) -> Blobs {
    let mut tables: Vec<u8> = vec![];
    let mut pointers = vec![];
    let mut checksums = vec![];

    // Place a table; zero its checksum and record it for the loader.
    let mut place = |tables: &mut Vec<u8>, mut t: Vec<u8>, a: usize, checksummed: bool| -> usize {
        let off = align(tables.len(), a);
        tables.resize(off, 0);
        if checksummed {
            t[9] = 0;
            checksums.push(Checksum {
                blob: Blob::Tables,
                result: off + 9,
                start: off,
                len: t.len(),
            });
        }
        tables.extend_from_slice(&t);
        off
    };

    let facs = place(&mut tables, facs(), 64, false);
    let dsdt = place(
        &mut tables,
        dsdt_for(num_cpus, pci_slots, window, tpm, ecam.is_some(), com2),
        16,
        true,
    );
    let fadt = place(&mut tables, fadt(dsdt as u64, facs as u64), 16, true);
    for (field, size) in [(36, 4), (40, 4), (132, 8), (140, 8)] {
        pointers.push(Pointer {
            blob: Blob::Tables,
            offset: fadt + field,
            size,
        });
    }
    let madt = place(&mut tables, madt(num_cpus), 16, true);
    let mut entries = vec![fadt as u64, madt as u64];
    if tpm {
        entries.push(place(&mut tables, tpm2(), 16, true) as u64);
    }
    if let Some(base) = ecam {
        entries.push(place(&mut tables, mcfg(base), 16, true) as u64);
    }
    let xsdt = place(&mut tables, xsdt(&entries), 16, true);
    for i in 0..entries.len() {
        pointers.push(Pointer {
            blob: Blob::Tables,
            offset: xsdt + 36 + 8 * i,
            size: 8,
        });
    }

    let mut rsdp = rsdp(xsdt as u64);
    rsdp[8] = 0;
    rsdp[32] = 0;
    pointers.push(Pointer {
        blob: Blob::Rsdp,
        offset: 24,
        size: 8,
    });
    // Order matters: the extended checksum covers the first one.
    checksums.push(Checksum {
        blob: Blob::Rsdp,
        result: 8,
        start: 0,
        len: 20,
    });
    checksums.push(Checksum {
        blob: Blob::Rsdp,
        result: 32,
        start: 0,
        len: 36,
    });

    // FADT's checksum must be computed after its pointers are patched, which
    // the loader does anyway: all ADD_POINTERs run before ADD_CHECKSUMs.
    Blobs {
        rsdp,
        tables,
        pointers,
        checksums,
    }
}

impl Blobs {
    /// Do what the firmware's loader would: patch pointers for the given
    /// placement, then fill in checksums. Returns (rsdp, tables).
    pub fn relocate(&self, tables_base: u64) -> (Vec<u8>, Vec<u8>) {
        let mut rsdp = self.rsdp.clone();
        let mut tables = self.tables.clone();
        for p in &self.pointers {
            let buf = match p.blob {
                Blob::Rsdp => &mut rsdp,
                Blob::Tables => &mut tables,
            };
            let n = p.size as usize;
            let mut v = [0u8; 8];
            v[..n].copy_from_slice(&buf[p.offset..p.offset + n]);
            let patched = u64::from_le_bytes(v) + tables_base;
            buf[p.offset..p.offset + n].copy_from_slice(&patched.to_le_bytes()[..n]);
        }
        for c in &self.checksums {
            let buf = match c.blob {
                Blob::Rsdp => &mut rsdp,
                Blob::Tables => &mut tables,
            };
            buf[c.result] = 0;
            buf[c.result] = checksum(&buf[c.start..c.start + c.len]);
        }
        (rsdp, tables)
    }

    /// QEMU table-loader commands (128 bytes each) for these blobs.
    pub fn loader_commands(&self) -> Vec<u8> {
        fn name(out: &mut Vec<u8>, b: Blob) {
            let mut n = [0u8; 56];
            n[..b.fw_cfg_name().len()].copy_from_slice(b.fw_cfg_name().as_bytes());
            out.extend_from_slice(&n);
        }
        let mut out = vec![];
        let mut entry = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut e = vec![];
            f(&mut e);
            e.resize(128, 0);
            out.extend(e);
        };
        const ALLOCATE: u32 = 1;
        const ADD_POINTER: u32 = 2;
        const ADD_CHECKSUM: u32 = 3;
        const ZONE_HIGH: u8 = 1;
        const ZONE_FSEG: u8 = 2;
        entry(&|e| {
            e.extend_from_slice(&ALLOCATE.to_le_bytes());
            name(e, Blob::Rsdp);
            e.extend_from_slice(&16u32.to_le_bytes());
            e.push(ZONE_FSEG);
        });
        entry(&|e| {
            e.extend_from_slice(&ALLOCATE.to_le_bytes());
            name(e, Blob::Tables);
            e.extend_from_slice(&64u32.to_le_bytes());
            e.push(ZONE_HIGH);
        });
        for p in &self.pointers {
            entry(&|e| {
                e.extend_from_slice(&ADD_POINTER.to_le_bytes());
                name(e, p.blob);
                name(e, Blob::Tables);
                e.extend_from_slice(&(p.offset as u32).to_le_bytes());
                e.push(p.size);
            });
        }
        for c in &self.checksums {
            entry(&|e| {
                e.extend_from_slice(&ADD_CHECKSUM.to_le_bytes());
                name(e, c.blob);
                e.extend_from_slice(&(c.result as u32).to_le_bytes());
                e.extend_from_slice(&(c.start as u32).to_le_bytes());
                e.extend_from_slice(&(c.len as u32).to_le_bytes());
            });
        }
        out
    }
}

/// Direct boot: write the tables into guest memory ourselves (RSDP at
/// `ACPI_START`, the rest after it). Returns the RSDP address.
pub fn write<M: GuestMemory>(mem: &M, blobs: &Blobs) -> Result<u64> {
    let tables_base = ACPI_START + 64;
    let (rsdp, tables) = blobs.relocate(tables_base);
    if 64 + tables.len() as u64 > ACPI_MAX_SIZE {
        return Err(Error::Setup("ACPI tables too large"));
    }
    mem.write_slice(&rsdp, GuestAddress(ACPI_START))
        .and_then(|_| mem.write_slice(&tables, GuestAddress(tables_base)))
        .map_err(|_| Error::Setup("writing ACPI tables"))?;
    Ok(ACPI_START)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(b: &[u8]) -> u8 {
        b.iter().fold(0u8, |a, x| a.wrapping_add(*x))
    }

    /// Walk the tables the way a guest would: RSDP → XSDT → FADT → DSDT/FACS,
    /// and XSDT → MADT, checking every signature, length and checksum.
    const WIN: (u64, u64) = (0x8000_0000, 0xfec0_0000);

    /// Lay the relocated blobs out as they'd be in memory: RSDP at `base`,
    /// tables at `base + 64`.
    fn laid_out(base: u64) -> Vec<u8> {
        let (rsdp, tables) = build_blobs(4, 8, WIN, true).relocate(base + 64);
        let mut blob = vec![0u8; 64];
        blob[..36].copy_from_slice(&rsdp);
        blob.extend(tables);
        blob
    }

    #[test]
    fn tables_are_reachable_and_checksummed() {
        // Try two placements: what direct boot uses, and an arbitrary high one
        // as firmware might pick.
        for base in [ACPI_START, 0x7ff0_0000] {
            walk_from(base, &laid_out(base));
        }
    }

    fn walk_from(base: u64, blob: &[u8]) {
        let at = |addr: u64| &blob[(addr - base) as usize..];

        let rsdp = &blob[..36];
        assert_eq!(&rsdp[..8], b"RSD PTR ");
        assert_eq!(sum(&rsdp[..20]), 0);
        assert_eq!(sum(rsdp), 0);
        let xsdt_addr = u64::from_le_bytes(rsdp[24..32].try_into().unwrap());

        let table_at = |addr: u64, sig: &[u8; 4]| -> Vec<u8> {
            let t = at(addr);
            assert_eq!(&t[..4], sig);
            let len = u32::from_le_bytes(t[4..8].try_into().unwrap()) as usize;
            assert_eq!(
                sum(&t[..len]),
                0,
                "{} checksum",
                String::from_utf8_lossy(sig)
            );
            t[..len].to_vec()
        };

        let xsdt = table_at(xsdt_addr, b"XSDT");
        let entries: Vec<u64> = xsdt[36..]
            .chunks(8)
            .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!(entries.len(), 3);
        let tpm = table_at(entries[2], b"TPM2");
        assert_eq!(tpm.len(), 64);
        assert_eq!(u32::from_le_bytes(tpm[48..52].try_into().unwrap()), 7);

        let fadt = table_at(entries[0], b"FACP");
        assert_eq!(fadt.len(), 276);
        let x_dsdt = u64::from_le_bytes(fadt[140..148].try_into().unwrap());
        let dsdt32 = u32::from_le_bytes(fadt[40..44].try_into().unwrap()) as u64;
        assert_eq!(x_dsdt, dsdt32);
        let dsdt = table_at(x_dsdt, b"DSDT");
        let facs_addr = u64::from_le_bytes(fadt[132..140].try_into().unwrap());
        assert_eq!(facs_addr % 64, 0, "FACS must be 64-byte aligned");
        assert_eq!(&at(facs_addr)[..4], b"FACS");
        assert_eq!(u16::from_le_bytes([fadt[46], fadt[47]]), 9, "SCI_INT");

        let madt = table_at(entries[1], b"APIC");
        // 44-byte header+fields, 4 LAPICs (8), IOAPIC (12), ISO (10), NMI (6)
        assert_eq!(madt.len(), 44 + 4 * 8 + 12 + 10 + 6);

        // The DSDT mentions what we expect.
        let has = |needle: &[u8]| dsdt.windows(needle.len()).any(|w| w == needle);
        assert!(has(b"PCI0") && has(b"_PRT") && has(b"COM1") && has(b"_S5_"));

        assert!((blob.len() as u64) < ACPI_MAX_SIZE);
    }

    #[test]
    fn loader_commands_are_well_formed() {
        let b = build_blobs(2, 8, WIN, true);
        let cmds = b.loader_commands();
        assert_eq!(cmds.len() % 128, 0);
        let n = cmds.len() / 128;
        assert_eq!(n, 2 + b.pointers.len() + b.checksums.len());
        let ty = |i: usize| u32::from_le_bytes(cmds[i * 128..i * 128 + 4].try_into().unwrap());
        assert_eq!((ty(0), ty(1)), (1, 1), "allocations first");
        assert!(
            (2..2 + b.pointers.len()).all(|i| ty(i) == 2),
            "then pointers"
        );
        assert!(
            (2 + b.pointers.len()..n).all(|i| ty(i) == 3),
            "then checksums"
        );
        assert_eq!(&cmds[4..4 + 13], b"etc/acpi/rsdp");
        assert_eq!(cmds[4 + 56 + 4], 2, "RSDP in the F segment");
        // Checksum bytes are zero in the blobs handed to firmware.
        assert_eq!(b.rsdp[8], 0);
        for c in &b.checksums {
            if c.blob == Blob::Tables {
                assert_eq!(b.tables[c.result], 0);
            }
        }
    }

    #[test]
    fn dsdt_window_follows_argument() {
        let d = dsdt(2, 8, (0xa000_0000, 0xfec0_0000), false);
        let needle = 0xa000_0000u32.to_le_bytes();
        assert!(d.windows(4).any(|w| w == needle));
    }

    /// A tiny AML walker for the subset we emit. Parsing the whole DSDT and
    /// landing exactly on its end proves every PkgLength is consistent.
    fn walk_terms(b: &[u8], depth: usize, seen: &mut Vec<String>) {
        let mut i = 0;
        while i < b.len() {
            i += walk_term(&b[i..], depth, seen);
        }
        assert_eq!(i, b.len(), "term list overran its package");
    }

    fn pkg(b: &[u8]) -> (usize, usize) {
        let lead = b[0];
        let n = (lead >> 6) as usize;
        if n == 0 {
            return ((lead & 0x3f) as usize, 1);
        }
        let mut v = (lead & 0x0f) as usize;
        for k in 0..n {
            v |= (b[1 + k] as usize) << (4 + 8 * k);
        }
        (v, 1 + n)
    }

    fn name_len(b: &[u8]) -> (String, usize) {
        let mut i = 0;
        while b[i] == b'\\' || b[i] == b'^' {
            i += 1;
        }
        let segs = match b[i] {
            0x2e => {
                i += 1;
                2
            }
            0x2f => {
                i += 2;
                b[i - 1] as usize
            }
            0x00 => return (String::new(), i + 1),
            _ => 1,
        };
        let s = String::from_utf8_lossy(&b[i..i + 4 * segs]).into_owned();
        (s, i + 4 * segs)
    }

    #[allow(clippy::only_used_in_recursion)]
    fn walk_data(b: &[u8], depth: usize, seen: &mut Vec<String>) -> usize {
        match b[0] {
            0x00 | 0x01 | 0xff => 1,
            0x0a => 2,
            0x0b => 3,
            0x0c => 5,
            0x0e => 9,
            0x0d => b.iter().position(|c| *c == 0).unwrap() + 1,
            0x12 => {
                let (len, lb) = pkg(&b[1..]);
                let body = &b[1 + lb..1 + len];
                let count = body[0] as usize;
                let mut i = 1;
                for _ in 0..count {
                    i += walk_data(&body[i..], depth + 1, seen);
                }
                assert_eq!(i, body.len(), "package element count/length mismatch");
                1 + len
            }
            0x11 => {
                let (len, _) = pkg(&b[1..]);
                1 + len
            }
            op => panic!("unexpected data opcode {op:#x}"),
        }
    }

    fn walk_term(b: &[u8], depth: usize, seen: &mut Vec<String>) -> usize {
        match b[0] {
            0x08 => {
                let (n, nl) = name_len(&b[1..]);
                seen.push(n);
                1 + nl + walk_data(&b[1 + nl..], depth, seen)
            }
            0x10 => {
                let (len, lb) = pkg(&b[1..]);
                let (n, nl) = name_len(&b[1 + lb..]);
                seen.push(n);
                walk_terms(&b[1 + lb + nl..1 + len], depth + 1, seen);
                1 + len
            }
            0x5b if b[1] == 0x82 => {
                let (len, lb) = pkg(&b[2..]);
                let (n, nl) = name_len(&b[2 + lb..]);
                seen.push(n);
                walk_terms(&b[2 + lb + nl..2 + len], depth + 1, seen);
                2 + len
            }
            op => panic!("unexpected term opcode {op:#x}"),
        }
    }

    #[test]
    fn q35_tables() {
        let d = dsdt_for(4, 32, (0xc000_0000, 0xe000_0000), false, true, true);
        let mut seen = vec![];
        walk_terms(&d[36..], 0, &mut seen);
        assert!(
            seen.iter().any(|s| s.contains("_CID")),
            "PCIe root is PNP0A03-compatible"
        );
        assert!(
            seen.iter().any(|s| s.contains("COM2")),
            "the agent's serial port"
        );
        // PNP0A08 as an EISA ID.
        assert!(d
            .windows(4)
            .any(|w| w == EisaId("PNP0A08").value().to_le_bytes()));
        let m = mcfg(0xe000_0000);
        assert_eq!(m.len(), 36 + 8 + 16);
        assert_eq!(
            u64::from_le_bytes(m[44..52].try_into().unwrap()),
            0xe000_0000
        );
        assert_eq!(m.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);
        let blobs = build_blobs_for(
            4,
            32,
            (0xc000_0000, 0xe000_0000),
            false,
            Some(0xe000_0000),
            false,
        );
        assert!(blobs.tables.windows(4).any(|w| w == b"MCFG"));
    }

    #[test]
    fn dsdt_parses_cleanly() {
        let d = dsdt(4, PCI_SLOTS, WIN, true);
        let mut seen = vec![];
        walk_terms(&d[36..], 0, &mut seen);
        for n in [
            "_SB_", "PCI0", "_HID", "_CRS", "_PRT", "COM1", "RTC_", "PS2K", "PS2M", "_S5_", "C000",
            "C003",
        ] {
            assert!(
                seen.iter().any(|s| s.contains(n)),
                "{n} missing from {seen:?}"
            );
        }
    }

    #[test]
    fn fadt_points_at_our_ports() {
        let f = fadt(0x1000, 0x2000);
        let rd32 = |o: usize| u32::from_le_bytes(f[o..o + 4].try_into().unwrap());
        assert_eq!(rd32(56) as u16, PM_BASE);
        assert_eq!(rd32(64) as u16, PM_BASE + PM1_CNT_OFFSET);
        assert_eq!(rd32(76) as u16, PM_BASE + PM_TMR_OFFSET);
        assert_eq!(f[116], 1, "reset register is in I/O space");
        assert_eq!(
            u64::from_le_bytes(f[120..128].try_into().unwrap()) as u16,
            RESET_PORT
        );
        assert_eq!(f[128], RESET_VALUE);
    }

    #[test]
    fn prt_has_one_entry_per_slot() {
        let d = dsdt(2, 8, WIN, false);
        // Each _PRT entry starts with a DWord address 0xSSSSFFFF.
        let count = (1..8u32)
            .filter(|s| {
                let addr = ((s << 16) | 0xffff).to_le_bytes();
                let needle = [&[0x0c][..], &addr[..]].concat();
                d.windows(5).any(|w| w == needle.as_slice())
            })
            .count();
        assert_eq!(count, 7);
    }
}
