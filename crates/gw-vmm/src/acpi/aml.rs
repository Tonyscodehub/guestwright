//! A small ACPI Machine Language (AML) encoder: just enough to build the
//! DSDT that describes the virtual machine's devices.
//!
//! Encodings follow the ACPI 6.5 specification, section 20 (AML), and the
//! resource descriptors in section 6.4.

/// Something that can be written as AML bytes.
pub trait Aml {
    fn to_aml(&self, out: &mut Vec<u8>);

    fn aml_bytes(&self) -> Vec<u8> {
        let mut v = vec![];
        self.to_aml(&mut v);
        v
    }
}

const ZERO_OP: u8 = 0x00;
const ONE_OP: u8 = 0x01;
const NAME_OP: u8 = 0x08;
const BYTE_PREFIX: u8 = 0x0a;
const WORD_PREFIX: u8 = 0x0b;
const DWORD_PREFIX: u8 = 0x0c;
const STRING_PREFIX: u8 = 0x0d;
const QWORD_PREFIX: u8 = 0x0e;
const SCOPE_OP: u8 = 0x10;
const BUFFER_OP: u8 = 0x11;
const PACKAGE_OP: u8 = 0x12;
const EXT_OP_PREFIX: u8 = 0x5b;
const DEVICE_OP: u8 = 0x82;
const ROOT_CHAR: u8 = b'\\';
const DUAL_NAME_PREFIX: u8 = 0x2e;
const MULTI_NAME_PREFIX: u8 = 0x2f;

/// PkgLength: the length of everything that follows the opcode, including
/// the PkgLength bytes themselves (ACPI 20.2.4).
pub fn pkg_length(body_len: usize) -> Vec<u8> {
    // Try 1..=4 encoding bytes until the total fits.
    for n in 1..=4usize {
        let total = body_len + n;
        match n {
            1 if total < 0x40 => return vec![total as u8],
            2 if total < 0x1000 => return vec![(1 << 6) | (total & 0xf) as u8, (total >> 4) as u8],
            3 if total < 0x10_0000 => {
                return vec![
                    (2 << 6) | (total & 0xf) as u8,
                    (total >> 4) as u8,
                    (total >> 12) as u8,
                ]
            }
            4 if total < 0x1000_0000 => {
                return vec![
                    (3 << 6) | (total & 0xf) as u8,
                    (total >> 4) as u8,
                    (total >> 12) as u8,
                    (total >> 20) as u8,
                ]
            }
            _ => {}
        }
    }
    panic!("AML package too large: {body_len} bytes");
}

/// A name path such as `_SB_.PCI0` or `\_S5`. Segments shorter than four
/// characters are padded with '_'.
pub struct Path(pub &'static str);

fn seg(s: &str) -> [u8; 4] {
    assert!(!s.is_empty() && s.len() <= 4, "bad AML name segment {s:?}");
    let mut b = [b'_'; 4];
    b[..s.len()].copy_from_slice(s.as_bytes());
    b
}

impl Aml for Path {
    fn to_aml(&self, out: &mut Vec<u8>) {
        let mut p = self.0;
        if let Some(rest) = p.strip_prefix('\\') {
            out.push(ROOT_CHAR);
            p = rest;
        }
        let segs: Vec<&str> = p.split('.').filter(|s| !s.is_empty()).collect();
        match segs.len() {
            0 => out.push(0), // NullName
            1 => out.extend_from_slice(&seg(segs[0])),
            2 => {
                out.push(DUAL_NAME_PREFIX);
                out.extend_from_slice(&seg(segs[0]));
                out.extend_from_slice(&seg(segs[1]));
            }
            n => {
                out.push(MULTI_NAME_PREFIX);
                out.push(n as u8);
                for s in segs {
                    out.extend_from_slice(&seg(s));
                }
            }
        }
    }
}

/// An integer, in the smallest encoding.
pub struct Int(pub u64);

impl Aml for Int {
    fn to_aml(&self, out: &mut Vec<u8>) {
        match self.0 {
            0 => out.push(ZERO_OP),
            1 => out.push(ONE_OP),
            v if v <= 0xff => out.extend_from_slice(&[BYTE_PREFIX, v as u8]),
            v if v <= 0xffff => {
                out.push(WORD_PREFIX);
                out.extend_from_slice(&(v as u16).to_le_bytes());
            }
            v if v <= 0xffff_ffff => {
                out.push(DWORD_PREFIX);
                out.extend_from_slice(&(v as u32).to_le_bytes());
            }
            v => {
                out.push(QWORD_PREFIX);
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
}

/// A string constant.
pub struct Str(pub &'static str);

impl Aml for Str {
    fn to_aml(&self, out: &mut Vec<u8>) {
        out.push(STRING_PREFIX);
        out.extend_from_slice(self.0.as_bytes());
        out.push(0);
    }
}

/// EISA ID, e.g. `EisaId("PNP0A03")`, as the compressed 32-bit integer.
pub struct EisaId(pub &'static str);

impl EisaId {
    pub fn value(&self) -> u32 {
        let b = self.0.as_bytes();
        assert!(b.len() == 7, "EISA IDs are 7 characters");
        let c = |i: usize| ((b[i] - b'@') as u32) & 0x1f;
        let h = |i: usize| (b[i] as char).to_digit(16).expect("hex digit");
        let v = (c(0) << 26)
            | (c(1) << 21)
            | (c(2) << 16)
            | (h(3) << 12)
            | (h(4) << 8)
            | (h(5) << 4)
            | h(6);
        v.swap_bytes()
    }
}

impl Aml for EisaId {
    fn to_aml(&self, out: &mut Vec<u8>) {
        out.push(DWORD_PREFIX);
        out.extend_from_slice(&self.value().to_le_bytes());
    }
}

/// `Name(path, value)`
pub struct Name<'a>(pub Path, pub &'a dyn Aml);

impl Aml for Name<'_> {
    fn to_aml(&self, out: &mut Vec<u8>) {
        out.push(NAME_OP);
        self.0.to_aml(out);
        self.1.to_aml(out);
    }
}

/// `Package() { ... }`
pub struct Package<'a>(pub Vec<&'a dyn Aml>);

impl Aml for Package<'_> {
    fn to_aml(&self, out: &mut Vec<u8>) {
        let mut body = vec![self.0.len() as u8];
        for e in &self.0 {
            e.to_aml(&mut body);
        }
        out.push(PACKAGE_OP);
        out.extend(pkg_length(body.len()));
        out.extend(body);
    }
}

/// A package of owned elements (handy for generated tables like _PRT).
pub struct OwnedPackage(pub Vec<Box<dyn Aml>>);

impl Aml for OwnedPackage {
    fn to_aml(&self, out: &mut Vec<u8>) {
        Package(self.0.iter().map(|b| b.as_ref()).collect()).to_aml(out);
    }
}

/// `Scope(path) { ... }`
pub struct Scope<'a>(pub Path, pub Vec<&'a dyn Aml>);

impl Aml for Scope<'_> {
    fn to_aml(&self, out: &mut Vec<u8>) {
        let mut body = self.0.aml_bytes();
        for c in &self.1 {
            c.to_aml(&mut body);
        }
        out.push(SCOPE_OP);
        out.extend(pkg_length(body.len()));
        out.extend(body);
    }
}

/// `Device(name) { ... }`
pub struct Device<'a>(pub Path, pub Vec<&'a dyn Aml>);

impl Aml for Device<'_> {
    fn to_aml(&self, out: &mut Vec<u8>) {
        let mut body = self.0.aml_bytes();
        for c in &self.1 {
            c.to_aml(&mut body);
        }
        out.extend_from_slice(&[EXT_OP_PREFIX, DEVICE_OP]);
        out.extend(pkg_length(body.len()));
        out.extend(body);
    }
}

/// `ResourceTemplate() { ... }`: a Buffer of resource descriptors ending
/// with an End Tag.
pub struct ResourceTemplate(pub Vec<Resource>);

#[derive(Clone, Copy, Debug)]
pub enum Resource {
    /// Small I/O port descriptor, 16-bit decode, fixed address.
    Io { base: u16, len: u8 },
    /// Small IRQ descriptor (edge, active-high: `IRQNoFlags`).
    Irq(u8),
    /// Word address space: bus number range produced by a host bridge.
    BusRange { min: u16, max: u16 },
    /// Word address space: I/O range produced by a host bridge.
    IoRange { min: u16, max: u16 },
    /// DWord address space: 32-bit memory range produced by a host bridge.
    MemRange32 { min: u32, max: u32 },
    /// QWord address space: 64-bit memory range produced by a host bridge.
    MemRange64 { min: u64, max: u64 },
    /// Extended interrupt descriptor (level, active-high, shared).
    Interrupt(u32),
    /// 32-bit fixed memory range (`Memory32Fixed`, read-write).
    Memory32Fixed { base: u32, len: u32 },
}

impl Resource {
    fn encode(&self, out: &mut Vec<u8>) {
        // General flags for bridge windows: producer, min and max fixed.
        const BRIDGE_FLAGS: u8 = 0x0c;
        match *self {
            Resource::Io { base, len } => {
                out.push(0x47);
                out.push(1); // 16-bit decode
                out.extend_from_slice(&base.to_le_bytes());
                out.extend_from_slice(&base.to_le_bytes());
                out.push(1); // alignment
                out.push(len);
            }
            Resource::Irq(irq) => {
                out.push(0x22);
                out.extend_from_slice(&(1u16 << irq).to_le_bytes());
            }
            Resource::BusRange { min, max } | Resource::IoRange { min, max } => {
                let (kind, specific) = match self {
                    Resource::BusRange { .. } => (2u8, 0u8),
                    _ => (1u8, 3u8), // I/O: entire range decoded
                };
                out.push(0x88);
                out.extend_from_slice(&13u16.to_le_bytes());
                out.extend_from_slice(&[kind, BRIDGE_FLAGS, specific]);
                for v in [0u16, min, max, 0, max - min + 1] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            Resource::MemRange32 { min, max } => {
                out.push(0x87);
                out.extend_from_slice(&23u16.to_le_bytes());
                out.extend_from_slice(&[0, BRIDGE_FLAGS, 0x01]); // memory, read-write, non-cacheable
                for v in [0u32, min, max, 0, max - min + 1] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            Resource::MemRange64 { min, max } => {
                out.push(0x8a);
                out.extend_from_slice(&43u16.to_le_bytes());
                out.extend_from_slice(&[0, BRIDGE_FLAGS, 0x01]);
                for v in [0u64, min, max, 0, max - min + 1] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            Resource::Memory32Fixed { base, len } => {
                out.push(0x86);
                out.extend_from_slice(&9u16.to_le_bytes());
                out.push(1); // read-write
                out.extend_from_slice(&base.to_le_bytes());
                out.extend_from_slice(&len.to_le_bytes());
            }
            Resource::Interrupt(gsi) => {
                out.push(0x89);
                out.extend_from_slice(&6u16.to_le_bytes());
                out.push(0x01 | 0x02 | 0x08); // consumer, level, shared (active-high)
                out.push(1);
                out.extend_from_slice(&gsi.to_le_bytes());
            }
        }
    }
}

impl Aml for ResourceTemplate {
    fn to_aml(&self, out: &mut Vec<u8>) {
        let mut data = vec![];
        for r in &self.0 {
            r.encode(&mut data);
        }
        // End tag; checksum 0 means "not checked".
        data.extend_from_slice(&[0x79, 0x00]);

        let mut body = Int(data.len() as u64).aml_bytes();
        body.extend(data);
        out.push(BUFFER_OP);
        out.extend(pkg_length(body.len()));
        out.extend(body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkg_length_boundaries() {
        assert_eq!(pkg_length(0), vec![1]);
        assert_eq!(pkg_length(62), vec![63]);
        // 63 body bytes + 2 length bytes = 65 = 0x41
        assert_eq!(pkg_length(63), vec![0x41, 0x04]);
        assert_eq!(pkg_length(0x1000 - 3), vec![0x4f, 0xff]);
        assert_eq!(pkg_length(0x1000 - 2).len(), 3);
        let l = pkg_length(0x1000);
        assert_eq!(l.len(), 3);
        // Decode it back.
        let total = (l[0] & 0xf) as usize | (l[1] as usize) << 4 | (l[2] as usize) << 12;
        assert_eq!(total, 0x1000 + 3);
    }

    #[test]
    fn integers_use_smallest_encoding() {
        assert_eq!(Int(0).aml_bytes(), vec![0x00]);
        assert_eq!(Int(1).aml_bytes(), vec![0x01]);
        assert_eq!(Int(5).aml_bytes(), vec![0x0a, 5]);
        assert_eq!(Int(0x1234).aml_bytes(), vec![0x0b, 0x34, 0x12]);
        assert_eq!(Int(0x1_0000).aml_bytes(), vec![0x0c, 0, 0, 1, 0]);
        assert_eq!(Int(1 << 32).aml_bytes()[0], 0x0e);
    }

    #[test]
    fn eisa_ids_match_known_values() {
        assert_eq!(EisaId("PNP0A03").value(), 0x030a_d041);
        assert_eq!(EisaId("PNP0501").value(), 0x0105_d041);
        assert_eq!(EisaId("PNP0B00").value(), 0x000b_d041);
        assert_eq!(
            EisaId("PNP0A03").aml_bytes(),
            vec![0x0c, 0x41, 0xd0, 0x0a, 0x03]
        );
    }

    #[test]
    fn names_and_paths() {
        assert_eq!(Path("_S5").aml_bytes(), b"_S5_".to_vec());
        assert_eq!(Path("\\_SB").aml_bytes(), b"\\_SB_".to_vec());
        assert_eq!(Path("_SB.PCI0").aml_bytes(), b"\x2e_SB_PCI0".to_vec());
        assert_eq!(
            Path("\\_SB.PCI0.COM1").aml_bytes(),
            b"\\\x2f\x03_SB_PCI0COM1".to_vec()
        );
    }

    #[test]
    fn s5_package_matches_hand_assembly() {
        // Name (\_S5, Package () { 5, 5, 0, 0 })
        let five = Int(5);
        let zero = Int(0);
        let pkg = Package(vec![&five, &five, &zero, &zero]);
        let bytes = Name(Path("\\_S5"), &pkg).aml_bytes();
        assert_eq!(
            bytes,
            vec![
                0x08, b'\\', b'_', b'S', b'5', b'_', 0x12, 0x08, 0x04, 0x0a, 0x05, 0x0a, 0x05,
                0x00, 0x00
            ]
        );
    }

    #[test]
    fn resource_template_for_com1() {
        // ResourceTemplate () { IO (Decode16, 0x3F8, 0x3F8, 1, 8) IRQNoFlags () {4} }
        let rt = ResourceTemplate(vec![
            Resource::Io {
                base: 0x3f8,
                len: 8,
            },
            Resource::Irq(4),
        ]);
        assert_eq!(
            rt.aml_bytes(),
            vec![
                0x11, 0x10, 0x0a, 0x0d, // Buffer, PkgLength 16, size 13
                0x47, 0x01, 0xf8, 0x03, 0xf8, 0x03, 0x01, 0x08, // IO
                0x22, 0x10, 0x00, // IRQ 4
                0x79, 0x00, // End
            ]
        );
    }

    #[test]
    fn device_wraps_its_body() {
        let hid = EisaId("PNP0B00");
        let n = Name(Path("_HID"), &hid);
        let d = Device(Path("RTC"), vec![&n]).aml_bytes();
        assert_eq!(&d[..2], &[0x5b, 0x82]);
        assert_eq!(
            d[2] as usize,
            d.len() - 2,
            "PkgLength covers itself and the body"
        );
        assert_eq!(&d[3..7], b"RTC_");
    }

    #[test]
    fn address_descriptor_lengths() {
        for (r, size) in [
            (Resource::BusRange { min: 0, max: 0 }, 16),
            (Resource::IoRange { min: 0, max: 0xcf7 }, 16),
            (
                Resource::MemRange32 {
                    min: 0xc000_0000,
                    max: 0xfebf_ffff,
                },
                26,
            ),
            (
                Resource::MemRange64 {
                    min: 1 << 36,
                    max: (1 << 37) - 1,
                },
                46,
            ),
            (Resource::Interrupt(16), 9),
        ] {
            let mut v = vec![];
            r.encode(&mut v);
            assert_eq!(v.len(), size, "{r:?}");
            if v[0] & 0x80 != 0 {
                assert_eq!(u16::from_le_bytes([v[1], v[2]]) as usize, size - 3);
            }
        }
    }
}
