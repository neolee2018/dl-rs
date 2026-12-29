//! Choosing a safe local file name.

use percent_encoding::percent_decode_str;
use std::path::{Path, PathBuf};

/// Parse `Content-Disposition`, preferring RFC 5987 `filename*=`.
pub fn from_content_disposition(value: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;
    for part in split_params(value) {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim();
        if k == "filename*" {
            // charset'lang'percent-encoded
            let mut it = v.splitn(3, '\'');
            let charset = it.next().unwrap_or("").to_ascii_lowercase();
            let _lang = it.next();
            if let Some(enc) = it.next() {
                let bytes: Vec<u8> = percent_decode_str(enc).collect();
                let s = if charset == "utf-8" || charset.is_empty() {
                    String::from_utf8_lossy(&bytes).into_owned()
                } else {
                    bytes.iter().map(|&b| b as char).collect() // latin-1
                };
                extended = Some(s);
            }
        } else if k == "filename" {
            let v = v.trim_matches('"');
            // Many servers percent-encode non-ASCII names in plain filename=
            let decoded = percent_decode_str(v).decode_utf8_lossy().into_owned();
            plain = Some(decoded);
        }
    }
    extended
        .or(plain)
        .map(|s| sanitize(&s))
        .filter(|s| !s.is_empty())
}

fn split_params(v: &str) -> Vec<String> {
    // split on ';' but not inside quotes
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in v.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                cur.push(c)
            }
            ';' if !quoted => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// Last path segment of the URL, percent-decoded.
pub fn from_url(url: &url::Url) -> Option<String> {
    let seg = url.path_segments()?.rfind(|s| !s.is_empty())?;
    let s = sanitize(&percent_decode_str(seg).decode_utf8_lossy());
    (!s.is_empty()).then_some(s)
}

/// Longest name a single path component may get from [`sanitize`].
///
/// File systems cap a component at 255 units: UTF-16 code units on Windows
/// (NTFS, exFAT), bytes on Linux and macOS. The engine then appends its own
/// suffixes to the name it was given (` (12)` from [`unique_path`],
/// `.dlstate.tmp`, `.dlpart`, `.parts`, `.concat.txt`, a swapped extension),
/// so the name is capped well below 255 to leave room for the longest of
/// them. A 300-character page title used to pass straight through and fail
/// with "os error 123" (ERROR_INVALID_NAME) on Windows.
pub const NAME_MAX_UTF16: usize = 180;
/// See [`NAME_MAX_UTF16`]; the byte cap used on Linux and macOS.
pub const NAME_MAX_BYTES: usize = 220;

/// Room kept free inside a full Windows path for what the engine creates
/// under a download's name: `<name>.parts\\video_init12.seg` and the like.
const INNER_PATH_ROOM: usize = 40;
/// Below this many UTF-16 units [`fit_to_dir`] stops shrinking a name.
const MIN_NAME_UTF16: usize = 40;

/// Remove characters that are invalid on Windows or dangerous anywhere, and
/// cap the length so the engine's own suffixes still fit (see
/// [`NAME_MAX_UTF16`]). Only the last path segment is kept, so a page can
/// never choose a directory. Returns "" when nothing usable is left.
pub fn sanitize(name: &str) -> String {
    if cfg!(windows) {
        sanitize_with(name, NAME_MAX_UTF16, usize::MAX)
    } else {
        sanitize_with(name, usize::MAX, NAME_MAX_BYTES)
    }
}

/// [`sanitize`] with explicit caps: at most `max_utf16` UTF-16 code units
/// and at most `max_bytes` UTF-8 bytes. Both platforms' rules are testable
/// on either.
pub fn sanitize_with(name: &str, max_utf16: usize, max_bytes: usize) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let s: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            // bidi overrides make "exe.txt" display as "txt.exe"
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => '_',
            c => c,
        })
        .collect();
    let mut s = trim_name(&s).to_string();
    if s == "." || s == ".." {
        s.clear();
    }
    s = fit_name(&s, max_utf16, max_bytes);
    const RESERVED: [&str; 24] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "CONIN$",
        "CONOUT$",
    ];
    let stem = s
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        s.insert(0, '_');
    }
    s
}

/// Leading/trailing whitespace and trailing dots go: Windows drops trailing
/// dots and spaces itself, so the name on disk would not match.
fn trim_name(s: &str) -> &str {
    s.trim().trim_end_matches(['.', ' '])
}

/// The extension worth keeping when a name is shortened: 1-10 ASCII
/// letters or digits after the last dot, with something before it.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i)
            if i > 0
                && name.len() - i - 1 <= 10
                && name.len() - i > 1
                && name[i + 1..].bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            (&name[..i], &name[i..])
        }
        _ => (name, ""),
    }
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Shorten `name` to at most `max_utf16` UTF-16 units and `max_bytes`
/// bytes, cutting the end of the stem and keeping the extension. Cuts on
/// `char` boundaries, so a surrogate pair (emoji) is never split, then
/// trims trailing dots and spaces again.
pub fn fit_name(name: &str, max_utf16: usize, max_bytes: usize) -> String {
    let fits = |s: &str| utf16_len(s) <= max_utf16 && s.len() <= max_bytes;
    if fits(name) {
        return name.to_string();
    }
    let (stem, ext) = split_ext(name);
    let (stem, ext) =
        if fits(ext) && !ext.is_empty() && utf16_len(ext) * 2 <= max_utf16.min(max_bytes) {
            (stem, ext)
        } else {
            (name, "")
        };
    let budget_u = max_utf16.saturating_sub(utf16_len(ext));
    let budget_b = max_bytes.saturating_sub(ext.len());
    let (mut u, mut b, mut end) = (0, 0, 0);
    for (i, c) in stem.char_indices() {
        if u + c.len_utf16() > budget_u || b + c.len_utf8() > budget_b {
            break;
        }
        u += c.len_utf16();
        b += c.len_utf8();
        end = i + c.len_utf8();
    }
    let cut = trim_name(&stem[..end]);
    if cut.is_empty() {
        return String::new();
    }
    format!("{cut}{ext}")
}

/// Shorten `name` further when `dir` plus the name would leave a full
/// Windows path past MAX_PATH (260), keeping room for the work files the
/// engine creates under it. Rust's own file calls cope with long paths,
/// but ffmpeg, yt-dlp and Explorer often do not. Never goes below
/// [`MIN_NAME_UTF16`] units: a directory that deep fails with a clear
/// error from [`check_path`] instead. Elsewhere this returns `name`.
pub fn fit_to_dir(dir: &Path, name: &str) -> String {
    if !cfg!(windows) {
        return name.to_string();
    }
    let dir_len = utf16_len(&dir.to_string_lossy());
    let budget = 259usize
        .saturating_sub(dir_len + 1 + INNER_PATH_ROOM)
        .clamp(MIN_NAME_UTF16, NAME_MAX_UTF16);
    fit_name(name, budget, usize::MAX)
}

/// A clear error for a path the OS will refuse by length, instead of the
/// bare "os error 123/206" Windows gives. `Ok` everywhere else.
pub fn check_path(p: &Path) -> std::result::Result<(), String> {
    if let Some(n) = p.file_name() {
        let n = n.to_string_lossy();
        let (len, max, unit) = if cfg!(windows) {
            (utf16_len(&n), 255, "UTF-16 units")
        } else {
            (n.len(), 255, "bytes")
        };
        if len > max {
            return Err(format!(
                "file name is too long ({len} {unit}, the limit is {max}): {}",
                p.display()
            ));
        }
    }
    Ok(())
}

fn taken(p: &Path) -> bool {
    let side = |ext: &str| {
        let mut s = p.as_os_str().to_owned();
        s.push(ext);
        PathBuf::from(s)
    };
    p.exists() || side(".dlpart").exists() || side(".dlstate").exists()
}

/// `file.zip` -> `file (1).zip` -> `file (2).zip` ... until neither the
/// file nor an unfinished download of that name exists.
pub fn unique_path(path: &Path) -> PathBuf {
    if !taken(path) {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or(Path::new(""));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for i in 1.. {
        let p = parent.join(format!("{stem} ({i}){ext}"));
        if !taken(&p) {
            return p;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disposition_prefers_extended() {
        let v = r#"attachment; filename="fallback.txt"; filename*=UTF-8''%E4%B8%AD%E6%96%87.pdf"#;
        assert_eq!(from_content_disposition(v).unwrap(), "中文.pdf");
    }

    #[test]
    fn disposition_plain_and_quotes() {
        assert_eq!(
            from_content_disposition(r#"attachment; filename="a;b.zip""#).unwrap(),
            "a;b.zip"
        );
        assert_eq!(
            from_content_disposition("inline; filename=report.csv").unwrap(),
            "report.csv"
        );
        assert!(from_content_disposition("attachment").is_none());
    }

    #[test]
    fn sanitize_rules() {
        assert_eq!(sanitize("../../etc/passwd"), "passwd");
        assert_eq!(sanitize("a<b>:c?.txt"), "a_b__c_.txt");
        assert_eq!(sanitize("CON.txt"), "_CON.txt");
        assert_eq!(sanitize("name. "), "name");
    }

    #[test]
    fn sanitize_control_and_trailing() {
        assert_eq!(sanitize("a\tb\u{0}c.mp4"), "a_b_c.mp4");
        assert_eq!(sanitize("title... "), "title");
        assert_eq!(sanitize("  .. "), "");
        assert_eq!(sanitize("con .txt"), "_con .txt");
        assert_eq!(sanitize("CONOUT$"), "_CONOUT$");
        assert_eq!(sanitize("evil\u{202E}gpj.exe"), "evil_gpj.exe");
    }

    fn u16len(s: &str) -> usize {
        s.encode_utf16().count()
    }

    /// The user's case: a ~300-character Japanese video title with "—",
    /// brackets, "!" and dots, sent by the popup as `<title>.mp4`.
    fn long_title() -> String {
        let t = "【4K60fps】超絶かわいい新人アイドル——初めての撮影会！[限定公開] Vol.2 ".repeat(8);
        format!("{t}.mp4")
    }

    #[test]
    fn windows_cap_counts_utf16_and_keeps_extension() {
        let name = long_title();
        assert!(name.chars().count() > 300);
        let s = sanitize_with(&name, NAME_MAX_UTF16, usize::MAX);
        assert!(s.ends_with(".mp4"), "{s}");
        assert!(u16len(&s) <= NAME_MAX_UTF16, "{}", u16len(&s));
        assert!(u16len(&s) > NAME_MAX_UTF16 - 8);
        // the longest suffixes the engine adds still fit in 255
        for suffix in [" (99).dlstate.tmp", ".dlpart", ".parts", ".concat.txt"] {
            assert!(u16len(&format!("{s}{suffix}")) <= 255);
        }
        assert!(!s.trim_end_matches(".mp4").ends_with([' ', '.']));
    }

    #[test]
    fn unix_cap_counts_bytes() {
        let s = sanitize_with(&long_title(), usize::MAX, NAME_MAX_BYTES);
        assert!(s.ends_with(".mp4"));
        assert!(s.len() <= NAME_MAX_BYTES);
        assert!(format!("{s} (99).dlstate.tmp").len() <= 255);
    }

    #[test]
    fn platform_sanitize_is_within_limits() {
        let s = sanitize(&long_title());
        assert!(s.ends_with(".mp4"));
        if cfg!(windows) {
            assert!(u16len(&s) <= NAME_MAX_UTF16);
        } else {
            assert!(s.len() <= NAME_MAX_BYTES);
        }
    }

    #[test]
    fn emoji_never_split() {
        // each 😀 is a surrogate pair (2 UTF-16 units, 4 bytes)
        let name = format!("{}.webm", "😀".repeat(200));
        let s = sanitize_with(&name, 11 + 5, usize::MAX);
        assert_eq!(s, format!("{}.webm", "😀".repeat(5)));
        let s = sanitize_with(&name, usize::MAX, 15 + 5);
        assert_eq!(s, format!("{}.webm", "😀".repeat(3)));
        assert!(String::from_utf16(&s.encode_utf16().collect::<Vec<_>>()).is_ok());
    }

    #[test]
    fn truncation_retrims_trailing_dots() {
        // cut lands right after "a. " -> the dot and space go too
        let s = fit_name("abcd. efghijkl.mp4", 10, usize::MAX);
        assert_eq!(s, "abcd.mp4");
        // no recognisable extension: the whole name is cut
        assert_eq!(fit_name("abcdefghij", 4, usize::MAX), "abcd");
        assert_eq!(fit_name("short.mp4", 100, 100), "short.mp4");
    }

    #[cfg(windows)]
    #[test]
    fn fit_to_dir_keeps_full_path_under_max_path() {
        let dir = std::path::PathBuf::from(format!("C:\\{}", "d".repeat(150)));
        let s = fit_to_dir(&dir, &sanitize(&long_title()));
        assert!(s.ends_with(".mp4"), "{s}");
        let dir_len = u16len(&dir.to_string_lossy());
        assert!(dir_len + 1 + u16len(&s) + INNER_PATH_ROOM <= 259);
        // a short folder leaves the sanitized name alone
        let s2 = fit_to_dir(Path::new("C:\\dl"), &sanitize(&long_title()));
        assert_eq!(s2, sanitize(&long_title()));
    }

    #[test]
    fn check_path_flags_overlong_component() {
        let long = std::path::PathBuf::from(format!("/tmp/{}", "a".repeat(300)));
        assert!(check_path(&long).unwrap_err().contains("too long"));
        assert!(check_path(Path::new("/tmp/ok.mp4")).is_ok());
    }

    #[test]
    fn url_name() {
        let u = url::Url::parse("https://x.com/dir/My%20File.iso?x=1").unwrap();
        assert_eq!(from_url(&u).unwrap(), "My File.iso");
        let u = url::Url::parse("https://x.com/").unwrap();
        assert!(from_url(&u).is_none());
    }
}
