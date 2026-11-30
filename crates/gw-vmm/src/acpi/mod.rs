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
    let mut put = |off: usize, bytes: &[u8]| b[off - 36..off - 36 + bytes.len()].copy_from_slice(bytes);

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
    // IAPC_BOOT_ARCH: legacy devices present, no VGA. The 8042 bit stays
    // clear until phase 2 brings a real PS/2 controller.
    put(109, &(0x0001u16 | 0x0004).to_le_bytes());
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
pub fn dsdt(pci_slots: u8) -> Vec<u8> {
    // PCI host bridge.
    let hid = EisaId("PNP0A03");
    let zero = Int(0);
    let crs = ResourceTemplate(vec![
        Resource::BusRange { min: 0, max: 0 },
        Resource::Io { base: PCI_CONFIG_PORT, len: 8 },
        Resource::IoRange { min: 0x0000, max: 0x0cf7 },
        Resource::IoRange { min: 0x0d00, max: 0xffff },
        Resource::MemRange32 { min: PCI_MMIO_START as u32, max: (PCI_MMIO_END - 1) as u32 },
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
    let n_adr = Name(Path("_ADR"), &zero);
    let n_seg = Name(Path("_SEG"), &zero);
    let n_uid = Name(Path("_UID"), &zero);
    let n_bbn = Name(Path("_BBN"), &zero);
    let n_crs = Name(Path("_CRS"), &crs);
    let n_prt = Name(Path("_PRT"), &prt);
    let pci0 = Device(Path("PCI0"), vec![&n_hid, &n_adr, &n_seg, &n_uid, &n_bbn, &n_crs, &n_prt]);

    // COM1.
    let com_hid = EisaId("PNP0501");
    let one = Int(1);
    let com_crs = ResourceTemplate(vec![Resource::Io { base: 0x3f8, len: 8 }, Resource::Irq(4)]);
    let c_hid = Name(Path("_HID"), &com_hid);
    let c_uid = Name(Path("_UID"), &one);
    let c_crs = Name(Path("_CRS"), &com_crs);
    let com1 = Device(Path("COM1"), vec![&c_hid, &c_uid, &c_crs]);

    // CMOS RTC.
    let rtc_hid = EisaId("PNP0B00");
    let rtc_crs = ResourceTemplate(vec![Resource::Io { base: 0x70, len: 2 }, Resource::Irq(8)]);
    let r_hid = Name(Path("_HID"), &rtc_hid);
    let r_crs = Name(Path("_CRS"), &rtc_crs);
    let rtc = Device(Path("RTC"), vec![&r_hid, &r_crs]);

    let sb = Scope(Path("\\_SB"), vec![&pci0, &com1, &rtc]);

    // \_S5: SLP_TYP for soft-off.
    let s5v = Int(SLP_TYP_S5 as u64);
    let s5pkg = Package(vec![&s5v, &s5v, &zero, &zero]);
    let s5 = Name(Path("\\_S5"), &s5pkg);

    let mut body = sb.aml_bytes();
    s5.to_aml(&mut body);
    table(b"DSDT", 2, &body)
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

/// Lay every table out from `base`; returns the bytes to copy there.
/// The RSDP comes first, so its address is `base`.
pub fn build(base: u64, num_cpus: u8, pci_slots: u8) -> Vec<u8> {
    let mut blob = vec![0u8; 64]; // room for the RSDP (36 bytes)
    let place = |blob: &mut Vec<u8>, t: Vec<u8>, a: usize| -> u64 {
        let off = align(blob.len(), a);
        blob.resize(off, 0);
        blob.extend_from_slice(&t);
        base + off as u64
    };
    let facs = place(&mut blob, facs(), 64);
    let dsdt = place(&mut blob, dsdt(pci_slots), 16);
    let fadt = place(&mut blob, fadt(dsdt, facs), 16);
    let madt = place(&mut blob, madt(num_cpus), 16);
    let xsdt = place(&mut blob, xsdt(&[fadt, madt]), 16);
    let r = rsdp(xsdt);
    blob[..r.len()].copy_from_slice(&r);
    blob
}

/// Write the tables into guest memory; returns the RSDP address.
pub fn write<M: GuestMemory>(mem: &M, num_cpus: u8, pci_slots: u8) -> Result<u64> {
    let blob = build(ACPI_START, num_cpus, pci_slots);
    if blob.len() as u64 > ACPI_MAX_SIZE {
        return Err(Error::Setup("ACPI tables too large"));
    }
    mem.write_slice(&blob, GuestAddress(ACPI_START))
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
    #[test]
    fn tables_are_reachable_and_checksummed() {
        let base = ACPI_START;
        let blob = build(base, 4, 8);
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
            assert_eq!(sum(&t[..len]), 0, "{} checksum", String::from_utf8_lossy(sig));
            t[..len].to_vec()
        };

        let xsdt = table_at(xsdt_addr, b"XSDT");
        let entries: Vec<u64> = xsdt[36..].chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        assert_eq!(entries.len(), 2);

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
            0x2e => { i += 1; 2 }
            0x2f => { i += 2; b[i - 1] as usize }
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
    fn dsdt_parses_cleanly() {
        let d = dsdt(PCI_SLOTS);
        let mut seen = vec![];
        walk_terms(&d[36..], 0, &mut seen);
        for n in ["_SB_", "PCI0", "_HID", "_CRS", "_PRT", "COM1", "RTC_", "_S5_"] {
            assert!(seen.iter().any(|s| s.contains(n)), "{n} missing from {seen:?}");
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
        assert_eq!(u64::from_le_bytes(f[120..128].try_into().unwrap()) as u16, RESET_PORT);
        assert_eq!(f[128], RESET_VALUE);
    }

    #[test]
    fn prt_has_one_entry_per_slot() {
        let d = dsdt(8);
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
