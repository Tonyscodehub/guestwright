//! Initial vCPU register state for 64-bit direct kernel boot.

use kvm_bindings::{kvm_fpu, kvm_msr_entry, kvm_regs, kvm_sregs, Msrs};
use kvm_ioctls::VcpuFd;
use vm_memory::{Address, Bytes, GuestMemory};

use super::gdt::{segment_from_gdt, BOOT_GDT};
use crate::layout::*;
use crate::{Error, Result};

const X86_CR0_PE: u64 = 1 << 0;
const X86_CR0_ET: u64 = 1 << 4;
const X86_CR0_PG: u64 = 1 << 31;
const X86_CR4_PAE: u64 = 1 << 5;
const X86_CR4_OSFXSR: u64 = 1 << 9;
const X86_CR4_OSXMMEXCPT: u64 = 1 << 10;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

const MSR_IA32_SYSENTER_CS: u32 = 0x174;
const MSR_IA32_SYSENTER_ESP: u32 = 0x175;
const MSR_IA32_SYSENTER_EIP: u32 = 0x176;
const MSR_STAR: u32 = 0xc000_0081;
const MSR_LSTAR: u32 = 0xc000_0082;
const MSR_CSTAR: u32 = 0xc000_0083;
const MSR_SYSCALL_MASK: u32 = 0xc000_0084;
const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;
const MSR_IA32_TSC: u32 = 0x10;
const MSR_IA32_MISC_ENABLE: u32 = 0x1a0;
const MSR_IA32_MISC_ENABLE_FAST_STRING: u64 = 1;
const MSR_MTRR_DEF_TYPE: u32 = 0x2ff;
/// MTRRs enabled, default type write-back.
const MTRR_ENABLE_WB: u64 = (1 << 11) | 6;

/// General-purpose registers: start at the 64-bit entry with RSI pointing at
/// the zero page, as the x86 boot protocol requires.
pub fn setup_regs(vcpu: &VcpuFd, entry: u64) -> Result<()> {
    let regs = kvm_regs {
        rflags: 0x2,
        rip: entry,
        rsp: BOOT_STACK_POINTER,
        rbp: BOOT_STACK_POINTER,
        rsi: ZERO_PAGE_START.raw_value(),
        ..Default::default()
    };
    vcpu.set_regs(&regs).map_err(Error::Vcpu)
}

pub fn setup_fpu(vcpu: &VcpuFd) -> Result<()> {
    let fpu = kvm_fpu {
        fcw: 0x37f,
        mxcsr: 0x1f80,
        ..Default::default()
    };
    vcpu.set_fpu(&fpu).map_err(Error::Vcpu)
}

pub fn setup_msrs(vcpu: &VcpuFd) -> Result<()> {
    let entry = |index, data| kvm_msr_entry {
        index,
        data,
        ..Default::default()
    };
    let entries = [
        entry(MSR_IA32_SYSENTER_CS, 0),
        entry(MSR_IA32_SYSENTER_ESP, 0),
        entry(MSR_IA32_SYSENTER_EIP, 0),
        entry(MSR_STAR, 0),
        entry(MSR_CSTAR, 0),
        entry(MSR_KERNEL_GS_BASE, 0),
        entry(MSR_SYSCALL_MASK, 0),
        entry(MSR_LSTAR, 0),
        entry(MSR_IA32_TSC, 0),
        entry(MSR_IA32_MISC_ENABLE, MSR_IA32_MISC_ENABLE_FAST_STRING),
        entry(MSR_MTRR_DEF_TYPE, MTRR_ENABLE_WB),
    ];
    let msrs = Msrs::from_entries(&entries).map_err(|_| Error::Setup("MSR list"))?;
    let written = vcpu.set_msrs(&msrs).map_err(Error::Vcpu)?;
    if written != entries.len() {
        return Err(Error::Setup("KVM rejected some boot MSRs"));
    }
    Ok(())
}

/// Write the GDT/IDT and identity-mapped page tables into guest memory.
/// Done once per VM; every vCPU uses the same tables.
pub fn write_boot_tables<M: GuestMemory>(mem: &M) -> Result<()> {
    for (i, entry) in BOOT_GDT.iter().enumerate() {
        mem.write_obj(*entry, GDT_START.unchecked_add(i as u64 * 8))
            .map_err(|_| Error::Setup("writing GDT"))?;
    }
    mem.write_obj(0u64, IDT_START)
        .map_err(|_| Error::Setup("writing IDT"))?;

    // PML4[0] -> PDPT; PDPT[0..4] -> four PDs of 2 MiB pages = 4 GiB identity map.
    mem.write_obj(PDPTE_START.raw_value() | 0x03, PML4_START)
        .map_err(|_| Error::Setup("writing PML4"))?;
    for gib in 0..4u64 {
        let pd = PDE_START.raw_value() + gib * 0x1000;
        mem.write_obj(pd | 0x03, PDPTE_START.unchecked_add(gib * 8))
            .map_err(|_| Error::Setup("writing PDPT"))?;
        for i in 0..512u64 {
            let phys = (gib << 30) | (i << 21);
            // present | writable | page size (2 MiB)
            mem.write_obj(phys | 0x83, vm_memory::GuestAddress(pd + i * 8))
                .map_err(|_| Error::Setup("writing PD"))?;
        }
    }
    Ok(())
}

/// Special registers: long mode, paging on, flat segments.
pub fn setup_sregs(vcpu: &VcpuFd) -> Result<()> {
    let mut sregs: kvm_sregs = vcpu.get_sregs().map_err(Error::Vcpu)?;

    let code = segment_from_gdt(BOOT_GDT[1], 1);
    let data = segment_from_gdt(BOOT_GDT[2], 2);
    let tss = segment_from_gdt(BOOT_GDT[3], 3);

    sregs.gdt.base = GDT_START.raw_value();
    sregs.gdt.limit = (BOOT_GDT.len() * 8 - 1) as u16;
    sregs.idt.base = IDT_START.raw_value();
    sregs.idt.limit = 7;

    sregs.cs = code;
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.tr = tss;

    sregs.cr3 = PML4_START.raw_value();
    sregs.cr4 |= X86_CR4_PAE | X86_CR4_OSFXSR | X86_CR4_OSXMMEXCPT;
    sregs.cr0 |= X86_CR0_PE | X86_CR0_ET | X86_CR0_PG;
    sregs.efer |= EFER_LME | EFER_LMA;

    vcpu.set_sregs(&sregs).map_err(Error::Vcpu)
}

/// Local APIC: LINT0 as ExtINT (so the legacy PIC can deliver) and LINT1 as NMI.
pub fn setup_lapic(vcpu: &VcpuFd) -> Result<()> {
    const APIC_LVT0: usize = 0x350;
    const APIC_LVT1: usize = 0x360;
    const DM_EXTINT: u32 = 0x7;
    const DM_NMI: u32 = 0x4;

    let mut lapic = vcpu.get_lapic().map_err(Error::Vcpu)?;
    let get = |regs: &[std::os::raw::c_char], off: usize| -> u32 {
        let b: [u8; 4] = std::array::from_fn(|i| regs[off + i] as u8);
        u32::from_le_bytes(b)
    };
    let set = |regs: &mut [std::os::raw::c_char], off: usize, v: u32| {
        for (i, b) in v.to_le_bytes().iter().enumerate() {
            regs[off + i] = *b as std::os::raw::c_char;
        }
    };
    let delivery = |reg: u32, mode: u32| (reg & !0x700) | (mode << 8);

    let lvt0 = get(&lapic.regs, APIC_LVT0);
    set(&mut lapic.regs, APIC_LVT0, delivery(lvt0, DM_EXTINT));
    let lvt1 = get(&lapic.regs, APIC_LVT1);
    set(&mut lapic.regs, APIC_LVT1, delivery(lvt1, DM_NMI));

    vcpu.set_lapic(&lapic).map_err(Error::Vcpu)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_memory::{GuestAddress, GuestMemoryMmap};

    #[test]
    fn page_tables_identity_map_4gib() {
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 1 << 20)]).unwrap();
        write_boot_tables(&mem).unwrap();

        let pml4: u64 = mem.read_obj(PML4_START).unwrap();
        assert_eq!(pml4, PDPTE_START.raw_value() | 3);

        // Walk a high address by hand: 0xfee0_0000 (the LAPIC).
        let va = 0xfee0_0000u64;
        let pdpt_e: u64 = mem
            .read_obj(PDPTE_START.unchecked_add(((va >> 30) & 0x1ff) * 8))
            .unwrap();
        let pd = pdpt_e & !0xfff;
        let pd_e: u64 = mem
            .read_obj(GuestAddress(pd + ((va >> 21) & 0x1ff) * 8))
            .unwrap();
        assert_eq!(pd_e & 0x80, 0x80, "2 MiB page");
        assert_eq!(pd_e & !0x1f_ffff, va & !0x1f_ffff);
    }

    #[test]
    fn gdt_is_written() {
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 1 << 20)]).unwrap();
        write_boot_tables(&mem).unwrap();
        let cs: u64 = mem.read_obj(GDT_START.unchecked_add(8)).unwrap();
        assert_eq!(cs, BOOT_GDT[1]);
    }
}
