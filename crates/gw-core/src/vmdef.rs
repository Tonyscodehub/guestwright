//! A VM's definition, stored as `vm.toml` in its own folder.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEF_FILE: &str = "vm.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuestOs {
    Windows11,
    Windows10,
    Linux,
    Other,
}

impl GuestOs {
    pub const ALL: [GuestOs; 4] = [GuestOs::Windows11, GuestOs::Windows10, GuestOs::Linux, GuestOs::Other];

    pub fn label(self) -> &'static str {
        match self {
            GuestOs::Windows11 => "Windows 11",
            GuestOs::Windows10 => "Windows 10",
            GuestOs::Linux => "Linux",
            GuestOs::Other => "Other",
        }
    }

    pub fn is_windows(self) -> bool {
        matches!(self, GuestOs::Windows11 | GuestOs::Windows10)
    }

    /// Sensible defaults for the New VM wizard.
    pub fn defaults(self) -> (u8, u64, u64) {
        // (vCPUs, memory MiB, disk GiB)
        match self {
            GuestOs::Windows11 => (4, 8192, 80),
            GuestOs::Windows10 => (2, 4096, 64),
            GuestOs::Linux => (2, 2048, 20),
            GuestOs::Other => (1, 1024, 10),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum Boot {
    /// Boot a Linux kernel directly (works today).
    DirectKernel {
        kernel: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initrd: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        append: String,
    },
    /// UEFI firmware, booting from disk or an install ISO (phase 2).
    Uefi {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        iso: Option<PathBuf>,
        #[serde(default)]
        secure_boot: bool,
        /// Q35 (the default) or the older 440FX PC chipset.
        #[serde(default, skip_serializing_if = "Chipset::is_default")]
        chipset: Chipset,
    },
}

/// The chipset a UEFI VM sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Chipset {
    /// Intel Q35: PCI Express, and SMM for Secure Boot.
    #[default]
    Q35,
    /// Intel 440FX: older, without SMM (so no Secure Boot).
    Pc,
}

impl Chipset {
    pub fn is_default(&self) -> bool {
        *self == Chipset::Q35
    }

    pub fn label(&self) -> &'static str {
        match self {
            Chipset::Q35 => "Q35 (recommended)",
            Chipset::Pc => "i440FX (older)",
        }
    }
}

impl Boot {
    pub fn label(&self) -> &'static str {
        match self {
            Boot::DirectKernel { .. } => "Direct kernel boot",
            Boot::Uefi { .. } => "UEFI",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Disk {
    /// Relative paths are relative to the VM's folder.
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VmDef {
    pub name: String,
    pub id: String,
    pub guest_os: GuestOs,
    pub cpus: u8,
    pub memory_mib: u64,
    pub boot: Boot,
    #[serde(default)]
    pub disks: Vec<Disk>,
    #[serde(default)]
    pub tpm: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// Unix seconds.
    #[serde(default)]
    pub created: u64,
    /// Start in the background when the user logs in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_with_desktop: bool,
    /// Let the guest reach any service on this computer, not just the ones
    /// Guestwright needs (Samba, DNS, the Guest Tools' link).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reach_host: bool,
    /// Copy and paste between the VM and this computer, both ways.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub share_clipboard: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum DefError {
    #[error("{0}")]
    Invalid(String),
    #[error("reading {0}: {1}")]
    Read(PathBuf, std::io::Error),
    #[error("parsing {0}: {1}")]
    Parse(PathBuf, toml::de::Error),
    #[error("writing {0}: {1}")]
    Write(PathBuf, std::io::Error),
}

impl VmDef {
    pub fn validate(&self) -> Result<(), DefError> {
        let bad = |m: &str| Err(DefError::Invalid(m.into()));
        if self.name.trim().is_empty() {
            return bad("the VM needs a name");
        }
        if self.cpus == 0 || self.cpus > 32 {
            return bad("virtual processors must be between 1 and 32");
        }
        if self.memory_mib < 128 {
            return bad("memory must be at least 128 MB");
        }
        if let Boot::DirectKernel { kernel, .. } = &self.boot {
            if kernel.as_os_str().is_empty() {
                return bad("choose a kernel to boot");
            }
        }
        if self.guest_os == GuestOs::Windows11 && !self.tpm {
            return bad("Windows 11 needs a TPM");
        }
        Ok(())
    }

    pub fn load(dir: &Path) -> Result<Self, DefError> {
        let p = dir.join(DEF_FILE);
        let text = std::fs::read_to_string(&p).map_err(|e| DefError::Read(p.clone(), e))?;
        toml::from_str(&text).map_err(|e| DefError::Parse(p, e))
    }

    pub fn save(&self, dir: &Path) -> Result<(), DefError> {
        let p = dir.join(DEF_FILE);
        let text = toml::to_string_pretty(self).expect("VmDef always serialises");
        // Write then rename, so a crash never leaves a half-written definition.
        let tmp = dir.join(format!(".{DEF_FILE}.tmp"));
        std::fs::write(&tmp, text).map_err(|e| DefError::Write(tmp.clone(), e))?;
        std::fs::rename(&tmp, &p).map_err(|e| DefError::Write(p, e))
    }

    /// Resolve a disk path against the VM folder.
    pub fn resolve(dir: &Path, p: &Path) -> PathBuf {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            dir.join(p)
        }
    }

    /// Why this VM can't start, if it can't.
    pub fn start_blocker(&self) -> Option<&'static str> {
        match self.boot {
            Boot::Uefi { .. } if crate::hostcheck::find_ovmf().is_none() => {
                Some("it needs the OVMF UEFI firmware: sudo apt install ovmf")
            }
            _ if self.tpm && !crate::hostcheck::which("swtpm") => {
                Some("its TPM needs swtpm: sudo apt install swtpm (or turn the TPM off in Settings)")
            }
            _ => None,
        }
    }

    /// What doesn't work yet for this kind of VM, to show alongside it.
    pub fn limitations(&self) -> Option<&'static str> {
        match self.boot {
            Boot::Uefi { .. } => Some(
                "UEFI boot is in preview. The disks, install DVD, network card (via passt), and USB \
                 tablet are all devices Windows has drivers for. UEFI settings are kept in the VM's \
                 folder, and Secure Boot runs on the Q35 chipset with SMM protecting its keys.",
            ),
            Boot::DirectKernel { .. } => None,
        }
    }

    /// This VM's own copy of the UEFI variable store.
    pub const VARS_FILE: &'static str = "uefi-vars.fd";
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn linux() -> VmDef {
        VmDef {
            name: "Test Linux".into(),
            id: "abc123".into(),
            guest_os: GuestOs::Linux,
            cpus: 2,
            memory_mib: 2048,
            boot: Boot::DirectKernel {
                kernel: "/boot/vmlinuz".into(),
                initrd: Some("/boot/initrd.img".into()),
                append: String::new(),
            },
            disks: vec![Disk { path: "disk0.img".into(), read_only: false }],
            tpm: false,
            notes: String::new(),
            created: 0,
            start_with_desktop: false,
            reach_host: false,
            share_clipboard: true,
        }
    }

    #[test]
    fn toml_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let def = linux();
        def.save(d.path()).unwrap();
        let text = std::fs::read_to_string(d.path().join(DEF_FILE)).unwrap();
        assert!(text.contains("mode = \"direct-kernel\""));
        assert!(text.contains("guest_os = \"linux\""));
        assert_eq!(VmDef::load(d.path()).unwrap(), def);
    }

    #[test]
    fn windows_def_round_trips_and_is_blocked() {
        let d = tempfile::tempdir().unwrap();
        let def = VmDef {
            guest_os: GuestOs::Windows11,
            boot: Boot::Uefi { iso: Some("/isos/Win11.iso".into()), secure_boot: true, chipset: Chipset::Q35 },
            tpm: true,
            ..linux()
        };
        def.validate().unwrap();
        def.save(d.path()).unwrap();
        let back = VmDef::load(d.path()).unwrap();
        assert_eq!(back, def);
        assert!(back.limitations().is_some());
        assert_eq!(back.start_blocker().is_some(), crate::hostcheck::find_ovmf().is_none());
    }

    #[test]
    fn validation_messages() {
        assert!(VmDef { name: " ".into(), ..linux() }.validate().is_err());
        assert!(VmDef { cpus: 0, ..linux() }.validate().is_err());
        assert!(VmDef { memory_mib: 64, ..linux() }.validate().is_err());
        assert!(VmDef { guest_os: GuestOs::Windows11, tpm: false, ..linux() }.validate().is_err());
        assert!(linux().validate().is_ok());
    }

    #[test]
    fn relative_disks_resolve_inside_the_vm_folder() {
        let dir = Path::new("/vms/a");
        assert_eq!(VmDef::resolve(dir, Path::new("d.img")), PathBuf::from("/vms/a/d.img"));
        assert_eq!(VmDef::resolve(dir, Path::new("/x/d.img")), PathBuf::from("/x/d.img"));
    }
}

fn yes() -> bool {
    true
}

fn is_yes(b: &bool) -> bool {
    *b
}
