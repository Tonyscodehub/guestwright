//! The VM library: one folder per VM under a root folder.
//!
//! Default root: `$XDG_DATA_HOME/guestwright/vms`, or
//! `~/.local/share/guestwright/vms`.

use std::path::{Path, PathBuf};

use crate::vmdef::{DefError, Disk, VmDef, DEF_FILE};

#[derive(Debug, Clone)]
pub struct Entry {
    pub dir: PathBuf,
    pub def: VmDef,
}

/// A folder that looks like a VM but couldn't be read.
#[derive(Debug, Clone)]
pub struct Broken {
    pub dir: PathBuf,
    pub error: String,
}

pub struct Library {
    root: PathBuf,
}

pub fn default_root() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("guestwright").join("vms")
}

/// The Guest Tools disc (the guest agent), if it's installed: wherever
/// GUESTWRIGHT_TOOLS points, or else the newest of the package's copy
/// (/usr/share/guestwright), a per-user install's (beside the VM library),
/// and one beside this program.
pub fn guest_tools_iso() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("GUESTWRIGHT_TOOLS").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }
    let candidates = [
        Some(PathBuf::from("/usr/share/guestwright/guest-tools.iso")),
        default_root().parent().map(|p| p.join("guest-tools.iso")),
        std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("guest-tools.iso"))),
    ];
    candidates
        .into_iter()
        .flatten()
        .filter_map(|p| Some((std::fs::metadata(&p).ok().filter(|m| m.is_file())?.modified().ok()?, p)))
        .max_by_key(|(t, _)| *t)
        .map(|(_, p)| p)
}

/// Folder-safe version of a VM name.
pub fn slug(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "vm".into() } else { s }
}

/// Short random-ish ID: time and pid mixed, hex. Good enough to keep
/// folder names unique; not a security token.
pub fn new_id() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let mut x = t.as_nanos() as u64 ^ ((std::process::id() as u64) << 32);
    // splitmix64 finaliser
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    format!("{:08x}", x as u32)
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Create a sparse raw disk image (takes no space until written).
pub fn create_disk(path: &Path, gib: u64) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    // Only the user: it's everything in the VM.
    let f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.set_len(gib << 30)
}

impl Library {
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        // The VMs' disks, TPMs and logs are the user's alone, whatever the
        // home folder's own permissions.
        if let Ok(m) = std::fs::metadata(&root) {
            if m.permissions().mode() & 0o077 != 0 {
                let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
            }
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// All VMs, sorted by name; plus folders that failed to load.
    pub fn list(&self) -> (Vec<Entry>, Vec<Broken>) {
        let mut ok = vec![];
        let mut broken = vec![];
        let Ok(rd) = std::fs::read_dir(&self.root) else { return (ok, broken) };
        for e in rd.flatten() {
            let dir = e.path();
            if !dir.join(DEF_FILE).is_file() {
                continue;
            }
            match VmDef::load(&dir) {
                Ok(def) => ok.push(Entry { dir, def }),
                Err(err) => broken.push(Broken { dir, error: err.to_string() }),
            }
        }
        ok.sort_by_key(|e| e.def.name.to_lowercase());
        (ok, broken)
    }

    pub fn name_taken(&self, name: &str, except: Option<&Path>) -> bool {
        self.list()
            .0
            .iter()
            .any(|e| e.def.name.eq_ignore_ascii_case(name.trim()) && Some(e.dir.as_path()) != except)
    }

    /// Create a VM folder, its definition and (optionally) a new system disk.
    pub fn create(&self, mut def: VmDef, new_disk_gib: Option<u64>) -> Result<Entry, DefError> {
        def.validate()?;
        if self.name_taken(&def.name, None) {
            return Err(DefError::Invalid(format!("a VM called '{}' already exists", def.name)));
        }
        if def.id.is_empty() {
            def.id = new_id();
        }
        if def.created == 0 {
            def.created = now_secs();
        }
        let dir = self.root.join(format!("{}-{}", slug(&def.name), def.id));
        std::fs::create_dir(&dir).map_err(|e| DefError::Write(dir.clone(), e))?;
        if let Some(gib) = new_disk_gib.filter(|g| *g > 0) {
            let disk = PathBuf::from("disk0.img");
            create_disk(&dir.join(&disk), gib).map_err(|e| DefError::Write(dir.join(&disk), e))?;
            def.disks.insert(0, Disk { path: disk, read_only: false });
        }
        def.save(&dir)?;
        Ok(Entry { dir, def })
    }

    /// Delete a VM. Only files inside its own folder are removed; disks that
    /// live elsewhere are left alone.
    pub fn delete(&self, dir: &Path) -> std::io::Result<()> {
        let canon_root = self.root.canonicalize()?;
        let canon = dir.canonicalize()?;
        if canon.parent() != Some(canon_root.as_path()) || !canon.join(DEF_FILE).is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a VM folder in this library",
            ));
        }
        std::fs::remove_dir_all(canon)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmdef::{Boot, GuestOs};

    fn def(name: &str) -> VmDef {
        VmDef {
            name: name.into(),
            id: String::new(),
            guest_os: GuestOs::Linux,
            cpus: 1,
            memory_mib: 512,
            boot: Boot::DirectKernel { kernel: "/boot/vmlinuz".into(), initrd: None, append: String::new() },
            disks: vec![],
            tpm: false,
            notes: String::new(),
            created: 0,
            start_with_desktop: false,
            reach_host: false,
            share_clipboard: true,
        }
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("Windows 11 – Office"), "windows-11-office");
        assert_eq!(slug("  "), "vm");
        assert_eq!(slug("Ubuntu/24.04"), "ubuntu-24-04");
    }

    #[test]
    fn create_list_delete() {
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open(root.path()).unwrap();
        let b = lib.create(def("Beta"), Some(1)).unwrap();
        lib.create(def("alpha"), None).unwrap();

        let (vms, broken) = lib.list();
        assert!(broken.is_empty());
        assert_eq!(vms.iter().map(|e| e.def.name.as_str()).collect::<Vec<_>>(), ["alpha", "Beta"]);

        let disk = b.dir.join("disk0.img");
        assert_eq!(std::fs::metadata(&disk).unwrap().len(), 1 << 30);
        assert_eq!(b.def.disks[0].path, PathBuf::from("disk0.img"));

        assert!(lib.create(def("BETA"), None).is_err(), "names are case-insensitive unique");

        lib.delete(&b.dir).unwrap();
        assert_eq!(lib.list().0.len(), 1);
    }

    #[test]
    fn delete_refuses_folders_outside_the_library() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join(DEF_FILE), "x").unwrap();
        let lib = Library::open(root.path()).unwrap();
        assert!(lib.delete(other.path()).is_err());
        assert!(other.path().join(DEF_FILE).exists());
    }

    #[test]
    fn broken_definitions_are_reported_not_hidden() {
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open(root.path()).unwrap();
        let d = root.path().join("bad");
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join(DEF_FILE), "not = [valid").unwrap();
        let (ok, broken) = lib.list();
        assert!(ok.is_empty());
        assert_eq!(broken.len(), 1);
    }

    #[test]
    fn ids_differ() {
        let a = new_id();
        std::thread::sleep(std::time::Duration::from_millis(1));
        assert_ne!(a, new_id());
        assert_eq!(a.len(), 8);
    }
}
