//! Map the host's shares as drives: the home folder (L:), and the whole
//! filesystem (Z:: other drives, the NAS…). The server is our default
//! gateway: passt hands connections to it to the host.

use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::NetworkManagement::IpHelper::{GetBestRoute, MIB_IPFORWARDROW};
use windows_sys::Win32::NetworkManagement::WNet::*;
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
use windows_sys::Win32::System::Registry::*;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The default gateway, as a dotted address.
pub fn gateway() -> Option<String> {
    let mut row: MIB_IPFORWARDROW = unsafe { std::mem::zeroed() };
    // SAFETY: row is ours to fill. 1.1.1.1 just picks the default route.
    let r = unsafe { GetBestRoute(u32::from_ne_bytes([1, 1, 1, 1]), 0, &mut row) };
    if r != NO_ERROR {
        return None;
    }
    let b = row.dwForwardNextHop.to_ne_bytes();
    (b != [0, 0, 0, 0]).then(|| format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]))
}

fn cancel(name: &str) {
    let n = wide(name);
    // SAFETY: valid string; forcing, without updating the profile.
    unsafe { WNetCancelConnection2W(n.as_ptr(), 0, 1) };
}

/// Drop every drive letter mapped to `remote` (from an earlier letter
/// choice): cancelling by the share's name leaves those.
fn unmap_letters_for(remote: &str) {
    for c in 'A'..='Z' {
        let local = wide(&format!("{c}:"));
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: valid strings and buffer, with its length.
        let r = unsafe { WNetGetConnectionW(local.as_ptr(), buf.as_mut_ptr(), &mut len) };
        if r != NO_ERROR {
            continue;
        }
        let end = buf.iter().position(|&w| w == 0).unwrap_or(buf.len());
        if String::from_utf16_lossy(&buf[..end]).eq_ignore_ascii_case(remote) {
            cancel(&format!("{c}:"));
        }
    }
}

fn letter_in_use(letter: char) -> bool {
    // SAFETY: no arguments.
    let mask = unsafe { GetLogicalDrives() };
    let bit = (letter.to_ascii_uppercase() as u32).wrapping_sub('A' as u32);
    bit < 26 && mask & (1 << bit) != 0
}

/// `wanted` if it's free (once our own mapping is gone), else the first free
/// letter from Z down.
fn pick_drive(wanted: &str) -> Option<String> {
    let w = wanted.chars().next().unwrap_or('L');
    if !letter_in_use(w) {
        return Some(format!("{}:", w.to_ascii_uppercase()));
    }
    ('D'..='Z').rev().find(|c| !letter_in_use(*c)).map(|c| format!("{c}:"))
}

/// Explorer's name for the drive instead of "guestwright-tony (\\10.0.2.2)".
fn set_label(server: &str, share: &str, label: &str) {
    let key = wide(&format!(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\MountPoints2\\##{server}#{share}"
    ));
    let mut h: HKEY = null_mut();
    // SAFETY: valid strings; h closed below.
    unsafe {
        if RegCreateKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, std::ptr::null(), 0, KEY_SET_VALUE, std::ptr::null(), &mut h, null_mut())
            == ERROR_SUCCESS
        {
            let name = wide("_LabelFromReg");
            let v = wide(label);
            RegSetValueExW(h, name.as_ptr(), 0, REG_SZ, v.as_ptr() as *const u8, (v.len() * 2) as u32);
            RegCloseKey(h);
        }
    }
}

/// Map `\\<gateway>\<share>` with the given account. Retries for a couple
/// of minutes while the network comes up after sign-in. Returns a line for
/// the host's log.
pub fn map(share: &str, drive: &str, user: &str, password: &str) -> String {
    // One at a time: each drops stale sessions to the server before mapping.
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    // No user: take the share away (it was turned off on the host).
    if user.is_empty() {
        let Some(server) = gateway() else { return "no default gateway, so nothing to unmap".into() };
        let remote = format!("\\\\{server}\\{share}");
        unmap_letters_for(&remote);
        cancel(&remote);
        return format!("unmapped {} ({remote})", what(share));
    }
    let start = Instant::now();
    let mut last = String::new();
    while start.elapsed() < Duration::from_secs(150) {
        match try_map(share, drive, user, password) {
            Ok(msg) => return msg,
            Err((msg, retry)) => {
                if !retry {
                    return msg;
                }
                last = msg;
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    format!("gave up mapping {}: {last}", what(share))
}

/// The whole-filesystem share (named "guestwright-<user>-files").
fn is_files(share: &str) -> bool {
    share.ends_with("-files")
}

fn what(share: &str) -> &'static str {
    if is_files(share) { "the Linux drives" } else { "the Linux home folder" }
}

fn try_map(share: &str, drive: &str, user: &str, password: &str) -> Result<String, (String, bool)> {
    let server = gateway().ok_or(("no network yet".to_string(), true))?;
    let remote = format!("\\\\{server}\\{share}");
    // Drop our earlier mapping (wherever it was) and any session to the
    // share with other credentials, which would make Windows refuse.
    // Only ever our own mappings: a letter you've mapped yourself stays.
    unmap_letters_for(&remote);
    cancel(&remote);
    // (Not when adding the second drive: the session is the first's.)
    if !is_files(share) {
        cancel(&format!("\\\\{server}\\IPC$"));
    }
    let letter = pick_drive(drive).ok_or(("every drive letter is in use".to_string(), false))?;
    let mut local = wide(&letter);
    let mut remote_w = wide(&remote);
    let pw = wide(password);
    let us = wide(user);
    let res = NETRESOURCEW {
        dwScope: 0,
        dwType: RESOURCETYPE_DISK,
        dwDisplayType: 0,
        dwUsage: 0,
        lpLocalName: local.as_mut_ptr(),
        lpRemoteName: remote_w.as_mut_ptr(),
        lpComment: null_mut(),
        lpProvider: null_mut(),
    };
    // SAFETY: valid structure and strings for the duration of the call.
    let r = unsafe { WNetAddConnection2W(&res, pw.as_ptr(), us.as_ptr(), 0) };
    match r {
        NO_ERROR => {
            let label = if is_files(share) { format!("Linux files ({user})") } else { format!("Linux home ({user})") };
            set_label(&server, share, &label);
            Ok(format!("mapped {} as {letter} ({remote})", what(share)))
        }
        ERROR_LOGON_FAILURE | ERROR_INVALID_PASSWORD | ERROR_ACCESS_DENIED => Err((
            format!("the host's Samba refused {user}'s password for {remote} (error {r}); set up file sharing again in the Manager"),
            false,
        )),
        ERROR_BAD_NET_NAME => Err((
            format!("the host has no share called {share} (error {r}); set up file sharing again in the Manager"),
            false,
        )),
        // Network not up yet, or Samba not answering yet.
        _ => Err((format!("couldn't reach {remote} (error {r})"), true)),
    }
}
