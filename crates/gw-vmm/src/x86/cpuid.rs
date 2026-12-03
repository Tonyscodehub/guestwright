//! Per-vCPU CPUID: start from what KVM supports and patch in topology.

use kvm_bindings::CpuId;

const LEAF_FEATURES: u32 = 0x1;
const LEAF_EXT_TOPOLOGY: u32 = 0xb;
const LEAF_EXT_TOPOLOGY_V2: u32 = 0x1f;
const ECX_HYPERVISOR: u32 = 1 << 31;
const EDX_HTT: u32 = 1 << 28;

const LEAF_CACHE: u32 = 0x4;
const LEAF_AMD_FEATURES: u32 = 0x8000_0001;
const LEAF_AMD_SIZES: u32 = 0x8000_0008;
const LEAF_AMD_CACHE: u32 = 0x8000_001d;
const LEAF_AMD_TOPOLOGY: u32 = 0x8000_001e;
/// "AuthenticAMD" starts with "Auth".
const AMD_EBX: u32 = 0x6874_7541;
const ECX_CMP_LEGACY: u32 = 1 << 1;

/// The cache description in leaf 4 or 0x8000001D, rewritten for `count`
/// single-threaded cores in one package sharing the L3.
fn cache_sharing(eax: u32, count: u8, with_cores: bool) -> u32 {
    if eax & 0x1f == 0 {
        return eax; // no more caches
    }
    let level = (eax >> 5) & 7;
    let sharing = if level >= 3 { count as u32 - 1 } else { 0 };
    let mut v = (eax & 0x3fff) | (sharing & 0xfff) << 14;
    if with_cores {
        // Intel: cores per package − 1.
        v |= ((count as u32 - 1) & 0x3f) << 26;
    } else {
        v |= eax & 0xfc00_0000;
    }
    v
}

/// Patch the supported CPUID for vCPU `id` out of `count`. All vCPUs are
/// cores of one processor package: Windows 10 and 11 (not Server) only use
/// two packages, so as separate packages the rest would sit idle.
pub fn patch(cpuid: &mut CpuId, id: u8, count: u8) {
    let count = count.max(1);
    // KVM may report only some sub-leaves of the extended topology leaf
    // (an Intel host under Hyper-V gives just the SMT level). With no core
    // level, Windows takes every vCPU for a package of its own, and Windows
    // 10/11 only use two packages. So write the whole leaf ourselves.
    let had_v2 = cpuid
        .as_slice()
        .iter()
        .any(|e| e.function == LEAF_EXT_TOPOLOGY_V2);
    let mut entries: Vec<_> = cpuid
        .as_slice()
        .iter()
        .copied()
        .filter(|e| e.function != LEAF_EXT_TOPOLOGY && e.function != LEAF_EXT_TOPOLOGY_V2)
        .collect();
    let max_basic = entries
        .iter()
        .find(|e| e.function == 0)
        .map_or(0, |e| e.eax);
    let mut leaves = vec![];
    if max_basic >= LEAF_EXT_TOPOLOGY {
        leaves.push(LEAF_EXT_TOPOLOGY);
    }
    if had_v2 && max_basic >= LEAF_EXT_TOPOLOGY_V2 {
        leaves.push(LEAF_EXT_TOPOLOGY_V2);
    }
    for function in leaves {
        for index in 0..3 {
            entries.push(kvm_bindings::kvm_cpuid_entry2 {
                function,
                index,
                flags: kvm_bindings::KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
                ..Default::default()
            });
        }
    }
    if let Ok(c) = CpuId::from_entries(&entries) {
        *cpuid = c;
    }
    let amd = cpuid
        .as_slice()
        .iter()
        .any(|e| e.function == 0 && e.ebx == AMD_EBX);
    for entry in cpuid.as_mut_slice().iter_mut() {
        match entry.function {
            LEAF_CACHE if !amd => entry.eax = cache_sharing(entry.eax, count, true),
            LEAF_AMD_CACHE if amd => entry.eax = cache_sharing(entry.eax, count, false),
            LEAF_AMD_FEATURES if amd && count > 1 => entry.ecx |= ECX_CMP_LEGACY,
            LEAF_AMD_SIZES if amd => {
                // ECX[15:12] APIC ID bits for the core, ECX[7:0] cores − 1.
                entry.ecx = (entry.ecx & !0xf0ff) | shift_for(count) << 12 | (count as u32 - 1);
            }
            LEAF_AMD_TOPOLOGY if amd => {
                entry.eax = id as u32; // extended APIC ID
                entry.ebx = id as u32; // core ID, one thread per core
                entry.ecx = 0; // node 0, one node
                entry.edx = 0;
            }
            LEAF_FEATURES => {
                // EBX[31:24] initial APIC ID, EBX[23:16] logical processor count.
                entry.ebx =
                    (entry.ebx & 0x0000_ffff) | ((id as u32) << 24) | ((count as u32) << 16);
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

/// Make sure the processor has a name (CPUID 0x80000002–4). KVM passes the
/// host's on, but a host that is itself a VM may have none to pass; then
/// use the name Linux knows (`model name` in /proc/cpuinfo).
pub fn ensure_brand(cpuid: &mut CpuId) {
    let has = |c: &CpuId| {
        c.as_slice().iter().any(|e| {
            (0x8000_0002..=0x8000_0004).contains(&e.function)
                && (e.eax | e.ebx | e.ecx | e.edx) != 0
        })
    };
    if has(cpuid) {
        return;
    }
    let name = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|t| {
            t.lines()
                .find(|l| l.starts_with("model name"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
        })
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Guestwright virtual CPU".into());
    set_brand(cpuid, &name);
}

/// Write `name` (up to 47 bytes) into the brand-string leaves.
pub fn set_brand(cpuid: &mut CpuId, name: &str) {
    let mut bytes = [0u8; 48];
    let n = name.len().min(47);
    bytes[..n].copy_from_slice(&name.as_bytes()[..n]);
    let word = |i: usize| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
    let mut entries: Vec<_> = cpuid
        .as_slice()
        .iter()
        .copied()
        .filter(|e| !(0x8000_0002..=0x8000_0004).contains(&e.function))
        .collect();
    for (k, f) in (0x8000_0002u32..=0x8000_0004).enumerate() {
        entries.push(kvm_bindings::kvm_cpuid_entry2 {
            function: f,
            eax: word(k * 4),
            ebx: word(k * 4 + 1),
            ecx: word(k * 4 + 2),
            edx: word(k * 4 + 3),
            ..Default::default()
        });
    }
    // The extended maximum leaf must reach them.
    for e in entries.iter_mut() {
        if e.function == 0x8000_0000 && e.eax < 0x8000_0004 {
            e.eax = 0x8000_0004;
        }
    }
    if let Ok(c) = CpuId::from_entries(&entries) {
        *cpuid = c;
    }
}

/// Log the leaves that describe the processor's topology, for diagnosis.
pub fn log_topology(cpuid: &CpuId) {
    let mut parts = vec![];
    for e in cpuid.as_slice() {
        let interesting = matches!(
            e.function,
            0 | 1
                | 4
                | 0xb
                | 0x1f
                | 0x8000_0000
                | 0x8000_0001
                | 0x8000_0008
                | 0x8000_001d
                | 0x8000_001e
        );
        if interesting {
            parts.push(format!(
                "{:#x}.{}: {:08x} {:08x} {:08x} {:08x}",
                e.function, e.index, e.eax, e.ebx, e.ecx, e.edx
            ));
        }
    }
    log::info!("CPUID topology (vcpu0): {}", parts.join(" | "));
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
    let leaf =
        |function: u32, eax: u32, ebx: u32, ecx: u32, edx: u32| kvm_bindings::kvm_cpuid_entry2 {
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
        (
            base | SYNIC | SYNTHETIC_TIMERS,
            FREQUENCY_MSRS_AVAILABLE | STIMER_DIRECT_MODE,
        )
    } else {
        (base, FREQUENCY_MSRS_AVAILABLE)
    };
    let recommendations =
        APIC_ACCESS_RECOMMENDED | RELAXED_TIMING | if synic { DEPRECATING_AEOI } else { 0 };
    let entries = [
        // Max leaf, then "Microsoft Hv".
        leaf(
            KVM_BASE,
            KVM_BASE + 4,
            sig(b"Micr"),
            sig(b"osof"),
            sig(b"t Hv"),
        ),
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
        // Like an Intel host under Hyper-V: only the SMT level of leaf 0xB.
        CpuId::from_entries(&[
            kvm_cpuid_entry2 {
                function: 0,
                eax: 0x1c,
                ..Default::default()
            },
            e(1, 0),
            e(0xb, 0),
        ])
        .unwrap()
    }

    fn find(c: &CpuId, function: u32, index: u32) -> kvm_cpuid_entry2 {
        *c.as_slice()
            .iter()
            .find(|e| e.function == function && e.index == index)
            .unwrap()
    }

    fn entry(function: u32, index: u32, eax: u32, ebx: u32) -> kvm_cpuid_entry2 {
        kvm_cpuid_entry2 {
            function,
            index,
            eax,
            ebx,
            ..Default::default()
        }
    }

    #[test]
    fn brand_string_is_filled_in() {
        let mut c = CpuId::from_entries(&[
            entry(0x8000_0000, 0, 0x8000_0008, 0),
            entry(0x8000_0002, 0, 0, 0),
        ])
        .unwrap();
        set_brand(&mut c, "Intel(R) Core(TM) i7-13700HX");
        let (_, b, _, _) = crate::smbios::cpu_details(c.as_slice());
        assert_eq!(b, "Intel(R) Core(TM) i7-13700HX");
        assert_eq!(
            c.as_slice()
                .iter()
                .filter(|e| e.function == 0x8000_0002)
                .count(),
            1
        );
    }

    #[test]
    fn intel_caches_describe_one_package() {
        let mut c = CpuId::from_entries(&[
            entry(0, 0, 0x16, 0x756e_6547), // "Genu"
            entry(4, 0, 0x1c00_4121, 0),    // L1d, shared by 2, 8 cores on the host
            entry(4, 3, 0x1c03_c163, 0),    // L3, shared by 16
            entry(4, 4, 0, 0),
        ])
        .unwrap();
        patch(&mut c, 1, 6);
        let s = c.as_slice();
        assert_eq!(s[1].eax >> 26, 5, "six cores per package");
        assert_eq!((s[1].eax >> 14) & 0xfff, 0, "L1 not shared");
        assert_eq!(s[1].eax & 0x3fff, 0x0121, "cache type and level kept");
        assert_eq!((s[2].eax >> 14) & 0xfff, 5, "L3 shared by all six");
        assert_eq!(s[3].eax, 0, "end of list untouched");
    }

    #[test]
    fn amd_leaves_describe_one_package() {
        let mut c = CpuId::from_entries(&[
            entry(0, 0, 0x10, AMD_EBX),
            entry(0x8000_0001, 0, 0, 0),
            entry(0x8000_0008, 0, 0x3030, 0),
            entry(0x8000_001d, 3, 0x0003_c163, 0),
            entry(0x8000_001e, 0, 0, 0x100),
            entry(4, 0, 0x1234_5678, 0),
        ])
        .unwrap();
        patch(&mut c, 2, 4);
        let s = c.as_slice();
        assert_ne!(s[1].ecx & ECX_CMP_LEGACY, 0);
        assert_eq!(s[2].ecx & 0xff, 3, "four cores");
        assert_eq!((s[2].ecx >> 12) & 0xf, 2, "two APIC ID bits for the core");
        assert_eq!((s[3].eax >> 14) & 0xfff, 3, "L3 shared by all four");
        assert_eq!((s[4].eax, s[4].ebx, s[4].ecx), (2, 2, 0));
        assert_eq!(s[5].eax, 0x1234_5678, "Intel leaf left alone on AMD");
    }

    #[test]
    fn apic_id_and_hypervisor_bit() {
        let mut c = cpuid();
        patch(&mut c, 3, 4);
        let leaf1 = find(&c, 1, 0);
        assert_eq!(leaf1.ebx >> 24, 3);
        assert_eq!((leaf1.ebx >> 16) & 0xff, 4);
        assert_eq!(leaf1.ebx & 0xffff, 0x0800, "CLFLUSH size kept");
        assert_ne!(leaf1.ecx & ECX_HYPERVISOR, 0);
        // The whole of leaf 0xB, even though KVM only gave the first level.
        let (smt, core, end) = (find(&c, 0xb, 0), find(&c, 0xb, 1), find(&c, 0xb, 2));
        assert_eq!((smt.eax, smt.ebx, smt.ecx >> 8, smt.edx), (0, 1, 1, 3));
        assert_eq!(
            (core.eax, core.ebx, core.ecx >> 8, core.edx),
            (2, 4, 2, 3),
            "four cores in one package"
        );
        assert_eq!((end.ebx, end.ecx >> 8), (0, 0), "no more levels");
        assert_ne!(
            core.flags & kvm_bindings::KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
            0
        );
    }

    #[test]
    fn hyperv_leaves_and_relocated_kvm() {
        let mut c = CpuId::from_entries(&[
            kvm_cpuid_entry2 {
                function: KVM_BASE,
                eax: KVM_BASE + 1,
                ebx: 0x4b4d_564b,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: KVM_BASE + 1,
                eax: 0xff,
                ..Default::default()
            },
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
        assert_eq!(
            find(KVM_BASE + 1).unwrap().eax,
            u32::from_le_bytes(*b"Hv#1")
        );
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
        let f = c
            .as_slice()
            .iter()
            .find(|e| e.function == KVM_BASE + 3)
            .unwrap();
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
