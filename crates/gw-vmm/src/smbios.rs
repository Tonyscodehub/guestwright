//! SMBIOS tables for UEFI guests, handed to OVMF through fw_cfg
//! (`etc/smbios/smbios-anchor` and `etc/smbios/smbios-tables`), as QEMU does.
//!
//! They're where Windows gets the system maker and model, the processor's
//! name and core count, and the memory layout. OVMF adds its own BIOS
//! information (type 0) when we don't.

/// What goes in the tables.
pub struct SmbiosInfo {
    pub uuid: [u8; 16],
    pub vcpus: u8,
    /// Host CPU vendor ("GenuineIntel") and brand string, from CPUID.
    pub cpu_vendor: String,
    pub cpu_brand: String,
    /// CPUID leaf 1 EAX and EDX (the processor ID).
    pub cpu_id: (u32, u32),
    pub cpu_mhz: u16,
    /// Guest RAM ranges: (start, length).
    pub ram: Vec<(u64, u64)>,
}

struct Builder {
    out: Vec<u8>,
    next_handle: u16,
}

impl Builder {
    /// Append one structure: formatted area (after the 4-byte header) and strings.
    fn add(&mut self, kind: u8, body: &[u8], strings: &[&str]) -> u16 {
        let handle = self.next_handle;
        self.next_handle += 1;
        self.out.push(kind);
        self.out.push((4 + body.len()) as u8);
        self.out.extend_from_slice(&handle.to_le_bytes());
        self.out.extend_from_slice(body);
        let strings: Vec<&str> = strings.iter().copied().filter(|s| !s.is_empty()).collect();
        if strings.is_empty() {
            self.out.extend_from_slice(&[0, 0]);
        } else {
            for s in strings {
                // Strings are ASCII; anything else becomes '?'.
                self.out.extend(
                    s.bytes()
                        .map(|b| if b.is_ascii() && b != 0 { b } else { b'?' }),
                );
                self.out.push(0);
            }
            self.out.push(0);
        }
        handle
    }
}

/// String number `n` (1-based) if `s` is non-empty, else 0 ("none"). Strings
/// must be passed to `add` in the same order, empty ones included.
fn sref(strings: &[&str], s: &str) -> u8 {
    let mut n = 0;
    for x in strings {
        if !x.is_empty() {
            n += 1;
            if std::ptr::eq(*x, s) {
                return n;
            }
        }
    }
    0
}

/// `etc/smbios/smbios-tables`.
pub fn tables(info: &SmbiosInfo) -> Vec<u8> {
    let mut b = Builder {
        out: vec![],
        next_handle: 0x100,
    };
    let version = env!("CARGO_PKG_VERSION");
    let mut serial = String::new();
    for x in &info.uuid[10..] {
        serial.push_str(&format!("{x:02X}"));
    }

    // Type 1: system.
    {
        let s: [&str; 6] = [
            "Guestwright",
            "Guestwright Virtual Machine",
            version,
            &serial,
            "Guestwright",
            "Virtual Machine",
        ];
        let mut body = vec![
            sref(&s, s[0]),
            sref(&s, s[1]),
            sref(&s, s[2]),
            sref(&s, s[3]),
        ];
        // UUID: the first three fields little-endian, as SMBIOS 2.6+ wants.
        let u = info.uuid;
        body.extend_from_slice(&[u[3], u[2], u[1], u[0], u[5], u[4], u[7], u[6]]);
        body.extend_from_slice(&u[8..]);
        body.push(6); // woken by the power switch
        body.push(sref(&s, s[4])); // SKU
        body.push(sref(&s, s[5])); // family
        b.add(1, &body, &s);
    }
    // Type 3: chassis ("other", like QEMU).
    {
        let s: [&str; 1] = ["Guestwright"];
        let mut body = vec![sref(&s, s[0]), 0x01, 0, 0, 0];
        body.extend_from_slice(&[0x03, 0x03, 0x03, 0x02]); // boot-up, PSU, thermal safe; security none
        body.extend_from_slice(&0u32.to_le_bytes()); // OEM
        body.extend_from_slice(&[0, 0, 0, 3]); // height, cords, 0 contained elements of 3 bytes
        b.add(3, &body, &s);
    }
    // Type 4: one processor package with every vCPU as a core.
    {
        let s: [&str; 3] = ["CPU 0", info.cpu_vendor.as_str(), info.cpu_brand.as_str()];
        let n = info.vcpus;
        let mut body = vec![sref(&s, s[0]), 0x03, 0xfe, sref(&s, s[1])];
        body.extend_from_slice(&info.cpu_id.0.to_le_bytes());
        body.extend_from_slice(&info.cpu_id.1.to_le_bytes());
        body.push(sref(&s, s[2]));
        body.push(0); // voltage unknown
        body.extend_from_slice(&0u16.to_le_bytes()); // external clock unknown
        body.extend_from_slice(&info.cpu_mhz.to_le_bytes()); // max speed
        body.extend_from_slice(&info.cpu_mhz.to_le_bytes()); // current speed
        body.push(0x41); // socket populated, CPU enabled
        body.push(0x01); // upgrade: other
        body.extend_from_slice(&[0xff; 6]); // no cache structures
        body.extend_from_slice(&[0, 0, 0]); // serial, asset tag, part number
        body.extend_from_slice(&[n, n, n]); // cores, enabled, threads
        body.extend_from_slice(&0x0004u16.to_le_bytes()); // 64-bit capable
        body.extend_from_slice(&0x00feu16.to_le_bytes()); // family 2: see family
        for _ in 0..3 {
            body.extend_from_slice(&(n as u16).to_le_bytes());
        }
        b.add(4, &body, &s);
    }
    // Types 16, 17 and 19: the memory.
    let total: u64 = info.ram.iter().map(|r| r.1).sum();
    let total_kib = total >> 10;
    let array = {
        let mut body = vec![0x01, 0x03, 0x06]; // other location, system memory, no error correction
        body.extend_from_slice(&(total_kib.min(0x8000_0000) as u32).to_le_bytes());
        body.extend_from_slice(&0xfffeu16.to_le_bytes()); // no error information
        body.extend_from_slice(&1u16.to_le_bytes()); // one device
        if total_kib >= 0x8000_0000 {
            body.extend_from_slice(&(total).to_le_bytes());
        } else {
            body.extend_from_slice(&0u64.to_le_bytes());
        }
        b.add(16, &body, &[])
    };
    let device = {
        let s: [&str; 2] = ["DIMM 0", "Guestwright"];
        let mut body = array.to_le_bytes().to_vec();
        body.extend_from_slice(&0xfffeu16.to_le_bytes()); // no error information
        body.extend_from_slice(&64u16.to_le_bytes()); // total width
        body.extend_from_slice(&64u16.to_le_bytes()); // data width
        let mib = total >> 20;
        if mib < 0x7fff {
            body.extend_from_slice(&(mib as u16).to_le_bytes());
        } else {
            body.extend_from_slice(&0x7fffu16.to_le_bytes());
        }
        body.push(0x09); // form factor: DIMM
        body.push(0); // not in a set
        body.push(sref(&s, s[0]));
        body.push(0); // bank
        body.push(0x07); // type: RAM
        body.extend_from_slice(&0x0002u16.to_le_bytes()); // type detail: other
        body.extend_from_slice(&0u16.to_le_bytes()); // speed unknown
        body.push(sref(&s, s[1])); // manufacturer
        body.extend_from_slice(&[0, 0, 0]); // serial, asset, part
        body.push(0); // attributes
        body.extend_from_slice(&(if mib < 0x7fff { 0 } else { mib as u32 }).to_le_bytes()); // extended size
        b.add(17, &body, &s)
    };
    let _ = device;
    for (start, len) in &info.ram {
        let mut body = vec![];
        let (s_kib, e_kib) = (start >> 10, (start + len - 1) >> 10);
        if e_kib < 0xffff_ffff {
            body.extend_from_slice(&(s_kib as u32).to_le_bytes());
            body.extend_from_slice(&(e_kib as u32).to_le_bytes());
        } else {
            body.extend_from_slice(&[0xff; 8]);
        }
        body.extend_from_slice(&array.to_le_bytes());
        body.push(1); // partition width
        if e_kib < 0xffff_ffff {
            body.extend_from_slice(&[0; 16]);
        } else {
            body.extend_from_slice(&start.to_le_bytes());
            body.extend_from_slice(&(start + len - 1).to_le_bytes());
        }
        b.add(19, &body, &[]);
    }
    // Type 32: system boot information, "no errors".
    b.add(32, &[0, 0, 0, 0, 0, 0, 0], &[]);
    // Type 127: end of table.
    b.add(127, &[], &[]);
    b.out
}

/// `etc/smbios/smbios-anchor`: an SMBIOS 3.0 entry point. OVMF checks the
/// version and the table size, then makes its own.
pub fn anchor(tables_len: usize) -> Vec<u8> {
    let mut a = b"_SM3_".to_vec();
    a.push(0); // checksum, below
    a.push(0x18);
    a.extend_from_slice(&[3, 0, 0, 1, 0]); // version 3.0, docrev 0, revision 1, reserved
    a.extend_from_slice(&(tables_len as u32).to_le_bytes());
    a.extend_from_slice(&0u64.to_le_bytes()); // address: OVMF fills it in
    let sum = a.iter().fold(0u8, |s, b| s.wrapping_add(*b));
    a[5] = 0u8.wrapping_sub(sum);
    a
}

/// The CPU details SMBIOS wants, from a CPUID table.
pub fn cpu_details(cpuid: &[kvm_bindings::kvm_cpuid_entry2]) -> (String, String, (u32, u32), u16) {
    let find = |f: u32| cpuid.iter().find(|e| e.function == f && e.index == 0);
    let regs = |e: &kvm_bindings::kvm_cpuid_entry2| [e.eax, e.ebx, e.ecx, e.edx];
    let vendor = find(0)
        .map(|e| {
            let b: Vec<u8> = [e.ebx, e.edx, e.ecx]
                .iter()
                .flat_map(|r| r.to_le_bytes())
                .collect();
            String::from_utf8_lossy(&b).into_owned()
        })
        .unwrap_or_default();
    let mut brand = vec![];
    for f in 0x8000_0002..=0x8000_0004 {
        if let Some(e) = find(f) {
            brand.extend(regs(e).iter().flat_map(|r| r.to_le_bytes()));
        }
    }
    let brand = String::from_utf8_lossy(&brand)
        .trim_matches(char::from(0))
        .trim()
        .to_string();
    let id = find(1).map(|e| (e.eax, e.edx)).unwrap_or((0, 0));
    // Leaf 0x16: base frequency in MHz, where the CPU reports it.
    let mhz = find(0x16)
        .map(|e| e.eax as u16)
        .filter(|m| *m > 0)
        .unwrap_or(2000);
    (vendor, brand, id, mhz)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> SmbiosInfo {
        SmbiosInfo {
            uuid: [0x11; 16],
            vcpus: 4,
            cpu_vendor: "GenuineIntel".into(),
            cpu_brand: "13th Gen Intel(R) Core(TM) i7-13700HX".into(),
            cpu_id: (0xb0671, 0x1f8bfbff),
            cpu_mhz: 2419,
            ram: vec![(0, 3 << 30), (1 << 32, 1 << 30)],
        }
    }

    /// Walk the structures: each header's length, then strings to a double NUL.
    fn walk(t: &[u8]) -> Vec<(u8, Vec<String>, usize)> {
        let mut out = vec![];
        let mut i = 0;
        loop {
            let kind = t[i];
            let len = t[i + 1] as usize;
            let mut j = i + len;
            let mut strings = vec![];
            if t[j] == 0 && t[j + 1] == 0 {
                j += 2;
            } else {
                loop {
                    let end = j + t[j..].iter().position(|&b| b == 0).unwrap();
                    strings.push(String::from_utf8(t[j..end].to_vec()).unwrap());
                    j = end + 1;
                    if t[j] == 0 {
                        j += 1;
                        break;
                    }
                }
            }
            out.push((kind, strings, i));
            i = j;
            if kind == 127 {
                assert_eq!(i, t.len(), "nothing after the end marker");
                return out;
            }
        }
    }

    #[test]
    fn tables_are_well_formed() {
        let t = tables(&info());
        let s = walk(&t);
        let kinds: Vec<u8> = s.iter().map(|x| x.0).collect();
        assert_eq!(kinds, vec![1, 3, 4, 16, 17, 19, 19, 32, 127]);
        assert_eq!(s[0].1[0], "Guestwright");
        assert!(
            s[2].1.iter().any(|x| x.contains("i7-13700HX")),
            "processor name"
        );
        // Type 4's core and thread counts.
        let p = s[2].2;
        assert_eq!(t[p + 1], 0x30, "SMBIOS 3.0 processor structure length");
        assert_eq!(&t[p + 0x23..p + 0x26], &[4, 4, 4]);
        let a = anchor(t.len());
        assert_eq!(a.len(), 24);
        assert_eq!(a.iter().fold(0u8, |s, b| s.wrapping_add(*b)), 0);
        assert_eq!(
            u32::from_le_bytes(a[12..16].try_into().unwrap()) as usize,
            t.len()
        );
    }

    #[test]
    fn cpu_details_from_cpuid() {
        use kvm_bindings::kvm_cpuid_entry2 as E;
        let words = |s: &[u8; 16]| -> [u32; 4] {
            let mut r = [0; 4];
            for (i, c) in s.chunks(4).enumerate() {
                r[i] = u32::from_le_bytes(c.try_into().unwrap());
            }
            r
        };
        let b1 = words(b"Intel(R) Core(TM");
        let b2 = words(b") i7 test CPU\0\0\0");
        let c = [
            E {
                function: 0,
                ebx: 0x756e_6547,
                edx: 0x4965_6e69,
                ecx: 0x6c65_746e,
                ..Default::default()
            },
            E {
                function: 1,
                eax: 0xb0671,
                edx: 7,
                ..Default::default()
            },
            E {
                function: 0x8000_0002,
                eax: b1[0],
                ebx: b1[1],
                ecx: b1[2],
                edx: b1[3],
                ..Default::default()
            },
            E {
                function: 0x8000_0003,
                eax: b2[0],
                ebx: b2[1],
                ecx: b2[2],
                edx: b2[3],
                ..Default::default()
            },
        ];
        let (v, b, id, mhz) = cpu_details(&c);
        assert_eq!(v, "GenuineIntel");
        assert_eq!(b, "Intel(R) Core(TM) i7 test CPU");
        assert_eq!(id, (0xb0671, 7));
        assert_eq!(mhz, 2000);
    }
}
