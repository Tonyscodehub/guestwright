//! Which Linux file types open in which Windows app of a VM.
//!
//! Kept per VM in `apps/filetypes.toml`. The Manager turns them into
//! `MimeType=` lines on the app launchers, and, for types marked as the
//! default, entries in `~/.config/mimeapps.list`, so double-clicking such
//! a file on Linux opens it in Windows.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::apps::GuestApp;

/// `app` value meaning "whatever Windows opens this type with".
pub const WINDOWS_CHOICE: &str = "";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Assoc {
    /// Lower case, no dot.
    pub ext: String,
    pub mime: String,
    /// The Windows app's id, or `WINDOWS_CHOICE`.
    pub app: String,
    /// Make it the Linux default for the type (double-click opens it).
    pub default: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct FileTypesFile {
    #[serde(default)]
    types: Vec<Assoc>,
    /// Types the user took off: not given back automatically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    declined: Vec<String>,
}

fn load_file(vm_dir: &Path) -> FileTypesFile {
    std::fs::read_to_string(path(vm_dir)).ok().and_then(|t| toml::from_str::<FileTypesFile>(&t).ok()).unwrap_or_default()
}

fn path(vm_dir: &Path) -> PathBuf {
    vm_dir.join("apps").join("filetypes.toml")
}

pub fn load(vm_dir: &Path) -> Vec<Assoc> {
    load_file(vm_dir).types
}

/// Save the types. Any that were there and aren't now are remembered as
/// declined, so they aren't added back automatically.
pub fn save(vm_dir: &Path, types: &[Assoc]) -> std::io::Result<()> {
    let old = load_file(vm_dir);
    let mut declined = old.declined;
    for t in &old.types {
        if !types.iter().any(|n| n.ext == t.ext) && !declined.contains(&t.ext) {
            declined.push(t.ext.clone());
        }
    }
    declined.retain(|e| !types.iter().any(|n| &n.ext == e));
    declined.sort();
    write_file(vm_dir, &FileTypesFile { types: types.to_vec(), declined })
}

fn write_file(vm_dir: &Path, f: &FileTypesFile) -> std::io::Result<()> {
    let p = path(vm_dir);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let text = toml::to_string(f).map_err(|e| std::io::Error::other(e.to_string()))?;
    std::fs::write(p, text)
}

/// Types not given to Windows apps automatically: Linux has good apps for
/// them, and taking them over would surprise.
const NOT_AUTOMATIC: &[&str] = &["txt", "csv", "pdf", "rtf"];

/// Give the usual types to the published apps that obviously open them
/// (Excel: .xlsx, .xls, .xlsm; Word: .docx …), as the Linux default, unless
/// the type is already set up or the user took it off before. True if
/// anything was added.
pub fn auto_assign(vm_dir: &Path, published: &[GuestApp]) -> std::io::Result<bool> {
    let mut f = load_file(vm_dir);
    let mut added = false;
    for (ext, _, _) in COMMON {
        if NOT_AUTOMATIC.contains(ext) || f.types.iter().any(|t| t.ext == *ext) || f.declined.iter().any(|d| d == ext) {
            continue;
        }
        if let Some(app) = suggest(ext, published) {
            f.types.push(Assoc { ext: ext.to_string(), mime: mime_for(ext), app, default: true });
            added = true;
        }
    }
    if added {
        write_file(vm_dir, &f)?;
    }
    Ok(added)
}

/// The MIME type to use for `*.ext`: the desktop's, or one of our own.
pub fn mime_for(ext: &str) -> String {
    system_mime(ext).unwrap_or_else(|| custom_mime(ext))
}

/// Common types people want Windows apps for: (extension, description,
/// words in the name of the app that usually opens it).
pub const COMMON: &[(&str, &str, &str)] = &[
    ("docx", "Word document", "word"),
    ("doc", "Word 97–2003 document", "word"),
    ("dotx", "Word template", "word"),
    ("rtf", "Rich Text document", "word"),
    ("xlsx", "Excel workbook", "excel"),
    ("xls", "Excel 97–2003 workbook", "excel"),
    ("xlsm", "Excel macro-enabled workbook", "excel"),
    ("csv", "Comma-separated values", "excel"),
    ("pptx", "PowerPoint presentation", "powerpoint"),
    ("ppt", "PowerPoint 97–2003 presentation", "powerpoint"),
    ("vsdx", "Visio drawing", "visio"),
    ("vsd", "Visio 2003–2010 drawing", "visio"),
    ("mpp", "Project file", "project"),
    ("pub", "Publisher document", "publisher"),
    ("one", "OneNote section", "onenote"),
    ("msg", "Outlook message", "outlook"),
    ("pdf", "PDF document", "acrobat"),
    ("txt", "Text file", "notepad"),
];

/// The usual app for `ext` among the VM's apps, if there's an obvious one.
pub fn suggest(ext: &str, apps: &[GuestApp]) -> Option<String> {
    let (_, _, words) = COMMON.iter().find(|(e, _, _)| *e == ext)?;
    // A whole word of the name: "Word", not "WordPad".
    let mut matches: Vec<&GuestApp> = apps
        .iter()
        .filter(|a| a.name.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| w == *words))
        .collect();
    // "Word" beats "WordPad"; shortest name wins.
    matches.sort_by_key(|a| a.name.len());
    matches.first().map(|a| a.id.clone())
}

pub fn describe(ext: &str) -> String {
    COMMON
        .iter()
        .find(|(e, _, _)| *e == ext)
        .map(|(_, d, _)| d.to_string())
        .unwrap_or_else(|| format!("{} file", ext.to_uppercase()))
}

/// Tidy what someone typed into an extension: "  .DOCX " -> "docx".
pub fn clean_ext(s: &str) -> Option<String> {
    let e = s.trim().trim_start_matches("*.").trim_start_matches('.').to_lowercase();
    (!e.is_empty() && e.len() <= 16 && e.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then_some(e)
}

fn data_dirs() -> Vec<PathBuf> {
    let mut v = vec![];
    if let Some(h) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        v.push(h);
    } else if let Some(h) = std::env::var_os("HOME") {
        v.push(PathBuf::from(h).join(".local/share"));
    }
    let sys = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    v.extend(sys.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
    v
}

/// The MIME type of `*.ext` from a `globs2` file's text.
pub fn mime_in_globs(globs2: &str, ext: &str) -> Option<String> {
    let pat = format!("*.{ext}");
    let mut best: Option<(u32, String)> = None;
    for line in globs2.lines() {
        if line.starts_with('#') {
            continue;
        }
        let mut f = line.split(':');
        let (Some(w), Some(mime), Some(glob)) = (f.next(), f.next(), f.next()) else { continue };
        if glob.eq_ignore_ascii_case(&pat) {
            let w: u32 = w.parse().unwrap_or(50);
            if best.as_ref().is_none_or(|(bw, _)| w > *bw) {
                best = Some((w, mime.to_string()));
            }
        }
    }
    best.map(|(_, m)| m)
}

/// The desktop's MIME type for `*.ext`, if it has one.
pub fn system_mime(ext: &str) -> Option<String> {
    data_dirs()
        .into_iter()
        .filter_map(|d| std::fs::read_to_string(d.join("mime/globs2")).ok())
        .find_map(|t| mime_in_globs(&t, ext))
}

/// A MIME type of our own, for extensions the desktop doesn't know.
pub fn custom_mime(ext: &str) -> String {
    format!("application/x-guestwright-{ext}")
}

pub fn is_custom(mime: &str) -> bool {
    mime.starts_with("application/x-guestwright-")
}

/// A shared-mime-info package defining our own types.
pub fn mime_package(types: &[(String, String, String)]) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let mut x = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\">\n");
    for (mime, ext, comment) in types {
        x.push_str(&format!(
            "  <mime-type type=\"{}\">\n    <comment>{}</comment>\n    <glob pattern=\"*.{}\"/>\n  </mime-type>\n",
            esc(mime),
            esc(comment),
            esc(ext)
        ));
    }
    x.push_str("</mime-info>\n");
    x
}

/// `mimeapps.list` with our defaults: entries pointing at launchers whose
/// names start with `ours` are removed unless wanted, and each wanted
/// (mime, launcher.desktop) is set.
pub fn set_defaults(text: &str, ours: &str, wanted: &[(String, String)]) -> String {
    const SECTION: &str = "[Default Applications]";
    let mut out: Vec<String> = vec![];
    let mut in_defaults = false;
    let mut seen_section = false;
    let mut done: Vec<bool> = vec![false; wanted.len()];
    let flush = |out: &mut Vec<String>, done: &mut Vec<bool>| {
        for (i, (mime, desktop)) in wanted.iter().enumerate() {
            if !done[i] {
                out.push(format!("{mime}={desktop};"));
                done[i] = true;
            }
        }
    };
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            if in_defaults {
                // Before the next section starts, add what's left.
                while out.last().is_some_and(|l| l.trim().is_empty()) {
                    out.pop();
                }
                flush(&mut out, &mut done);
                out.push(String::new());
            }
            in_defaults = t == SECTION;
            seen_section |= in_defaults;
            out.push(line.to_string());
            continue;
        }
        if in_defaults {
            if let Some((key, value)) = t.split_once('=') {
                if let Some(i) = wanted.iter().position(|(m, _)| m == key.trim()) {
                    if !done[i] {
                        out.push(format!("{}={};", wanted[i].0, wanted[i].1));
                        done[i] = true;
                    }
                    continue;
                }
                if value.split(';').any(|d| d.trim().starts_with(ours)) {
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    if in_defaults {
        flush(&mut out, &mut done);
    } else if !seen_section && !wanted.is_empty() {
        if out.last().is_some_and(|l| !l.trim().is_empty()) {
            out.push(String::new());
        }
        out.push(SECTION.to_string());
        flush(&mut out, &mut done);
    } else {
        // The section exists but isn't last: what's left was added there.
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_lookup() {
        let g = "# comment\n50:text/plain:*.txt\n50:application/vnd.ms-excel:*.xls\n60:text/csv:*.csv\n40:text/x-csv:*.csv\n";
        assert_eq!(mime_in_globs(g, "txt").as_deref(), Some("text/plain"));
        assert_eq!(mime_in_globs(g, "csv").as_deref(), Some("text/csv"));
        assert_eq!(mime_in_globs(g, "vsdx"), None);
    }

    #[test]
    fn extensions_are_tidied() {
        assert_eq!(clean_ext(" .DOCX ").as_deref(), Some("docx"));
        assert_eq!(clean_ext("*.vsdx").as_deref(), Some("vsdx"));
        assert_eq!(clean_ext("a b"), None);
        assert_eq!(clean_ext(""), None);
    }

    #[test]
    fn suggestions_pick_the_obvious_app() {
        let app = |id: &str, name: &str| GuestApp { id: id.into(), name: name.into(), icon: None };
        let apps = vec![app("wp", "WordPad"), app("w", "Word"), app("x", "Excel")];
        assert_eq!(suggest("docx", &apps).as_deref(), Some("w"));
        assert_eq!(suggest("csv", &apps).as_deref(), Some("x"));
        assert_eq!(suggest("vsdx", &apps), None);
        assert_eq!(suggest("zzz", &apps), None);
    }

    #[test]
    fn published_apps_get_their_usual_types_until_declined() {
        let d = tempfile::tempdir().unwrap();
        let app = |id: &str, name: &str| GuestApp { id: id.into(), name: name.into(), icon: None };
        let published = vec![app("xl", "Excel"), app("np", "Notepad"), app("wp", "WordPad")];
        assert!(auto_assign(d.path(), &published).unwrap());
        let exts = |v: &[Assoc]| v.iter().map(|t| t.ext.clone()).collect::<Vec<_>>();
        let got = load(d.path());
        assert_eq!(exts(&got), ["xlsx", "xls", "xlsm"], "not .csv or .txt; WordPad isn't Word");
        assert!(got.iter().all(|t| t.app == "xl" && t.default));
        // Nothing new: nothing written.
        assert!(!auto_assign(d.path(), &published).unwrap());
        // The user takes .xls off: it stays off.
        let kept: Vec<Assoc> = got.into_iter().filter(|t| t.ext != "xls").collect();
        save(d.path(), &kept).unwrap();
        assert!(!auto_assign(d.path(), &published).unwrap());
        assert_eq!(exts(&load(d.path())), ["xlsx", "xlsm"]);
        // Putting it back by hand clears that.
        let mut back = load(d.path());
        back.push(Assoc { ext: "xls".into(), mime: "application/vnd.ms-excel".into(), app: "xl".into(), default: true });
        save(d.path(), &back).unwrap();
        assert!(load_file(d.path()).declined.is_empty());
    }

    #[test]
    fn defaults_are_set_and_cleared() {
        let ours = "guestwright-abc-";
        let start = "[Added Associations]\ntext/plain=gedit.desktop;\n\n[Default Applications]\ntext/plain=org.gnome.TextEditor.desktop;\napplication/pdf=guestwright-abc-1.desktop;\n";
        let w = vec![("application/msword".to_string(), "guestwright-abc-2.desktop".to_string())];
        let out = set_defaults(start, ours, &w);
        assert!(out.contains("text/plain=org.gnome.TextEditor.desktop;"), "others' defaults stay");
        assert!(!out.contains("application/pdf=guestwright-abc-1"), "our stale default goes");
        assert!(out.contains("application/msword=guestwright-abc-2.desktop;"));
        assert!(out.contains("text/plain=gedit.desktop;"), "other sections untouched");
        // Replacing someone else's default for a type we now want.
        let w2 = vec![("text/plain".to_string(), "guestwright-abc-3.desktop".to_string())];
        let out2 = set_defaults(&out, ours, &w2);
        assert!(out2.contains("[Default Applications]\ntext/plain=guestwright-abc-3.desktop;"));
        assert_eq!(out2.matches("text/plain=").count(), 2, "one in each section");
        // No file yet.
        let out3 = set_defaults("", ours, &w);
        assert_eq!(out3, "[Default Applications]\napplication/msword=guestwright-abc-2.desktop;\n");
        // Default section followed by another.
        let out4 = set_defaults("[Default Applications]\na/b=x.desktop;\n\n[Removed Associations]\n", ours, &w);
        assert!(out4.starts_with("[Default Applications]\na/b=x.desktop;\napplication/msword=guestwright-abc-2.desktop;\n\n[Removed Associations]"));
    }
}
