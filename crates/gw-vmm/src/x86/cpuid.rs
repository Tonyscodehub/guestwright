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
    fn shift_widths() {
        assert_eq!(shift_for(1), 0);
        assert_eq!(shift_for(2), 1);
        assert_eq!(shift_for(3), 2);
        assert_eq!(shift_for(32), 5);
    }
}
