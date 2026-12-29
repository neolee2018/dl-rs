//! Built-in page parser: finds media a page links to without any
//! site-specific rules — `<video>/<source>` tags, Open Graph / Twitter
//! player tags, JSON-LD `VideoObject`, and any `.m3u8` / `.mpd` / video
//! file URL written in the page (inline scripts included).

use super::{Format, PageInfo};
use url::Url;

/// HTML entities that matter inside attribute values and JSON strings.
fn unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x2F;", "/")
        .replace("&#47;", "/")
        .replace("\\u0026", "&")
        .replace("\\u002F", "/")
        .replace("\\/", "/")
}

/// Value of `attr` in a single tag's text (`<meta property=".." content="..">`).
fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(name) {
        let at = from + i;
        from = at + name.len();
        // must be a whole attribute name
        let before = lower[..at].chars().last();
        if !matches!(before, Some(' ' | '\t' | '\n' | '\r')) {
            continue;
        }
        let rest = tag[at + name.len()..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let v = match rest.chars().next() {
            Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or(""),
            _ => rest
                .split(|c: char| c.is_whitespace() || c == '>')
                .next()
                .unwrap_or(""),
        };
        return Some(unescape(v));
    }
    None
}

/// Every `<name ...>` opening tag in the document.
fn tags<'a>(html: &'a str, name: &str) -> Vec<&'a str> {
    let lower = html.to_ascii_lowercase();
    let pat = format!("<{name}");
    let mut out = vec![];
    let mut from = 0;
    while let Some(i) = lower[from..].find(&pat) {
        let start = from + i;
        let after = lower.as_bytes().get(start + pat.len()).copied();
        from = start + pat.len();
        if !matches!(after, Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')) {
            continue;
        }
        let end = lower[start..]
            .find('>')
            .map_or(html.len(), |e| start + e + 1);
        out.push(&html[start..end]);
        from = end;
    }
    out
}

fn kind_of(url: &Url) -> Option<&'static str> {
    let p = url.path().to_ascii_lowercase();
    if p.ends_with(".m3u8") {
        Some("hls")
    } else if p.ends_with(".mpd") {
        Some("dash")
    } else if [
        ".mp4", ".webm", ".mkv", ".mov", ".m4v", ".flv", ".mp3", ".m4a", ".ogg", ".aac",
    ]
    .iter()
    .any(|e| p.ends_with(e))
    {
        Some("file")
    } else {
        None
    }
}

fn title_of(html: &str) -> Option<String> {
    for t in tags(html, "meta") {
        let key = attr(t, "property")
            .or_else(|| attr(t, "name"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if key == "og:title" || key == "twitter:title" {
            if let Some(c) = attr(t, "content").filter(|c| !c.trim().is_empty()) {
                return Some(c.trim().to_string());
            }
        }
    }
    let lower = html.to_ascii_lowercase();
    let s = lower.find("<title")?;
    let s = s + lower[s..].find('>')? + 1;
    let e = s + lower[s..].find("</title>")?;
    let t = unescape(html[s..e].trim());
    (!t.is_empty()).then_some(t)
}

/// URLs written anywhere in the text that end in a media extension.
fn scan_urls(html: &str) -> Vec<String> {
    let text = unescape(html);
    let mut out = vec![];
    let mut from = 0;
    while let Some(i) = text[from..].find("http") {
        let start = from + i;
        let end = text[start..]
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\\' | ')' | '`')
            })
            .map_or(text.len(), |e| start + e);
        let cand = &text[start..end];
        from = end.max(start + 4);
        if !(cand.starts_with("http://") || cand.starts_with("https://")) {
            continue;
        }
        let path = cand
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if [".m3u8", ".mpd", ".mp4", ".webm", ".m4v", ".mov"]
            .iter()
            .any(|e| path.ends_with(e))
        {
            out.push(cand.to_string());
        }
    }
    out
}

/// Parse a page. `base` is the page URL (after redirects).
pub fn parse(html: &str, base: &Url) -> PageInfo {
    let mut found: Vec<(Url, &'static str, u8)> = vec![]; // (url, kind, priority: lower first)
    let mut push = |raw: &str, prio: u8| {
        let raw = raw.trim();
        if raw.is_empty() || raw.starts_with("blob:") || raw.starts_with("data:") {
            return;
        }
        if let Ok(u) = base.join(raw) {
            if !matches!(u.scheme(), "http" | "https") {
                return;
            }
            let kind = kind_of(&u).unwrap_or("file");
            if !found.iter().any(|(x, _, _)| *x == u) {
                found.push((u, kind, prio));
            }
        }
    };

    for t in tags(html, "video")
        .into_iter()
        .chain(tags(html, "audio"))
        .chain(tags(html, "source"))
    {
        if let Some(s) = attr(t, "src") {
            push(&s, 0);
        }
    }
    for t in tags(html, "meta") {
        let key = attr(t, "property")
            .or_else(|| attr(t, "name"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(
            key.as_str(),
            "og:video" | "og:video:url" | "og:video:secure_url" | "twitter:player:stream"
        ) {
            if let Some(c) = attr(t, "content") {
                push(&c, 1);
            }
        }
    }
    // JSON-LD VideoObject contentUrl
    let lower = html.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find("\"contenturl\"") {
        let at = from + i + "\"contenturl\"".len();
        from = at;
        let rest = html[at..].trim_start().trim_start_matches(':').trim_start();
        if let Some(r) = rest.strip_prefix('"') {
            if let Some(v) = r.split('"').next() {
                push(&unescape(v), 1);
            }
        }
    }
    for u in scan_urls(html) {
        push(&u, 2);
    }

    // streams first (they usually carry the best quality), then by source
    found.sort_by_key(|(u, kind, prio)| {
        let k = match *kind {
            "hls" | "dash" => 0,
            _ if kind_of(u).is_some() => 1,
            _ => 2,
        };
        (k, *prio)
    });
    let formats = found
        .into_iter()
        .map(|(u, kind, _)| Format {
            id: String::new(),
            url: u.to_string(),
            kind: kind.into(),
            ext: kind_of(&u)
                .map(|_| {
                    u.path()
                        .rsplit('.')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                })
                .unwrap_or_default(),
            height: None,
            bitrate: None,
            vcodec: None,
            acodec: None,
            headers: vec![],
            filesize: None,
        })
        .collect();
    PageInfo {
        title: title_of(html),
        formats,
        video: None,
        audio: None,
        extractor: "generic".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_media_in_tags_meta_jsonld_and_scripts() {
        let html = r#"<html><head><title>Fallback</title>
<meta property="og:title" content="My &amp; Clip">
<meta property="og:video:secure_url" content="https://cdn.example.com/og.mp4">
<script type="application/ld+json">{"@type":"VideoObject","contentUrl":"https:\/\/cdn.example.com\/ld.mp4"}</script>
</head><body>
<video controls poster="p.jpg"><source src="/media/clip.webm" type="video/webm"></video>
<video src="blob:https://x/123"></video>
<script>var player = {hls: "https://stream.example.com/live/master.m3u8?token=a\u0026b=1"};</script>
<a href="https://example.com/page.html">x</a>
</body></html>"#;
        let base = Url::parse("https://example.com/watch/1").unwrap();
        let p = parse(html, &base);
        assert_eq!(p.title.as_deref(), Some("My & Clip"));
        let urls: Vec<&str> = p.formats.iter().map(|f| f.url.as_str()).collect();
        assert_eq!(
            urls[0], "https://stream.example.com/live/master.m3u8?token=a&b=1",
            "streams first"
        );
        assert_eq!(p.formats[0].kind, "hls");
        assert!(urls.contains(&"https://example.com/media/clip.webm"));
        assert!(urls.contains(&"https://cdn.example.com/og.mp4"));
        assert!(urls.contains(&"https://cdn.example.com/ld.mp4"));
        assert!(!urls
            .iter()
            .any(|u| u.starts_with("blob:") || u.ends_with(".html")));
    }

    #[test]
    fn attribute_parsing() {
        assert_eq!(
            attr(
                r#"<meta name='twitter:player:stream' content=x.mp4>"#,
                "content"
            )
            .as_deref(),
            Some("x.mp4")
        );
        assert_eq!(
            attr(r#"<source data-src="a" src="b">"#, "src").as_deref(),
            Some("b")
        );
    }
}
