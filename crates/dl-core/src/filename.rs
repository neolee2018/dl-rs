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

/// Remove characters that are invalid on Windows or dangerous anywhere.
pub fn sanitize(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut s: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    s = s.trim().trim_end_matches(['.', ' ']).to_string();
    if s == "." || s == ".." {
        s.clear();
    }
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        s.insert(0, '_');
    }
    if s.chars().count() > 200 {
        s = s.chars().take(200).collect();
    }
    s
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
    fn url_name() {
        let u = url::Url::parse("https://x.com/dir/My%20File.iso?x=1").unwrap();
        assert_eq!(from_url(&u).unwrap(), "My File.iso");
        let u = url::Url::parse("https://x.com/").unwrap();
        assert!(from_url(&u).is_none());
    }
}
