//! Per-vCPU CPUID: start from what KVM supports and patch in topology.

use kvm_bindings::CpuId;

const LEAF_FEATURES: u32 = 0x1;
const LEAF_EXT_TOPOLOGY: u32 = 0xb;
const LEAF_EXT_TOPOLOGY_V2: u32 = 0x1f;
const ECX_HYPERVISOR: u32 = 1 << 31;
const EDX_HTT: u32 = 1 << 28;

/// Patch the supported CPUID for vCPU `id` out of `count`.
pub fn patch(cpuid: &mut CpuId, id: u8, count: u8) {
    for entry in cpuid.as_mut_slice().iter_mut() {
        match entry.function {
            LEAF_FEATURES => {
                // EBX[31:24] initial APIC ID, EBX[23:16] logical processor count.
                entry.ebx = (entry.ebx & 0x0000_ffff)
                    | ((id as u32) << 24)
                    | ((count as u32) << 16);
                entry.ecx |= ECX_HYPERVISOR;
                if count > 1 {
                    entry.edx |= EDX_HTT;
                }
            }
            LEAF_EXT_TOPOLOGY | LEAF_EXT_TOPOLOGY_V2 => {
                // x2APIC ID; present each vCPU as its own core.
                entry.edx = id as u32;
                match entry.index {
                    0 => {
                        // SMT level: one thread per core.
                        entry.eax = 0;
                        entry.ebx = 1;
                        entry.ecx = 1 << 8;
                    }
                    1 => {
                        // Core level.
                        entry.eax = shift_for(count);
                        entry.ebx = count as u32;
                        entry.ecx = (2 << 8) | 1;
                    }
                    _ => {
                        entry.eax = 0;
                        entry.ebx = 0;
                        entry.ecx = entry.index;
                    }
                }
            }
            _ => {}
        }
    }
}

const KVM_BASE: u32 = 0x4000_0000;
/// Where KVM's own paravirt leaves move to when Hyper-V's take their place
/// (the same as QEMU, so Linux guests still find KVM).
const KVM_RELOCATED: u32 = 0x4000_0100;

/// Present a Hyper-V-compatible hypervisor to Windows (KVM implements the
/// MSRs behind these). What matters most:
/// * reference TSC page + time reference counter: Windows reads the time
///   from memory instead of the ACPI PM timer, which costs a VM exit per
///   read (painfully slow when nested);
/// * relaxed timing: no watchdog bugchecks when the host is busy;
/// * APIC access via MSRs and VP index.
///
/// This is QEMU's hv-time, hv-relaxed, hv-vapic, hv-vpindex and
/// hv-spinlocks set.
/// `synic`: KVM's SynIC is enabled on this vCPU, so offer it and the
/// synthetic timers (including direct mode) and the frequency MSRs.
pub fn add_hyperv(cpuid: &mut CpuId, synic: bool) {
    // Move KVM's leaves out of the way.
    for e in cpuid.as_mut_slice().iter_mut() {
        if e.function == KVM_BASE {
            e.function = KVM_RELOCATED;
            e.eax = KVM_RELOCATED + 1;
        } else if e.function == KVM_BASE + 1 {
            e.function = KVM_RELOCATED + 1;
        }
    }
    let sig = |s: &[u8; 4]| u32::from_le_bytes(*s);
    let leaf = |function: u32, eax: u32, ebx: u32, ecx: u32, edx: u32| kvm_bindings::kvm_cpuid_entry2 {
        function,
        index: 0,
        flags: 0,
        eax,
        ebx,
        ecx,
        edx,
        ..Default::default()
    };
    const TIME_REF_COUNT: u32 = 1 << 1;
    const APIC_ACCESS: u32 = 1 << 4;
    const HYPERCALL: u32 = 1 << 5;
    const VP_INDEX: u32 = 1 << 6;
    const REFERENCE_TSC: u32 = 1 << 9;
    const APIC_ACCESS_RECOMMENDED: u32 = 1 << 3;
    const RELAXED_TIMING: u32 = 1 << 5;
    const SYNIC: u32 = 1 << 2;
    const SYNTHETIC_TIMERS: u32 = 1 << 3;
    const FREQUENCY_MSRS: u32 = 1 << 11;
    // EDX of leaf 3.
    const FREQUENCY_MSRS_AVAILABLE: u32 = 1 << 8;
    const STIMER_DIRECT_MODE: u32 = 1 << 19;
    // Leaf 4: don't use SynIC auto-EOI, which would disable APIC
    // virtualisation in KVM.
    const DEPRECATING_AEOI: u32 = 1 << 9;
    let base = TIME_REF_COUNT | APIC_ACCESS | HYPERCALL | VP_INDEX | REFERENCE_TSC | FREQUENCY_MSRS;
    let (features, features_edx) = if synic {
        (base | SYNIC | SYNTHETIC_TIMERS, FREQUENCY_MSRS_AVAILABLE | STIMER_DIRECT_MODE)
    } else {
        (base, FREQUENCY_MSRS_AVAILABLE)
    };
    let recommendations = APIC_ACCESS_RECOMMENDED | RELAXED_TIMING | if synic { DEPRECATING_AEOI } else { 0 };
    let entries = [
        // Max leaf, then "Microsoft Hv".
        leaf(KVM_BASE, KVM_BASE + 4, sig(b"Micr"), sig(b"osof"), sig(b"t Hv")),
        // Interface "Hv#1".
        leaf(KVM_BASE + 1, sig(b"Hv#1"), 0, 0, 0),
        // Version: build 7100, 6.1 (what QEMU reports).
        leaf(KVM_BASE + 2, 0x0000_1bbc, 0x0006_0001, 0, 0),
        leaf(KVM_BASE + 3, features, 0, 0, features_edx),
        // Recommendations; EBX = spinlock retries before notifying: never.
        leaf(KVM_BASE + 4, recommendations, 0xffff_ffff, 0, 0),
    ];
    for e in entries {
        if cpuid.push(e).is_err() {
            log::warn!("CPUID table full; Hyper-V enlightenments incomplete");
            return;
        }
    }
}

/// Bits needed to hold an APIC ID for `count` CPUs.
fn shift_for(count: u8) -> u32 {
    let mut s = 0;
    while (1u32 << s) < count as u32 {
        s += 1;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_bindings::kvm_cpuid_entry2;

    fn cpuid() -> CpuId {
        let e = |function, index| kvm_cpuid_entry2 {
            function,
            index,
            ebx: 0x0000_0800,
            ..Default::default()
        };
        CpuId::from_entries(&[e(1, 0), e(0xb, 0), e(0xb, 1), e(0xb, 2)]).unwrap()
    }

    #[test]
    fn apic_id_and_hypervisor_bit() {
        let mut c = cpuid();
        patch(&mut c, 3, 4);
        let leaf1 = c.as_slice()[0];
        assert_eq!(leaf1.ebx >> 24, 3);
        assert_eq!((leaf1.ebx >> 16) & 0xff, 4);
        assert_eq!(leaf1.ebx & 0xffff, 0x0800, "CLFLUSH size kept");
        assert_ne!(leaf1.ecx & ECX_HYPERVISOR, 0);
        assert_eq!(c.as_slice()[1].edx, 3);
        assert_eq!(c.as_slice()[2].ebx, 4);
    }

    #[test]
    fn hyperv_leaves_and_relocated_kvm() {
        let mut c = CpuId::from_entries(&[
            kvm_cpuid_entry2 { function: KVM_BASE, eax: KVM_BASE + 1, ebx: 0x4b4d_564b, ..Default::default() },
            kvm_cpuid_entry2 { function: KVM_BASE + 1, eax: 0xff, ..Default::default() },
        ])
        .unwrap();
        add_hyperv(&mut c, true);
        let find = |f: u32| c.as_slice().iter().find(|e| e.function == f).copied();
        let hv = find(KVM_BASE).unwrap();
        let mut name = vec![];
        for r in [hv.ebx, hv.ecx, hv.edx] {
            name.extend_from_slice(&r.to_le_bytes());
        }
        assert_eq!(name, b"Microsoft Hv");
        assert_eq!(hv.eax, KVM_BASE + 4);
        assert_eq!(find(KVM_BASE + 1).unwrap().eax, u32::from_le_bytes(*b"Hv#1"));
        let features = find(KVM_BASE + 3).unwrap();
        assert_ne!(features.eax & (1 << 9), 0, "reference TSC page");
        assert_eq!(features.eax & 0b1100, 0b1100, "SynIC and synthetic timers");
        assert_ne!(features.edx & (1 << 19), 0, "direct-mode timers");
        assert_ne!(find(KVM_BASE + 4).unwrap().eax & (1 << 9), 0, "no auto-EOI");
        let kvm = find(KVM_RELOCATED).unwrap();
        assert_eq!(kvm.ebx, 0x4b4d_564b, "KVM signature kept");
        assert_eq!(kvm.eax, KVM_RELOCATED + 1);
        assert_eq!(find(KVM_RELOCATED + 1).unwrap().eax, 0xff);
    }

    #[test]
    fn no_synic_means_no_timers_offered() {
        let mut c = CpuId::from_entries(&[]).unwrap();
        add_hyperv(&mut c, false);
        let f = c.as_slice().iter().find(|e| e.function == KVM_BASE + 3).unwrap();
        assert_eq!(f.eax & 0b1100, 0);
        assert_eq!(f.edx & (1 << 19), 0);
    }

    #[test]
    fn shift_widths() {
        assert_eq!(shift_for(1), 0);
        assert_eq!(shift_for(2), 1);
        assert_eq!(shift_for(3), 2);
        assert_eq!(shift_for(32), 5);
    }
}
