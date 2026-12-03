//! Intel MultiProcessor Specification 1.4 tables.
//!
//! Enough for Linux to find every vCPU and the IOAPIC without ACPI. Phase 1
//! replaces this with ACPI tables (MADT etc.), which Windows needs anyway.

use vm_memory::{Bytes, GuestAddress, GuestMemory};

use crate::layout::{APIC_START, EBDA_START, IOAPIC_START};
use crate::{Error, Result};

/// The EBDA window is 1 KiB, which caps the CPU count for MP tables.
pub const MAX_CPUS: u8 = 32;
const IOAPIC_PINS: u8 = 24;

const MP_PROCESSOR: u8 = 0;
const MP_BUS: u8 = 1;
const MP_IOAPIC: u8 = 2;
const MP_INTSRC: u8 = 3;
const MP_LINTSRC: u8 = 4;

const MP_IRQ_INT: u8 = 0;
const MP_IRQ_NMI: u8 = 1;
const MP_IRQ_EXTINT: u8 = 3;

const CPU_ENABLED: u8 = 1;
const CPU_BOOTPROCESSOR: u8 = 2;
const APIC_VERSION: u8 = 0x14;
const IOAPIC_VERSION: u8 = 0x11;

fn checksum(bytes: &[u8]) -> u8 {
    bytes
        .iter()
        .fold(0u8, |a, b| a.wrapping_add(*b))
        .wrapping_neg()
}

/// Build the floating pointer + configuration table as they will sit at `base`.
pub fn build(num_cpus: u8, base: u64) -> Result<Vec<u8>> {
    if num_cpus == 0 || num_cpus > MAX_CPUS {
        return Err(Error::Setup("vCPU count must be between 1 and 32"));
    }
    let ioapic_id = num_cpus + 1;

    // Configuration table body (entries only).
    let mut entries = Vec::new();
    let mut count: u16 = 0;

    for cpu in 0..num_cpus {
        let flags = CPU_ENABLED | if cpu == 0 { CPU_BOOTPROCESSOR } else { 0 };
        entries.extend_from_slice(&[MP_PROCESSOR, cpu, APIC_VERSION, flags]);
        entries.extend_from_slice(&0x600u32.to_le_bytes()); // signature: family 6
        entries.extend_from_slice(&0x201u32.to_le_bytes()); // FPU + APIC
        entries.extend_from_slice(&[0u8; 8]);
        count += 1;
    }

    entries.extend_from_slice(&[MP_BUS, 0]);
    entries.extend_from_slice(b"ISA   ");
    count += 1;

    entries.extend_from_slice(&[MP_IOAPIC, ioapic_id, IOAPIC_VERSION, 1]);
    entries.extend_from_slice(&(IOAPIC_START as u32).to_le_bytes());
    count += 1;

    for pin in 0..IOAPIC_PINS {
        let kind = if pin == 0 { MP_IRQ_EXTINT } else { MP_IRQ_INT };
        entries.extend_from_slice(&[MP_INTSRC, kind, 0, 0, 0, pin, ioapic_id, pin]);
        count += 1;
    }

    // LINT0 ExtINT, LINT1 NMI, to every local APIC.
    entries.extend_from_slice(&[MP_LINTSRC, MP_IRQ_EXTINT, 0, 0, 0, 0, 0xff, 0]);
    entries.extend_from_slice(&[MP_LINTSRC, MP_IRQ_NMI, 0, 0, 0, 0, 0xff, 1]);
    count += 2;

    // Header.
    let table_len = 44 + entries.len();
    let mut table = Vec::with_capacity(table_len);
    table.extend_from_slice(b"PCMP");
    table.extend_from_slice(&(table_len as u16).to_le_bytes());
    table.push(4); // spec revision 1.4
    table.push(0); // checksum, filled below
    table.extend_from_slice(b"GSTWRGHT"); // OEM ID, 8 bytes
    table.extend_from_slice(b"GUESTWRIGHT "); // product ID, 12 bytes
    table.extend_from_slice(&0u32.to_le_bytes()); // OEM table pointer
    table.extend_from_slice(&0u16.to_le_bytes()); // OEM table size
    table.extend_from_slice(&count.to_le_bytes());
    table.extend_from_slice(&(APIC_START as u32).to_le_bytes());
    table.extend_from_slice(&0u16.to_le_bytes()); // extended table length
    table.push(0); // extended checksum
    table.push(0);
    debug_assert_eq!(table.len(), 44);
    table.extend_from_slice(&entries);
    table[7] = checksum(&table);

    // Floating pointer, 16 bytes, placed first; the table follows it.
    let mut out = Vec::with_capacity(16 + table.len());
    out.extend_from_slice(b"_MP_");
    out.extend_from_slice(&((base + 16) as u32).to_le_bytes());
    out.push(1); // length in 16-byte units
    out.push(4);
    out.push(0); // checksum
    out.extend_from_slice(&[0u8; 5]);
    out[10] = checksum(&out[..16]);
    out.extend_from_slice(&table);

    if out.len() as u64 > 0xa0000 - EBDA_START {
        return Err(Error::Setup("MP table does not fit in the EBDA"));
    }
    Ok(out)
}

pub fn write<M: GuestMemory>(mem: &M, num_cpus: u8) -> Result<()> {
    let bytes = build(num_cpus, EBDA_START)?;
    mem.write_slice(&bytes, GuestAddress(EBDA_START))
        .map_err(|_| Error::Setup("writing MP table"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(b: &[u8]) -> u8 {
        b.iter().fold(0u8, |a, x| a.wrapping_add(*x))
    }

    #[test]
    fn checksums_are_valid() {
        for cpus in [1u8, 4, MAX_CPUS] {
            let b = build(cpus, EBDA_START).unwrap();
            assert_eq!(&b[0..4], b"_MP_");
            assert_eq!(sum(&b[..16]), 0, "floating pointer checksum");
            let len = u16::from_le_bytes([b[20], b[21]]) as usize;
            assert_eq!(&b[16..20], b"PCMP");
            assert_eq!(sum(&b[16..16 + len]), 0, "config table checksum");
        }
    }

    #[test]
    fn entry_count_matches() {
        let b = build(4, EBDA_START).unwrap();
        let count = u16::from_le_bytes([b[16 + 34], b[16 + 35]]);
        assert_eq!(count, 4 + 1 + 1 + 24 + 2);
    }

    #[test]
    fn pointer_points_at_table() {
        let b = build(2, EBDA_START).unwrap();
        let ptr = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as u64;
        assert_eq!(ptr, EBDA_START + 16);
    }

    #[test]
    fn too_many_cpus_rejected() {
        assert!(build(MAX_CPUS + 1, EBDA_START).is_err());
        assert!(build(0, EBDA_START).is_err());
    }
}
