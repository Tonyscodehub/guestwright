//! Your Linux home folder as a drive in Windows VMs, through Samba.
//!
//! The Manager sets up a share of the home folder that only this computer
//! can reach (passt hands a guest's connections to its gateway to the
//! host's loopback, so that's where they arrive from). It keeps the share's
//! name and Samba password here, readable only by you; the VMM passes them
//! to the Guest Tools when they start, and they map the drive.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Where the Samba configuration for Guestwright's shares goes.
pub const SAMBA_CONF: &str = "/etc/samba/guestwright.conf";
pub const SMB_CONF: &str = "/etc/samba/smb.conf";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileShare {
    pub share: String,
    pub user: String,
    pub password: String,
    /// The Windows drive letter, with its colon.
    #[serde(default = "default_drive")]
    pub drive: String,
    /// The Linux folder shared.
    pub home: PathBuf,
    /// The second share: the whole filesystem (other drives, the NAS…),
    /// as whatever you can reach on Linux. None: set up before there was one.
    #[serde(default)]
    pub files_share: Option<String>,
    #[serde(default = "default_files_drive")]
    pub files_drive: String,
    /// Samba has the whole-filesystem share (so it can be turned on without
    /// setting up again), whether or not it's in use.
    #[serde(default)]
    pub files_ready: bool,
    /// Which `SAMBA_VERSION` set Samba up.
    #[serde(default)]
    pub samba_version: u32,
}

impl FileShare {
    /// Can Windows be given everything else without changing Samba's settings?
    pub fn can_share_everything(&self) -> bool {
        self.files_ready || self.files_share.is_some()
    }
}

fn default_drive() -> String {
    "L:".into()
}

fn default_files_drive() -> String {
    "M:".into()
}

/// What Windows never sees (by name, anywhere in a share): SSH and GPG keys,
/// password stores, browser and mail profiles, cloud and cluster
/// credentials, and app settings and data (Guestwright's own among them:
/// every VM's disk and TPM, and this share's password).
pub const VETO: &str = "/.ssh/.gnupg/.pki/.password-store/.mozilla/.thunderbird/.aws/.azure/.kube/.docker/.netrc/.git-credentials/.config/.local/.cache/";

/// Samba settings as Guestwright writes them now; older ones need setting
/// up again (the Manager says so).
pub const SAMBA_VERSION: u32 = 2;

/// The whole-filesystem share's name for `user`.
pub fn files_share_name(user: &str) -> String {
    format!("guestwright-{user}-files")
}

pub fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("guestwright").join("fileshare.toml")
}

pub fn load() -> Option<FileShare> {
    toml::from_str(&std::fs::read_to_string(config_path()).ok()?).ok()
}

/// Save, readable and writable only by you (it holds a password).
pub fn save(fs: &FileShare) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = config_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = toml::to_string(fs).map_err(|e| std::io::Error::other(e.to_string()))?;
    let tmp = path.with_extension("toml.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

pub fn forget() {
    let _ = std::fs::remove_file(config_path());
}

/// The share's name for `user`.
pub fn share_name(user: &str) -> String {
    format!("guestwright-{user}")
}

/// A new random Samba password: 24 letters and digits.
pub fn random_password() -> std::io::Result<String> {
    use std::io::Read;
    const CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut f = std::fs::File::open("/dev/urandom")?;
    let mut out = String::new();
    while out.len() < 24 {
        let mut b = [0u8; 1];
        f.read_exact(&mut b)?;
        // Reject the top of the range so every character is equally likely.
        if (b[0] as usize) < 256 - 256 % CHARS.len() {
            out.push(CHARS[b[0] as usize % CHARS.len()] as char);
        }
    }
    Ok(out)
}

/// What Windows calls `host` (a Linux path): on the home drive if it's in
/// the home folder, else on the whole-filesystem drive if there is one.
pub fn to_guest_path(host: &Path, fs: &FileShare) -> Option<String> {
    let (drive, rel) = match host.strip_prefix(&fs.home) {
        Ok(rel) => (&fs.drive, rel),
        Err(_) if fs.files_share.is_some() => (&fs.files_drive, host.strip_prefix("/").ok()?),
        Err(_) => return None,
    };
    let mut out = format!("{drive}\\");
    let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    out.push_str(&parts.join("\\"));
    Some(out)
}

// ---- Samba configuration (written as root by the Manager's helper) ----

/// `user`'s share sections: the home folder, and the whole filesystem
/// (everything `user` can reach anyway: other drives, the NAS, USB sticks).
pub fn samba_section(user: &str, home: &Path) -> String {
    let one = |name: String, what: &str, path: &str| {
        format!(
            "[{name}]\n   comment = {user}'s {what}, for Guestwright VMs\n   path = {path}\n   valid users = {user}\n   force user = {user}\n   read only = no\n   browseable = no\n   # Only this computer: VMs reach it through passt, from loopback.\n   hosts allow = 127.0.0.1 ::1\n   hosts deny = ALL\n   # Never to Windows: keys, passwords, browser profiles, app settings\n   # (the VMs' own disks among them).\n   veto files = {VETO}\n   hide dot files = yes\n"
        )
    };
    format!(
        "{}\n{}",
        one(share_name(user), "home folder", &home.display().to_string()),
        one(files_share_name(user), "files (all drives)", "/")
    )
}

/// `existing` (guestwright.conf) with `user`'s section replaced by
/// `section`, or removed when that's None. Other users' sections stay.
pub fn merge_sections(existing: &str, user: &str, section: Option<&str>) -> String {
    let headers = [format!("[{}]", share_name(user)), format!("[{}]", files_share_name(user))];
    let mut out = String::new();
    let mut skipping = false;
    for line in existing.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            skipping = headers.iter().any(|h| h == t);
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    if out.trim().is_empty() {
        out = "# Written by Guestwright: home folders shared with this computer's VMs.\n".into();
    }
    if let Some(s) = section {
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(s);
    }
    out
}

/// smb.conf with our include added, or None if it's already there.
pub fn with_include(smb_conf: &str) -> Option<String> {
    let has = smb_conf.lines().any(|l| {
        let l = l.trim();
        !l.starts_with('#') && !l.starts_with(';') && l.starts_with("include") && l.contains(SAMBA_CONF)
    });
    if has {
        return None;
    }
    let mut out = smb_conf.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("\n# Guestwright: home folders shared with this computer's VMs.\ninclude = {SAMBA_CONF}\n"));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share() -> FileShare {
        FileShare {
            share: "guestwright-tony".into(),
            user: "tony".into(),
            password: "x".into(),
            drive: "L:".into(),
            home: "/home/tony".into(),
            files_share: None,
            files_drive: "Z:".into(),
            files_ready: false,
            samba_version: SAMBA_VERSION,
        }
    }

    #[test]
    fn guest_paths() {
        let s = share();
        assert_eq!(to_guest_path(Path::new("/home/tony/Documents/a b.docx"), &s).as_deref(), Some("L:\\Documents\\a b.docx"));
        assert_eq!(to_guest_path(Path::new("/home/tony"), &s).as_deref(), Some("L:\\"));
        assert_eq!(to_guest_path(Path::new("/home/tonyx/a"), &s), None);
        assert_eq!(to_guest_path(Path::new("/tmp/a"), &s), None);
        // With the whole-filesystem share: everything else is on Z:.
        let s = FileShare { files_share: Some(files_share_name("tony")), ..share() };
        assert_eq!(to_guest_path(Path::new("/home/tony/a.xlsx"), &s).as_deref(), Some("L:\\a.xlsx"));
        assert_eq!(
            to_guest_path(Path::new("/mnt/nas/data1/Legacy.xlsx"), &s).as_deref(),
            Some("Z:\\mnt\\nas\\data1\\Legacy.xlsx")
        );
        assert_eq!(to_guest_path(Path::new("relative"), &s), None);
    }

    #[test]
    fn sections_are_replaced_and_others_kept() {
        let a = merge_sections("", "tony", Some(&samba_section("tony", Path::new("/home/tony"))));
        assert!(a.contains("[guestwright-tony]") && a.contains("path = /home/tony"));
        let b = merge_sections(&a, "amy", Some(&samba_section("amy", Path::new("/home/amy"))));
        let c = merge_sections(&b, "tony", Some(&samba_section("tony", Path::new("/data/tony"))));
        assert_eq!(c.matches("[guestwright-tony]").count(), 1);
        assert_eq!(c.matches("[guestwright-tony-files]").count(), 1);
        assert!(c.contains("path = /\n"));
        // Keys and app data stay out of Windows, in both shares.
        assert!(c.matches("veto files = /.ssh/").count() >= 2);
        assert!(VETO.contains("/.local/") && VETO.contains("/.config/"));
        assert!(c.contains("path = /data/tony") && !c.contains("path = /home/tony"));
        assert!(c.contains("[guestwright-amy]"));
        let d = merge_sections(&c, "tony", None);
        assert!(!d.contains("guestwright-tony") && d.contains("[guestwright-amy]") && d.contains("[guestwright-amy-files]"));
    }

    #[test]
    fn include_added_once() {
        let conf = "[global]\n   workgroup = WORKGROUP\n";
        let with = with_include(conf).unwrap();
        assert!(with.ends_with("include = /etc/samba/guestwright.conf\n"));
        assert!(with_include(&with).is_none());
        assert!(with_include("# include = /etc/samba/guestwright.conf\n").is_some());
    }

    #[test]
    fn passwords_are_random() {
        let a = random_password().unwrap();
        assert_eq!(a.len(), 24);
        assert_ne!(a, random_password().unwrap());
    }
}
