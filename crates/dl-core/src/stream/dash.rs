//! MPEG-DASH (static MPD): best video + best audio representation, with
//! SegmentTemplate ($Number$ / $Time$ / SegmentTimeline), SegmentList and
//! single-file (SegmentBase) representations.

use super::{Segment, Track};
use anyhow::{bail, Context, Result};
use roxmltree::{Document, Node};
use url::Url;

/// ISO 8601 duration as used by MPD (`PT1H2M3.5S`, `P1DT2H`).
pub fn parse_duration(s: &str) -> Option<f64> {
    let s = s.trim().strip_prefix('P')?;
    let (date, time) = s.split_once('T').unwrap_or((s, ""));
    let mut total = 0.0;
    let mut num = String::new();
    for c in date.chars() {
        match c {
            'Y' => total += num.parse::<f64>().ok()? * 365.0 * 86400.0,
            'M' => total += num.parse::<f64>().ok()? * 30.0 * 86400.0,
            'W' => total += num.parse::<f64>().ok()? * 7.0 * 86400.0,
            'D' => total += num.parse::<f64>().ok()? * 86400.0,
            _ => {
                num.push(c);
                continue;
            }
        }
        num.clear();
    }
    for c in time.chars() {
        match c {
            'H' => total += num.parse::<f64>().ok()? * 3600.0,
            'M' => total += num.parse::<f64>().ok()? * 60.0,
            'S' => total += num.parse::<f64>().ok()?,
            _ => {
                num.push(c);
                continue;
            }
        }
        num.clear();
    }
    Some(total)
}

fn child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.children()
        .find(|c| c.is_element() && c.tag_name().name() == name)
}

fn children<'a, 'i>(n: Node<'a, 'i>, name: &'static str) -> impl Iterator<Item = Node<'a, 'i>> {
    n.children()
        .filter(move |c| c.is_element() && c.tag_name().name() == name)
}

/// Resolve BaseURL elements from the MPD root down to `n`.
fn base_for(n: Node, manifest: &Url) -> Result<Url> {
    let mut chain: Vec<Node> = n.ancestors().filter(|a| a.is_element()).collect();
    chain.reverse();
    let mut base = manifest.clone();
    for a in chain {
        if let Some(b) = child(a, "BaseURL").and_then(|b| b.text()) {
            base = base.join(b.trim())?;
        }
    }
    Ok(base)
}

/// Fill a SegmentTemplate pattern.
pub fn fill(template: &str, rep_id: &str, bandwidth: u64, number: u64, time: u64) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('$') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('$') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let tag = &after[..end];
        let (name, fmt) = tag.split_once('%').unwrap_or((tag, ""));
        let width: usize = fmt
            .trim_start_matches('0')
            .trim_end_matches('d')
            .parse()
            .unwrap_or(0);
        let pad = |v: u64| format!("{v:0width$}");
        match name {
            "" => out.push('$'),
            "RepresentationID" => out.push_str(rep_id),
            "Number" => out.push_str(&pad(number)),
            "Time" => out.push_str(&pad(time)),
            "Bandwidth" => out.push_str(&pad(bandwidth)),
            _ => {
                out.push('$');
                out.push_str(tag);
                out.push('$');
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Attribute lookup that falls back to the parent's element of the same
/// kind (SegmentTemplate on AdaptationSet vs Representation).
fn attr_chain<'a>(nodes: &[Node<'a, 'a>], name: &str) -> Option<&'a str> {
    nodes.iter().find_map(|n| n.attribute(name))
}

fn mime_of(rep: Node, set: Node) -> String {
    rep.attribute("mimeType")
        .or(set.attribute("mimeType"))
        .map(String::from)
        .or_else(|| set.attribute("contentType").map(|c| format!("{c}/")))
        .unwrap_or_default()
}

pub fn parse(text: &str, manifest: &Url) -> Result<Vec<Track>> {
    let doc = Document::parse(text).context("invalid MPD XML")?;
    let mpd = doc.root_element();
    if mpd.tag_name().name() != "MPD" {
        bail!("not a DASH manifest");
    }
    if mpd.attribute("type") == Some("dynamic") {
        bail!("live DASH streams are not supported yet");
    }
    if mpd
        .descendants()
        .any(|n| n.is_element() && n.tag_name().name() == "ContentProtection")
    {
        bail!("this stream is DRM protected and cannot be downloaded");
    }
    let periods: Vec<Node> = children(mpd, "Period").collect();
    if periods.is_empty() {
        bail!("MPD has no Period");
    }
    let total = mpd
        .attribute("mediaPresentationDuration")
        .and_then(parse_duration);
    // each period's length: its duration, else up to the next start, else to the end
    let starts: Vec<f64> = periods
        .iter()
        .map(|p| p.attribute("start").and_then(parse_duration).unwrap_or(0.0))
        .collect();
    let mut video: Option<Track> = None;
    let mut audio: Option<Track> = None;
    for (i, period) in periods.iter().enumerate() {
        let duration = period
            .attribute("duration")
            .and_then(parse_duration)
            .or_else(|| starts.get(i + 1).map(|n| n - starts[i]))
            .or_else(|| total.map(|t| t - starts[i]))
            .unwrap_or(0.0);
        let mut best_video: Option<(u64, Node, Node)> = None;
        let mut best_audio: Option<(u64, Node, Node)> = None;
        for set in children(*period, "AdaptationSet") {
            for rep in children(set, "Representation") {
                let bw: u64 = rep
                    .attribute("bandwidth")
                    .and_then(|b| b.parse().ok())
                    .unwrap_or(0);
                let mime = mime_of(rep, set);
                let slot = if mime.starts_with("video/") {
                    &mut best_video
                } else if mime.starts_with("audio/") {
                    &mut best_audio
                } else {
                    continue;
                };
                if slot.as_ref().is_none_or(|(b, _, _)| bw > *b) {
                    *slot = Some((bw, set, rep));
                }
            }
        }
        for (name, pick, acc) in [
            ("video", best_video, &mut video),
            ("audio", best_audio, &mut audio),
        ] {
            let Some((bw, set, rep)) = pick else { continue };
            let ext = match (name, mime_of(rep, set).contains("webm")) {
                (_, true) => "webm",
                ("video", false) => "mp4",
                _ => "m4a",
            };
            let (init, mut segments) = segments_for(rep, set, bw, duration, manifest)?;
            let t = acc.get_or_insert_with(|| Track {
                name,
                ext,
                inits: vec![],
                segments: vec![],
            });
            if let Some(init) = init {
                let idx = match t
                    .inits
                    .iter()
                    .position(|x| x.url == init.url && x.range == init.range)
                {
                    Some(i) => i,
                    None => {
                        t.inits.push(init);
                        t.inits.len() - 1
                    }
                };
                for s in &mut segments {
                    s.init = Some(idx);
                }
            }
            t.segments.extend(segments);
        }
    }
    let tracks: Vec<Track> = [video, audio].into_iter().flatten().collect();
    if tracks.is_empty() {
        bail!("no audio or video representation found");
    }
    Ok(tracks)
}

fn seg(url: Url, range: Option<(u64, u64)>, seq: u64) -> Segment {
    Segment {
        url,
        range,
        key: None,
        seq,
        init: None,
    }
}

fn parse_range(r: &str) -> Option<(u64, u64)> {
    let (a, b) = r.split_once('-')?;
    let (a, b): (u64, u64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    Some((a, b - a + 1))
}

fn segments_for(
    rep: Node,
    set: Node,
    bw: u64,
    duration: f64,
    manifest: &Url,
) -> Result<(Option<Segment>, Vec<Segment>)> {
    let base = base_for(rep, manifest)?;
    let id = rep.attribute("id").unwrap_or("");

    // SegmentTemplate: representation overrides adaptation set
    let templates: Vec<Node> = [child(rep, "SegmentTemplate"), child(set, "SegmentTemplate")]
        .into_iter()
        .flatten()
        .collect();
    if !templates.is_empty() {
        let media = attr_chain(&templates, "media").context("SegmentTemplate without media")?;
        let timescale: u64 = attr_chain(&templates, "timescale")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        let start: u64 = attr_chain(&templates, "startNumber")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        let init = attr_chain(&templates, "initialization")
            .map(|i| base.join(&fill(i, id, bw, 0, 0)))
            .transpose()?
            .map(|u| seg(u, None, 0));
        let mut segs = vec![];
        if let Some(tl) = templates.iter().find_map(|t| child(*t, "SegmentTimeline")) {
            let mut number = start;
            let pto: u64 = attr_chain(&templates, "presentationTimeOffset")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let end_time = pto + (duration * timescale as f64) as u64;
            let mut time = pto;
            let ss: Vec<Node> = children(tl, "S").collect();
            for (i, s) in ss.iter().enumerate() {
                if let Some(t) = s.attribute("t").and_then(|v| v.parse().ok()) {
                    time = t;
                }
                let d: u64 = s
                    .attribute("d")
                    .and_then(|v| v.parse().ok())
                    .context("S without d")?;
                let r: i64 = s.attribute("r").and_then(|v| v.parse().ok()).unwrap_or(0);
                let repeats = if r < 0 {
                    // until the next S@t or the end of the period
                    let until = ss
                        .get(i + 1)
                        .and_then(|n| n.attribute("t"))
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(end_time);
                    until
                        .saturating_sub(time)
                        .div_ceil(d.max(1))
                        .saturating_sub(1)
                } else {
                    r as u64
                };
                for _ in 0..=repeats {
                    segs.push(seg(
                        base.join(&fill(media, id, bw, number, time))?,
                        None,
                        number,
                    ));
                    time += d;
                    number += 1;
                }
            }
        } else {
            let d: u64 = attr_chain(&templates, "duration")
                .and_then(|v| v.parse().ok())
                .context("SegmentTemplate needs duration or SegmentTimeline")?;
            if duration <= 0.0 {
                bail!("MPD duration unknown; cannot count segments");
            }
            let pto: u64 = attr_chain(&templates, "presentationTimeOffset")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let count = ((duration * timescale as f64) / d as f64).ceil() as u64;
            for n in start..start + count {
                segs.push(seg(
                    base.join(&fill(media, id, bw, n, pto + (n - start) * d))?,
                    None,
                    n,
                ));
            }
        }
        return Ok((init, segs));
    }

    // SegmentList
    if let Some(list) = child(rep, "SegmentList").or(child(set, "SegmentList")) {
        let init = child(list, "Initialization")
            .map(|i| -> Result<Segment> {
                let u = i
                    .attribute("sourceURL")
                    .map(|s| base.join(s))
                    .transpose()?
                    .unwrap_or(base.clone());
                Ok(seg(u, i.attribute("range").and_then(parse_range), 0))
            })
            .transpose()?;
        let mut segs = vec![];
        for (n, s) in children(list, "SegmentURL").enumerate() {
            let u = s
                .attribute("media")
                .map(|m| base.join(m))
                .transpose()?
                .unwrap_or(base.clone());
            segs.push(seg(
                u,
                s.attribute("mediaRange").and_then(parse_range),
                n as u64,
            ));
        }
        return Ok((init, segs));
    }

    // SegmentBase / plain BaseURL: the representation is one file
    Ok((None, vec![seg(base, None, 0)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("PT1H2M3.5S"), Some(3723.5));
        assert_eq!(parse_duration("PT0.5S"), Some(0.5));
        assert_eq!(parse_duration("P1DT1S"), Some(86401.0));
    }

    #[test]
    fn templates() {
        assert_eq!(
            fill("seg-$RepresentationID$-$Number%05d$.m4s", "v1", 0, 42, 0),
            "seg-v1-00042.m4s"
        );
        assert_eq!(
            fill("$Time$_$Bandwidth$.m4s$$", "x", 800, 0, 9000),
            "9000_800.m4s$"
        );
    }

    const MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
 <BaseURL>media/</BaseURL>
 <Period>
  <AdaptationSet mimeType="video/mp4">
   <SegmentTemplate timescale="1000" duration="4000" startNumber="1" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/$Number$.m4s"/>
   <Representation id="v360" bandwidth="500000"/>
   <Representation id="v720" bandwidth="2000000"/>
  </AdaptationSet>
  <AdaptationSet contentType="audio" mimeType="audio/mp4">
   <Representation id="a1" bandwidth="128000">
    <SegmentTemplate timescale="48000" initialization="a/init.mp4" media="a/$Time$.m4s">
     <SegmentTimeline><S t="0" d="96000" r="2"/><S d="48000"/></SegmentTimeline>
    </SegmentTemplate>
   </Representation>
  </AdaptationSet>
 </Period>
</MPD>"#;

    #[test]
    fn picks_best_and_expands_segments() {
        let base = Url::parse("https://x.com/v/manifest.mpd").unwrap();
        let t = parse(MPD, &base).unwrap();
        assert_eq!(t.len(), 2);
        let v = &t[0];
        assert_eq!(
            v.inits[0].url.as_str(),
            "https://x.com/v/media/v720/init.mp4"
        );
        assert_eq!(v.segments.len(), 3, "10 s / 4 s = 3 segments");
        assert_eq!(
            v.segments[2].url.as_str(),
            "https://x.com/v/media/v720/3.m4s"
        );
        let a = &t[1];
        assert_eq!(a.ext, "m4a");
        let times: Vec<_> = a
            .segments
            .iter()
            .map(|s| s.url.path().rsplit('/').next().unwrap().to_string())
            .collect();
        assert_eq!(times, ["0.m4s", "96000.m4s", "192000.m4s", "288000.m4s"]);
    }

    #[test]
    fn multi_period_and_pto() {
        let m = r#"<MPD type="static" mediaPresentationDuration="PT12S">
 <Period id="p1" start="PT0S"><AdaptationSet mimeType="video/mp4">
   <SegmentTemplate timescale="10" duration="20" presentationTimeOffset="1000" initialization="p1/init.mp4" media="p1/$Time$.m4s"/>
   <Representation id="v" bandwidth="1"/></AdaptationSet></Period>
 <Period id="p2" start="PT8S"><AdaptationSet mimeType="video/mp4">
   <SegmentTemplate timescale="1" duration="2" initialization="p2/init.mp4" media="p2/$Number$.m4s"/>
   <Representation id="v" bandwidth="1"/></AdaptationSet></Period>
</MPD>"#;
        let t = parse(m, &Url::parse("https://x.com/a.mpd").unwrap()).unwrap();
        let v = &t[0];
        assert_eq!(v.inits.len(), 2);
        let names: Vec<_> = v
            .segments
            .iter()
            .map(|s| s.url.path().trim_start_matches('/').to_string())
            .collect();
        assert_eq!(
            names,
            [
                "p1/1000.m4s",
                "p1/1020.m4s",
                "p1/1040.m4s",
                "p1/1060.m4s",
                "p2/1.m4s",
                "p2/2.m4s"
            ]
        );
        assert_eq!(v.segments[0].init, Some(0));
        assert_eq!(v.segments[5].init, Some(1));
    }

    #[test]
    fn drm_is_refused() {
        let m = MPD.replace(
            "<Period>",
            "<Period><ContentProtection schemeIdUri=\"urn:uuid:edef8ba9\"/>",
        );
        assert!(parse(&m, &Url::parse("https://x.com/a.mpd").unwrap()).is_err());
    }
}
