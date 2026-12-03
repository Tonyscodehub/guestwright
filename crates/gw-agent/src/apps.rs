//! The Start apps: listing them (with icons) and starting them.
//!
//! Everything comes from the shell's Apps folder (what the Start menu shows),
//! which covers ordinary programs and Store apps alike. Each entry's parsing
//! name is its AppUserModelID, and `shell:AppsFolder\<id>` starts it.

use gw_seamless::protocol::AppInfo;
use windows::core::{Interface, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HWND, SIZE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItemImageFactory, SHGetKnownFolderItem,
    ShellExecuteW, KF_FLAG_DEFAULT, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING, SIIGBF_BIGGERSIZEOK,
    SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const ICON_SIZE: i32 = 64;

fn take_string(p: PWSTR) -> String {
    // SAFETY: the shell allocated a NUL-terminated string for us to free.
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Entries that are documentation, uninstallers or web links rather than apps.
fn is_noise(name: &str, id: &str) -> bool {
    let n = name.to_lowercase();
    let i = id.to_lowercase();
    ["uninstall", "readme", "release notes", "help", "documentation", "website"].iter().any(|w| n.contains(w))
        || [".url", ".chm", ".txt", ".pdf", ".htm", ".html"].iter().any(|e| i.ends_with(e))
        || i.starts_with("http")
}

/// The Start apps, sorted by name.
pub fn list() -> Vec<AppInfo> {
    let mut out = vec![];
    // SAFETY: COM calls on this thread, which we initialise.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let Ok(folder) = SHGetKnownFolderItem::<IShellItem>(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None) else {
            return out;
        };
        let Ok(items) = folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else {
            return out;
        };
        loop {
            let mut one = [None];
            let mut got = 0u32;
            if items.Next(&mut one, Some(&mut got)).is_err() || got == 0 {
                break;
            }
            let Some(item) = one[0].take() else { break };
            let (Ok(name), Ok(id)) = (item.GetDisplayName(SIGDN_NORMALDISPLAY), item.GetDisplayName(SIGDN_PARENTRELATIVEPARSING))
            else {
                continue;
            };
            let (name, id) = (take_string(name), take_string(id));
            if name.is_empty() || id.is_empty() || is_noise(&name, &id) {
                continue;
            }
            let icon_png = icon(&item).unwrap_or_default();
            out.push(AppInfo { id, name, icon_png });
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out.dedup_by(|a, b| a.id == b.id);
    out
}

/// The item's icon as a PNG.
unsafe fn icon(item: &IShellItem) -> Option<Vec<u8>> {
    let factory: IShellItemImageFactory = item.cast().ok()?;
    let hbm = factory
        .GetImage(SIZE { cx: ICON_SIZE, cy: ICON_SIZE }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK)
        .ok()?;
    let png = bitmap_to_png(hbm);
    let _ = DeleteObject(HGDIOBJ(hbm.0));
    png
}

unsafe fn bitmap_to_png(hbm: HBITMAP) -> Option<Vec<u8>> {
    let mut bm = BITMAP::default();
    if GetObjectW(HGDIOBJ(hbm.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _)) == 0 {
        return None;
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
    if w <= 0 || h <= 0 || w > 512 || h > 512 {
        return None;
    }
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    let dc = CreateCompatibleDC(None);
    let lines = GetDIBits(dc, hbm, 0, h as u32, Some(bgra.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
    let _ = DeleteDC(dc);
    if lines == 0 {
        return None;
    }
    // BGRA, alpha premultiplied -> RGBA, straight alpha. Icons without any
    // alpha are opaque.
    let any_alpha = bgra.chunks_exact(4).any(|p| p[3] != 0);
    let mut rgba = Vec::with_capacity(bgra.len());
    for p in bgra.chunks_exact(4) {
        let a = if any_alpha { p[3] } else { 255 };
        let un = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8 };
        let (r, g, b) = if any_alpha { (un(p[2]), un(p[1]), un(p[0])) } else { (p[2], p[1], p[0]) };
        rgba.extend_from_slice(&[r, g, b, a]);
    }
    let mut out = vec![];
    {
        let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(&rgba).ok()?;
    }
    Some(out)
}

/// Start the app with AppUserModelID `id`, with `files` if any.
pub fn launch(id: &str, files: &[String]) -> Result<(), String> {
    if !files.is_empty() {
        return open_files(id, files);
    }
    let target = HSTRING::from(format!("shell:AppsFolder\\{id}"));
    let params: String = files.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(" ");
    let params = HSTRING::from(params);
    // SAFETY: ShellExecute with valid strings.
    let r = unsafe {
        ShellExecuteW(
            Some(HWND::default()),
            &HSTRING::from("open"),
            &target,
            if files.is_empty() { PCWSTR::null() } else { PCWSTR(params.as_ptr()) },
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if r.0 as usize > 32 {
        Ok(())
    } else {
        Err(format!("Windows couldn't start {id} (error {})", r.0 as usize))
    }
}

// ---- files ----------------------------------------------------------------

use windows::Win32::UI::Shell::{
    ApplicationActivationManager, IApplicationActivationManager, IShellItem2, IShellItemArray,
    SHCreateItemFromParsingName, SHCreateShellItemArrayFromIDLists, SHParseDisplayName,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_LOCAL_SERVER};

/// PKEY_Link_TargetParsingPath: where an Apps-folder entry for a desktop
/// program points (its .exe).
const PKEY_LINK_TARGET_PARSING_PATH: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0xB9B4B3FC_2B51_4A42_B5D8_324146AFCF25),
    pid: 2,
};

/// The program behind a desktop app's Start entry, if it is one.
unsafe fn target_exe(id: &str) -> Option<String> {
    let item: IShellItem2 =
        SHCreateItemFromParsingName(&HSTRING::from(format!("shell:AppsFolder\\{id}")), None).ok()?;
    let p = item.GetString(&PKEY_LINK_TARGET_PARSING_PATH).ok()?;
    let s = take_string(p);
    (s.to_lowercase().ends_with(".exe")).then_some(s)
}

/// Open `files` with the Store app `id`.
unsafe fn activate_for_files(id: &str, files: &[String]) -> Result<(), String> {
    let mut pidls: Vec<*const ITEMIDLIST> = vec![];
    for f in files {
        let mut pidl = std::ptr::null_mut();
        if SHParseDisplayName(&HSTRING::from(f.as_str()), None, &mut pidl, 0, None).is_ok() {
            pidls.push(pidl);
        }
    }
    if pidls.is_empty() {
        return Err("none of the files could be found in Windows".into());
    }
    let array: IShellItemArray = SHCreateShellItemArrayFromIDLists(&pidls).map_err(|e| e.to_string())?;
    for p in pidls {
        CoTaskMemFree(Some(p as *const _));
    }
    let mgr: IApplicationActivationManager =
        CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER).map_err(|e| e.to_string())?;
    mgr.ActivateForFile(&HSTRING::from(id), &array, &HSTRING::from("open"))
        .map(|_| ())
        .map_err(|e| format!("Windows couldn't open the files in {id}: {e}"))
}

fn shell_open(target: &str, params: &str) -> Result<(), String> {
    // SAFETY: ShellExecute with valid strings.
    let r = unsafe {
        let p = HSTRING::from(params);
        ShellExecuteW(
            Some(HWND::default()),
            &HSTRING::from("open"),
            &HSTRING::from(target),
            if params.is_empty() { PCWSTR::null() } else { PCWSTR(p.as_ptr()) },
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if r.0 as usize > 32 {
        Ok(())
    } else {
        Err(format!("Windows couldn't open {target} (error {})", r.0 as usize))
    }
}

/// Open `files` with app `id`: a desktop program gets them on its command
/// line, a Store app through file activation. With no app id, each file
/// opens in whatever Windows uses for its type.
pub fn open_files(id: &str, files: &[String]) -> Result<(), String> {
    if id.is_empty() {
        for f in files {
            shell_open(f, "")?;
        }
        return Ok(());
    }
    // SAFETY: COM is initialised on the calling thread.
    unsafe {
        if let Some(exe) = target_exe(id) {
            let params: Vec<String> = files.iter().map(|f| format!("\"{f}\"")).collect();
            return shell_open(&exe, &params.join(" "));
        }
        activate_for_files(id, files)
    }
}
