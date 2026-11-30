//! Guest physical address map for x86_64 guests.
//!
//! ```text
//! 0x0000_0000  real-mode IVT / BDA
//! 0x0000_0500  GDT
//! 0x0000_0520  IDT
//! 0x0000_7000  Linux zero page (boot_params)
//! 0x0000_8ff0  initial stack
//! 0x0000_9000  PML4, 0xa000 PDPT, 0xb000.. PD (identity map of the first 4 GiB)
//! 0x0002_0000  kernel command line
//! 0x0009_fc00  EBDA – MP table lives here
//! 0x000a_0000  legacy VGA / option ROM hole (reserved)
//! 0x0010_0000  kernel (HIMEM_START)
//! ...          RAM up to min(mem, 3 GiB)
//! 0x000e_0000  ACPI tables (RSDP first)
//! 0xc000_0000  32-bit MMIO hole: PCI BARs, then IOAPIC, LAPIC, and (phase 2) flash
//! 0x1_0000_0000 RAM above 4 GiB, if mem > 3 GiB
//! ```

use vm_memory::GuestAddress;

pub const GDT_START: GuestAddress = GuestAddress(0x500);
pub const IDT_START: GuestAddress = GuestAddress(0x520);
pub const ZERO_PAGE_START: GuestAddress = GuestAddress(0x7000);
pub const BOOT_STACK_POINTER: u64 = 0x8ff0;
pub const PML4_START: GuestAddress = GuestAddress(0x9000);
pub const PDPTE_START: GuestAddress = GuestAddress(0xa000);
/// Four page-directory pages, one per GiB, so the identity map covers 4 GiB.
pub const PDE_START: GuestAddress = GuestAddress(0xb000);
pub const CMDLINE_START: GuestAddress = GuestAddress(0x20000);
pub const CMDLINE_MAX_SIZE: usize = 0x10000;
pub const EBDA_START: u64 = 0x9fc00;
pub const HIMEM_START: GuestAddress = GuestAddress(0x10_0000);

/// Start of the 32-bit MMIO hole. RAM below 4 GiB stops here.
pub const MMIO_HOLE_START: u64 = 0xc000_0000;
pub const MMIO_HOLE_END: u64 = 0x1_0000_0000;
pub const HIGH_RAM_START: u64 = MMIO_HOLE_END;

/// ACPI tables live in the BIOS area, which the E820 map marks reserved.
pub const ACPI_START: u64 = 0xe0000;
pub const ACPI_MAX_SIZE: u64 = 0x20000;

/// 32-bit PCI memory window, inside the MMIO hole, below the IOAPIC.
pub const PCI_MMIO_START: u64 = MMIO_HOLE_START;
pub const PCI_MMIO_END: u64 = 0xfe00_0000;

/// PCI configuration mechanism #1 (CONFIG_ADDRESS at 0xCF8, data at 0xCFC);
/// a byte write to 0xCF9 is the reset control register.
pub const PCI_CONFIG_PORT: u16 = 0xcf8;
pub const RESET_PORT: u16 = 0xcf9;
pub const RESET_VALUE: u8 = 0x06;

/// ACPI power management block: PM1 event (4 bytes), PM1 control (2), PM timer (4).
pub const PM_BASE: u16 = 0x600;
pub const PM1_CNT_OFFSET: u16 = 4;
pub const PM_TMR_OFFSET: u16 = 8;
pub const PM_LEN: u16 = 12;
/// The ACPI System Control Interrupt.
pub const SCI_IRQ: u32 = 9;

/// PCI slots on bus 0 (slot 0 is the host bridge).
pub const PCI_SLOTS: u8 = 8;

/// INTA# of PCI slot `slot` is wired straight to IOAPIC pin 16 + n.
pub const fn pci_intx_gsi(slot: u8) -> u32 {
    16 + ((slot as u32).wrapping_sub(1) % 8)
}

pub const IOAPIC_START: u64 = 0xfec0_0000;
pub const APIC_START: u64 = 0xfee0_0000;

/// KVM needs three pages for the TSS and one for the identity map, inside
/// the MMIO hole and away from anything else.
pub const KVM_TSS_ADDRESS: u64 = 0xfffb_d000;
pub const KVM_IDENTITY_MAP_ADDRESS: u64 = 0xfffb_c000;

/// Split guest RAM into the regions that sit either side of the MMIO hole.
pub fn ram_regions(mem_bytes: u64) -> Vec<(GuestAddress, usize)> {
    if mem_bytes <= MMIO_HOLE_START {
        vec![(GuestAddress(0), mem_bytes as usize)]
    } else {
        vec![
            (GuestAddress(0), MMIO_HOLE_START as usize),
            (
                GuestAddress(HIGH_RAM_START),
                (mem_bytes - MMIO_HOLE_START) as usize,
            ),
        ]
    }
}

const _: () = assert!(PCI_MMIO_END <= IOAPIC_START);
const _: () = assert!(ACPI_START + ACPI_MAX_SIZE <= HIMEM_START.0);

/// E820 entry types.
pub const E820_RAM: u32 = 1;
pub const E820_RESERVED: u32 = 2;

/// The E820 map handed to the guest: (address, size, type).
pub fn e820_map(mem_bytes: u64) -> Vec<(u64, u64, u32)> {
    let low_end = mem_bytes.min(MMIO_HOLE_START);
    let mut map = vec![
        (0, EBDA_START, E820_RAM),
        (EBDA_START, HIMEM_START.0 - EBDA_START, E820_RESERVED),
        (HIMEM_START.0, low_end - HIMEM_START.0, E820_RAM),
    ];
    if mem_bytes > MMIO_HOLE_START {
        map.push((HIGH_RAM_START, mem_bytes - MMIO_HOLE_START, E820_RAM));
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_guest_is_one_region() {
        let r = ram_regions(512 << 20);
        assert_eq!(r, vec![(GuestAddress(0), 512 << 20)]);
    }

    #[test]
    fn large_guest_skips_the_mmio_hole() {
        let r = ram_regions(8 << 30);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].1 as u64, MMIO_HOLE_START);
        assert_eq!(r[1].0, GuestAddress(HIGH_RAM_START));
        assert_eq!(r[0].1 as u64 + r[1].1 as u64, 8 << 30);
    }

    #[test]
    fn e820_accounts_for_all_ram() {
        for mem in [256u64 << 20, 3 << 30, 6 << 30] {
            let ram: u64 = e820_map(mem)
                .iter()
                .filter(|e| e.2 == E820_RAM)
                .map(|e| e.1)
                .sum();
            // Only the EBDA..1 MiB window is withheld.
            assert_eq!(ram, mem - (HIMEM_START.0 - EBDA_START));
        }
    }
}
