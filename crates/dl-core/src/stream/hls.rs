//! HLS (m3u8) playlists: master -> best variant (+ separate audio), media
//! playlist -> segments with byte ranges, AES-128 keys and fMP4 init maps.

use super::{Key, Segment, Track};
use anyhow::{bail, Context, Result};
use url::Url;

/// `KEY=value,KEY="quoted, value"` attribute lists.
pub fn attrs(s: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut rest = s.trim();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq].trim().to_ascii_uppercase();
        rest = &rest[eq + 1..];
        let value;
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            value = r[..end].to_string();
            rest = r.get(end + 1..).unwrap_or("");
            rest = rest.trim_start_matches(',');
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            value = rest[..end].trim().to_string();
            rest = rest.get(end + 1..).unwrap_or("");
        }
        out.push((key, value));
        rest = rest.trim_start();
    }
    out
}

fn get<'a>(a: &'a [(String, String)], k: &str) -> Option<&'a str> {
    a.iter().find(|(x, _)| x == k).map(|(_, v)| v.as_str())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub url: Url,
    pub bandwidth: u64,
    pub height: u32,
    pub audio_group: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rendition {
    pub url: Url,
    pub group: String,
    pub default: bool,
    pub language: Option<String>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    Master {
        variants: Vec<Variant>,
        audio: Vec<Rendition>,
    },
    Media(MediaPlaylist),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlaylist {
    /// every distinct EXT-X-MAP in order; segments point into this list
    pub inits: Vec<Segment>,
    pub segments: Vec<Segment>,
    pub ended: bool,
    pub target_duration: f64,
    pub media_sequence: u64,
}

pub fn parse(text: &str, base: &Url) -> Result<Playlist> {
    let text = text.trim_start_matches('\u{feff}');
    if !text.trim_start().starts_with("#EXTM3U") {
        bail!("not an HLS playlist (missing #EXTM3U)");
    }
    if text.contains("#EXT-X-STREAM-INF") {
        return parse_master(text, base);
    }
    parse_media(text, base).map(Playlist::Media)
}

fn parse_master(text: &str, base: &Url) -> Result<Playlist> {
    let mut variants = vec![];
    let mut audio = vec![];
    let mut pending: Option<Vec<(String, String)>> = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(a) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(attrs(a));
        } else if let Some(a) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = attrs(a);
            if get(&a, "TYPE") == Some("AUDIO") {
                if let Some(uri) = get(&a, "URI") {
                    audio.push(Rendition {
                        url: base.join(uri)?,
                        group: get(&a, "GROUP-ID").unwrap_or("").into(),
                        default: get(&a, "DEFAULT") == Some("YES"),
                        language: get(&a, "LANGUAGE").map(Into::into),
                    });
                }
            }
        } else if !line.starts_with('#') {
            if let Some(a) = pending.take() {
                let height = get(&a, "RESOLUTION")
                    .and_then(|r| r.split_once('x'))
                    .and_then(|(_, h)| h.parse().ok())
                    .unwrap_or(0);
                variants.push(Variant {
                    url: base.join(line)?,
                    bandwidth: get(&a, "BANDWIDTH")
                        .and_then(|b| b.parse().ok())
                        .unwrap_or(0),
                    height,
                    audio_group: get(&a, "AUDIO").map(Into::into),
                });
            }
        }
    }
    if variants.is_empty() {
        bail!("master playlist has no variants");
    }
    Ok(Playlist::Master { variants, audio })
}

fn parse_byterange(s: &str, next: u64) -> Option<(u64, u64)> {
    let (len, off) = match s.split_once('@') {
        Some((l, o)) => (l.trim().parse().ok()?, o.trim().parse().ok()?),
        None => (s.trim().parse().ok()?, next),
    };
    Some((off, len))
}

fn parse_iv(s: &str) -> Result<[u8; 16]> {
    let h = s.trim_start_matches("0x").trim_start_matches("0X");
    let bytes = hex::decode(format!("{h:0>32}")).context("bad IV")?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("IV must be 16 bytes"))
}

pub fn parse_media(text: &str, base: &Url) -> Result<MediaPlaylist> {
    let mut segs = vec![];
    let mut inits: Vec<Segment> = vec![];
    let mut cur_init: Option<usize> = None;
    let mut key: Option<Key> = None;
    let mut seq: u64 = 0;
    let mut media_sequence = 0;
    let mut range: Option<(u64, u64)> = None;
    let mut next_off = 0u64;
    let mut ended = false;
    let mut target = 6.0;
    let mut in_segment = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = v.trim().parse().unwrap_or(0);
            media_sequence = seq;
        } else if let Some(v) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target = v.trim().parse().unwrap_or(6.0);
        } else if line.starts_with("#EXTINF:") {
            in_segment = true;
        } else if let Some(v) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = parse_byterange(v, next_off);
        } else if let Some(v) = line.strip_prefix("#EXT-X-KEY:") {
            let a = attrs(v);
            match get(&a, "METHOD").unwrap_or("NONE") {
                "NONE" => key = None,
                "AES-128" => {
                    let uri = get(&a, "URI").context("AES-128 key without URI")?;
                    key = Some(Key {
                        url: base.join(uri)?,
                        iv: get(&a, "IV").map(parse_iv).transpose()?,
                    });
                }
                m => bail!("encryption method {m} is DRM or not supported"),
            }
        } else if let Some(v) = line.strip_prefix("#EXT-X-MAP:") {
            let a = attrs(v);
            let uri = get(&a, "URI").context("EXT-X-MAP without URI")?;
            let m = Segment {
                url: base.join(uri)?,
                range: get(&a, "BYTERANGE").and_then(|r| parse_byterange(r, 0)),
                key: key.clone(),
                seq: 0,
                init: None,
            };
            cur_init = Some(
                match inits
                    .iter()
                    .position(|x| x.url == m.url && x.range == m.range)
                {
                    Some(i) => i,
                    None => {
                        inits.push(m);
                        inits.len() - 1
                    }
                },
            );
        } else if line == "#EXT-X-ENDLIST" {
            ended = true;
        } else if !line.starts_with('#') && in_segment {
            if let Some((off, len)) = range {
                next_off = off + len;
            }
            segs.push(Segment {
                url: base.join(line)?,
                range: range.take(),
                key: key.clone(),
                seq,
                init: cur_init,
            });
            seq += 1;
            in_segment = false;
        }
    }
    Ok(MediaPlaylist {
        inits,
        segments: segs,
        ended,
        target_duration: target,
        media_sequence,
    })
}

/// Extension the assembled track should get.
pub fn track_ext(p: &MediaPlaylist) -> &'static str {
    if !p.inits.is_empty() {
        return "mp4";
    }
    let path = p
        .segments
        .first()
        .map(|s| s.url.path().to_ascii_lowercase())
        .unwrap_or_default();
    if path.ends_with(".aac") {
        "aac"
    } else if path.ends_with(".mp4") || path.ends_with(".m4s") {
        "mp4"
    } else {
        "ts"
    }
}

/// Choose the best variant: highest resolution, then bandwidth.
pub fn best_variant(variants: &[Variant]) -> &Variant {
    variants
        .iter()
        .max_by_key(|v| (v.height, v.bandwidth))
        .expect("non-empty")
}

pub fn pick_audio<'a>(v: &Variant, audio: &'a [Rendition]) -> Option<&'a Rendition> {
    let g = v.audio_group.as_ref()?;
    let group: Vec<_> = audio.iter().filter(|r| &r.group == g).collect();
    group.iter().find(|r| r.default).or(group.first()).copied()
}

pub fn to_track(name: &'static str, p: &MediaPlaylist) -> Track {
    Track {
        name,
        ext: track_ext(p),
        inits: p.inits.clone(),
        segments: p.segments.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.example.com/v/master.m3u8").unwrap()
    }

    #[test]
    fn attribute_lists() {
        let a = attrs(
            r#"BANDWIDTH=1280000,CODECS="avc1.4d401f,mp4a.40.2",RESOLUTION=1280x720,AUDIO="aud""#,
        );
        assert_eq!(get(&a, "CODECS"), Some("avc1.4d401f,mp4a.40.2"));
        assert_eq!(get(&a, "RESOLUTION"), Some("1280x720"));
        assert_eq!(get(&a, "AUDIO"), Some("aud"));
    }

    #[test]
    fn master_picks_best_and_audio() {
        let t = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES,URI=\"audio/en.m3u8\"\n\
                 #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,AUDIO=\"a\"\nlow/index.m3u8\n\
                 #EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1920x1080,AUDIO=\"a\"\nhi/index.m3u8\n";
        let Playlist::Master { variants, audio } = parse(t, &base()).unwrap() else {
            panic!()
        };
        let v = best_variant(&variants);
        assert_eq!(v.url.as_str(), "https://cdn.example.com/v/hi/index.m3u8");
        assert_eq!(
            pick_audio(v, &audio).unwrap().url.as_str(),
            "https://cdn.example.com/v/audio/en.m3u8"
        );
    }

    #[test]
    fn media_with_keys_ranges_and_map() {
        let t = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n\
                 #EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"\n\
                 #EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\",IV=0x0000000000000000000000000000000A\n\
                 #EXTINF:4.0,\n#EXT-X-BYTERANGE:1000@720\nall.mp4\n\
                 #EXTINF:4.0,\n#EXT-X-BYTERANGE:500\nall.mp4\n\
                 #EXT-X-KEY:METHOD=NONE\n#EXTINF:2.0,\nlast.m4s\n#EXT-X-ENDLIST\n";
        let p = parse_media(t, &base()).unwrap();
        assert!(p.ended);
        assert_eq!(p.inits[0].range, Some((0, 720)));
        assert!(p.segments.iter().all(|s| s.init == Some(0)));
        assert_eq!(p.segments.len(), 3);
        assert_eq!(p.segments[0].range, Some((720, 1000)));
        assert_eq!(
            p.segments[1].range,
            Some((1720, 500)),
            "offset continues from previous range"
        );
        assert_eq!(p.segments[0].seq, 7);
        assert_eq!(p.segments[0].key.as_ref().unwrap().iv.unwrap()[15], 10);
        assert!(p.segments[2].key.is_none());
        assert_eq!(track_ext(&p), "mp4");
    }

    #[test]
    fn init_switch_mid_playlist() {
        let t = "#EXTM3U\n#EXT-X-MAP:URI=\"a.mp4\"\n#EXTINF:4,\n1.m4s\n#EXT-X-DISCONTINUITY\n\
                 #EXT-X-MAP:URI=\"ad.mp4\"\n#EXTINF:4,\nad1.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"a.mp4\"\n#EXTINF:4,\n2.m4s\n";
        let p = parse_media(t, &base()).unwrap();
        assert_eq!(p.inits.len(), 2);
        let idx: Vec<_> = p.segments.iter().map(|s| s.init).collect();
        assert_eq!(idx, [Some(0), Some(1), Some(0)]);
    }

    #[test]
    fn sample_aes_is_refused() {
        let t = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"\n#EXTINF:4,\na.ts\n";
        assert!(parse_media(t, &base()).is_err());
    }
}
