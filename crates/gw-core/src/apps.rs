//! A VM's apps as the host knows them: what the guest agent last reported
//! (`apps/apps.toml` and `apps/icons/` in the VM's folder), and which of
//! them the user has put on the Linux desktop (`apps/published.toml`).
//!
//! The VMM writes the first; the Manager reads it and writes the second,
//! plus a `.desktop` launcher and icon for each published app.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestApp {
    /// The guest's identifier (a Windows AppUserModelID).
    pub id: String,
    pub name: String,
    /// Icon file name inside `apps/icons/`, if there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AppsFile {
    #[serde(default)]
    app: Vec<GuestApp>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PublishedFile {
    #[serde(default)]
    published: Vec<String>,
}

pub fn apps_dir(vm_dir: &Path) -> PathBuf {
    vm_dir.join("apps")
}

pub fn icon_path(vm_dir: &Path, app: &GuestApp) -> Option<PathBuf> {
    app.icon.as_ref().map(|f| apps_dir(vm_dir).join("icons").join(f))
}

/// A file-name-safe, stable key for an app id.
pub fn app_key(id: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Record what the agent reported: (id, name, PNG icon bytes).
pub fn save_reported(vm_dir: &Path, apps: &[(String, String, Vec<u8>)]) -> std::io::Result<()> {
    let icons = apps_dir(vm_dir).join("icons");
    std::fs::create_dir_all(&icons)?;
    let mut list = vec![];
    for (id, name, png) in apps {
        let icon = if png.is_empty() {
            None
        } else {
            let f = format!("{}.png", app_key(id));
            std::fs::write(icons.join(&f), png)?;
            Some(f)
        };
        list.push(GuestApp { id: id.clone(), name: name.clone(), icon });
    }
    let text = toml::to_string(&AppsFile { app: list }).map_err(std::io::Error::other)?;
    let path = apps_dir(vm_dir).join("apps.toml");
    let tmp = path.with_extension("toml.new");
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, path)
}

/// What the agent last reported (empty if it never has).
pub fn load_reported(vm_dir: &Path) -> Vec<GuestApp> {
    std::fs::read_to_string(apps_dir(vm_dir).join("apps.toml"))
        .ok()
        .and_then(|t| toml::from_str::<AppsFile>(&t).ok())
        .map(|f| f.app)
        .unwrap_or_default()
}

pub fn load_published(vm_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(apps_dir(vm_dir).join("published.toml"))
        .ok()
        .and_then(|t| toml::from_str::<PublishedFile>(&t).ok())
        .map(|f| f.published)
        .unwrap_or_default()
}

pub fn save_published(vm_dir: &Path, ids: &[String]) -> std::io::Result<()> {
    std::fs::create_dir_all(apps_dir(vm_dir))?;
    let text = toml::to_string(&PublishedFile { published: ids.to_vec() }).map_err(std::io::Error::other)?;
    std::fs::write(apps_dir(vm_dir).join("published.toml"), text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reported_and_published_round_trip() {
        let d = tempfile::tempdir().unwrap();
        assert!(load_reported(d.path()).is_empty());
        let apps = vec![
            ("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".to_string(), "Notepad".to_string(), vec![0x89, b'P', b'N', b'G']),
            ("{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\cmd.exe".to_string(), "Command Prompt".to_string(), vec![]),
        ];
        save_reported(d.path(), &apps).unwrap();
        let back = load_reported(d.path());
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].name, "Notepad");
        assert_eq!(std::fs::read(icon_path(d.path(), &back[0]).unwrap()).unwrap(), apps[0].2);
        assert_eq!(back[1].icon, None);
        save_published(d.path(), &[back[0].id.clone()]).unwrap();
        assert_eq!(load_published(d.path()), vec![back[0].id.clone()]);
        assert_eq!(app_key("x"), app_key("x"));
        assert_ne!(app_key("x"), app_key("y"));
    }
}
