//! Mapping between Windows clipboard formats and MIME types, plus the
//! conversions the agent and host need (CF_HTML headers, line endings).

pub const MIME_TEXT: &str = "text/plain;charset=utf-8";
pub const MIME_HTML: &str = "text/html";
pub const MIME_RTF: &str = "text/rtf";
pub const MIME_PNG: &str = "image/png";
pub const MIME_BMP: &str = "image/bmp";
pub const MIME_URI_LIST: &str = "text/uri-list";

/// Standard Windows clipboard format IDs.
pub const CF_DIB: u32 = 8;
pub const CF_UNICODETEXT: u32 = 13;
pub const CF_HDROP: u32 = 15;

/// A Windows clipboard format: either a predefined ID or a registered name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WinFormat {
    Id(u32),
    Named(&'static str),
}

/// (Windows format, MIME) pairs in preference order: richest first.
pub const MAPPING: &[(WinFormat, &str)] = &[
    (WinFormat::Named("PNG"), MIME_PNG),
    (WinFormat::Id(CF_DIB), MIME_BMP),
    (WinFormat::Named("HTML Format"), MIME_HTML),
    (WinFormat::Named("Rich Text Format"), MIME_RTF),
    (WinFormat::Id(CF_HDROP), MIME_URI_LIST),
    (WinFormat::Id(CF_UNICODETEXT), MIME_TEXT),
];

pub fn mime_for_windows(f: &WinFormat) -> Option<&'static str> {
    MAPPING.iter().find(|(w, _)| w == f).map(|(_, m)| *m)
}

pub fn windows_for_mime(mime: &str) -> Option<WinFormat> {
    let m = normalise_mime(mime);
    MAPPING.iter().find(|(_, x)| *x == m).map(|(w, _)| w.clone())
}

/// Collapse the many spellings Linux apps use for plain text.
pub fn normalise_mime(mime: &str) -> &str {
    match mime {
        "text/plain" | "UTF8_STRING" | "STRING" | "TEXT" | "text/plain;charset=UTF-8"
        | "text/plain;charset=utf-8" => MIME_TEXT,
        "image/x-png" => MIME_PNG,
        other => other,
    }
}

/// Pick the best format from `offered` that the receiver `accepts`.
pub fn best_match<'a>(offered: &'a [String], accepts: &[&str]) -> Option<&'a str> {
    MAPPING
        .iter()
        .map(|(_, m)| *m)
        .filter(|m| accepts.contains(m))
        .find_map(|m| offered.iter().find(|o| normalise_mime(o) == m).map(|s| s.as_str()))
}

pub fn crlf_to_lf(s: &str) -> String {
    s.replace("\r\n", "\n")
}

pub fn lf_to_crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + s.len() / 32);
    let mut prev = '\0';
    for c in s.chars() {
        if c == '\n' && prev != '\r' {
            out.push('\r');
        }
        out.push(c);
        prev = c;
    }
    out
}

const START_FRAG: &str = "<!--StartFragment-->";
const END_FRAG: &str = "<!--EndFragment-->";

/// Wrap an HTML fragment in the CF_HTML ("HTML Format") header Windows apps expect.
pub fn cf_html_wrap(fragment: &str) -> Vec<u8> {
    // Offsets are byte positions, written as fixed-width 10-digit numbers so
    // the header length doesn't depend on them.
    const HEADER_TEMPLATE_LEN: usize = "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n".len();
    let prefix = format!("<html><body>\r\n{START_FRAG}");
    let suffix = format!("{END_FRAG}\r\n</body></html>");
    let start_html = HEADER_TEMPLATE_LEN;
    let start_frag = start_html + prefix.len();
    let end_frag = start_frag + fragment.len();
    let end_html = end_frag + suffix.len();
    let header = format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_frag:010}\r\nEndFragment:{end_frag:010}\r\n"
    );
    debug_assert_eq!(header.len(), HEADER_TEMPLATE_LEN);
    let mut out = header.into_bytes();
    out.extend_from_slice(prefix.as_bytes());
    out.extend_from_slice(fragment.as_bytes());
    out.extend_from_slice(suffix.as_bytes());
    out
}

/// Extract the fragment from CF_HTML data. Falls back to the whole HTML
/// part, then to the input, for apps that write sloppy headers.
pub fn cf_html_unwrap(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let field = |name: &str| -> Option<usize> {
        text.lines()
            .take(12)
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|v| *v >= 0)
            .map(|v| v as usize)
    };
    let slice = |a: usize, b: usize| -> Option<String> {
        (a <= b && b <= data.len()).then(|| String::from_utf8_lossy(&data[a..b]).into_owned())
    };
    if let (Some(a), Some(b)) = (field("StartFragment:"), field("EndFragment:")) {
        if let Some(s) = slice(a, b) {
            return s;
        }
    }
    if let (Some(a), Some(b)) = (field("StartHTML:"), field("EndHTML:")) {
        if let Some(s) = slice(a, b) {
            return s;
        }
    }
    text.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cf_html_round_trip_including_non_ascii() {
        for frag in ["<b>bold</b>", "<p>Café – £5 – 日本</p>", ""] {
            let wrapped = cf_html_wrap(frag);
            assert_eq!(cf_html_unwrap(&wrapped), frag);
        }
    }

    #[test]
    fn cf_html_offsets_point_at_markers() {
        let w = cf_html_wrap("<i>x</i>");
        let s = String::from_utf8(w.clone()).unwrap();
        let start: usize = s.lines().find_map(|l| l.strip_prefix("StartFragment:")).unwrap().parse().unwrap();
        assert!(s[..start].ends_with(START_FRAG));
        let end: usize = s.lines().find_map(|l| l.strip_prefix("EndFragment:")).unwrap().parse().unwrap();
        assert!(s[end..].starts_with(END_FRAG));
        let start_html: usize = s.lines().find_map(|l| l.strip_prefix("StartHTML:")).unwrap().parse().unwrap();
        assert!(s[start_html..].starts_with("<html>"));
    }

    #[test]
    fn unwrap_tolerates_bad_offsets() {
        let bad = b"Version:0.9\r\nStartFragment:99999\r\nEndFragment:100000\r\n<b>x</b>";
        assert!(cf_html_unwrap(bad).contains("<b>x</b>"));
    }

    #[test]
    fn line_endings() {
        assert_eq!(lf_to_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
        assert_eq!(crlf_to_lf("a\r\nb\nc"), "a\nb\nc");
        assert_eq!(crlf_to_lf(&lf_to_crlf("x\ny\n")), "x\ny\n");
    }

    #[test]
    fn mapping_both_ways() {
        assert_eq!(mime_for_windows(&WinFormat::Id(CF_UNICODETEXT)), Some(MIME_TEXT));
        assert_eq!(windows_for_mime("UTF8_STRING"), Some(WinFormat::Id(CF_UNICODETEXT)));
        assert_eq!(windows_for_mime("text/html"), Some(WinFormat::Named("HTML Format")));
        assert_eq!(windows_for_mime("application/x-unknown"), None);
    }

    #[test]
    fn best_match_prefers_richer_formats() {
        let offered = vec!["text/plain".to_string(), "text/html".to_string(), "image/png".to_string()];
        assert_eq!(best_match(&offered, &[MIME_TEXT, MIME_HTML]), Some("text/html"));
        assert_eq!(best_match(&offered, &[MIME_TEXT]), Some("text/plain"));
        assert_eq!(best_match(&offered, &[MIME_RTF]), None);
    }
}
