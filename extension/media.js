// Pure helpers for recognising media in network responses.
// No browser APIs here, so this file is unit-tested with plain Node.

export const MANIFEST_TYPES = {
  "application/vnd.apple.mpegurl": "HLS",
  "application/x-mpegurl": "HLS",
  "audio/mpegurl": "HLS",
  "audio/x-mpegurl": "HLS",
  "application/octet-stream-m3u8": "HLS",
  "application/dash+xml": "DASH",
  "application/f4m+xml": "HDS",
};

const MEDIA_EXT = /\.(mp4|m4v|m4a|webm|mkv|mov|flv|mp3|aac|ogg|oga|ogv|opus|wav|flac|ts)$/i;
const MANIFEST_EXT = { m3u8: "HLS", mpd: "DASH", f4m: "HDS" };
// segments of a stream are noise; the manifest is what matters
const SEGMENT_HINT = /(\.m4s|\.ts|\/seg(ment)?[-_]?\d+|\/chunk[-_]?\d+|\/frag(ment)?[-_]?\d+)(\?|$)/i;

// googlevideo query parameters that change per request
const YT_VOLATILE = ["range", "rn", "rbuf", "ump", "srfvp", "cpn", "alr", "pot", "sq", "playback_cookie"];

export function header(headers, name) {
  const h = (headers || []).find((x) => x.name.toLowerCase() === name);
  return h ? h.value : null;
}

/** total size from Content-Range (206) or Content-Length (200) */
export function totalSize(status, headers) {
  const cr = header(headers, "content-range");
  if (cr) {
    const m = /\/(\d+)\s*$/.exec(cr);
    if (m) return Number(m[1]);
  }
  const cl = header(headers, "content-length");
  return cl ? Number(cl) : 0;
}

export function isYouTubeStream(u) {
  return /(^|\.)googlevideo\.com$/i.test(u.hostname) && u.pathname.startsWith("/videoplayback");
}

/** Describe one googlevideo request; key groups all requests of one itag. */
export function youtubeInfo(url, method) {
  const u = new URL(url);
  const p = u.searchParams;
  const mime = decodeURIComponent(p.get("mime") || "");
  const itag = p.get("itag");
  const clen = Number(p.get("clen") || 0);
  const sabr = method === "POST" || p.has("sabr") || p.get("ump") === "1";
  for (const k of YT_VOLATILE) p.delete(k);
  return {
    kind: "YouTube",
    key: `yt:${p.get("id") || ""}:${itag || (sabr ? "sabr" : "?")}`,
    itag,
    mime: mime || (sabr ? "application/vnd.yt-ump" : ""),
    size: clen,
    sabr,
    // without itag the stream is negotiated by the player (SABR): not a file URL
    url: sabr && !itag ? null : u.toString(),
  };
}

/**
 * Classify a finished response. Returns null for anything that is not
 * worth listing.
 * details: { url, method, statusCode, responseHeaders, type }
 */
export function classify(details, minSize = 512 * 1024) {
  let u;
  try {
    u = new URL(details.url);
  } catch {
    return null;
  }
  if (!/^https?:$/.test(u.protocol)) return null;

  if (isYouTubeStream(u)) return youtubeInfo(details.url, details.method);

  const ct = (header(details.responseHeaders, "content-type") || "").split(";")[0].trim().toLowerCase();
  const size = totalSize(details.statusCode, details.responseHeaders);
  const ext = (u.pathname.split(".").pop() || "").toLowerCase();

  const manifest = MANIFEST_TYPES[ct] || MANIFEST_EXT[ext];
  if (manifest) {
    return { kind: manifest, key: `${manifest}:${u.origin}${u.pathname}`, mime: ct, size, url: details.url, headers: details.headers };
  }
  const isMedia = ct.startsWith("video/") || ct.startsWith("audio/") || (ct === "application/octet-stream" && MEDIA_EXT.test(u.pathname));
  if (!isMedia || ct === "video/mp2t" || SEGMENT_HINT.test(u.pathname)) return null;
  if (size && size < minSize) return null;
  return { kind: ct.startsWith("audio/") ? "Audio" : "Video", key: `m:${u.origin}${u.pathname}`, mime: ct, size, url: details.url, headers: details.headers };
}

/** Pick formats out of YouTube's ytInitialPlayerResponse (page data). */
export function formatsFromPlayerResponse(pr) {
  const sd = pr && pr.streamingData;
  if (!sd) return { title: pr?.videoDetails?.title || "", formats: [], sabrOnly: false, playable: pr?.playabilityStatus?.status };
  const all = [...(sd.formats || []), ...(sd.adaptiveFormats || [])];
  const formats = all.map((f) => ({
    itag: f.itag,
    mime: f.mimeType,
    quality: f.qualityLabel || (f.audioQuality || "").replace("AUDIO_QUALITY_", "audio ").toLowerCase(),
    size: Number(f.contentLength || 0),
    direct: Boolean(f.url),
    ciphered: Boolean(f.signatureCipher || f.cipher),
  }));
  return {
    title: pr.videoDetails?.title || "",
    formats,
    sabrOnly: Boolean(sd.serverAbrStreamingUrl) && !formats.some((f) => f.direct),
    hls: Boolean(sd.hlsManifestUrl),
    dash: Boolean(sd.dashManifestUrl),
    playable: pr.playabilityStatus?.status,
  };
}

export function humanSize(n) {
  if (!n) return "";
  const u = ["B", "KB", "MB", "GB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) {
    n /= 1024;
    i++;
  }
  return `${n.toFixed(i ? 1 : 0)} ${u[i]}`;
}

/** Request headers worth replaying: Origin, Referer, Authorization, site X-* headers. */
export function replayable(requestHeaders) {
  return (requestHeaders || [])
    .filter((h) => /^(origin|referer|authorization|x-[a-z0-9-]+)$/i.test(h.name) && h.value !== undefined)
    .map((h) => [h.name, h.value]);
}

/** File extension to show for a sniffed item. */
export function extOf(item) {
  try {
    const m = new URL(item.url).pathname.toLowerCase().match(/\.([a-z0-9]{2,5})$/);
    if (m) return m[1];
  } catch {}
  const mime = (item.mime || "").toLowerCase();
  if (mime.includes("mpegurl")) return "m3u8";
  if (mime.includes("dash")) return "mpd";
  if (mime.includes("webm")) return "webm";
  if (mime.includes("audio/mp4")) return "m4a";
  if (mime.includes("mpeg") && mime.startsWith("audio")) return "mp3";
  if (mime.startsWith("video/")) return "mp4";
  return "";
}

const attrs = (line) => {
  const out = {};
  for (const m of line.matchAll(/([A-Z0-9-]+)=("[^"]*"|[^,]*)/g)) out[m[1]] = m[2].replace(/^"|"$/g, "");
  return out;
};

/**
 * Estimate a HLS stream's size. `fetchText(url)` returns the body or throws;
 * `headSize(url)` returns a segment's byte size or 0.
 * -> { size, exact, duration, height } (size 0 when unknown)
 */
export async function hlsEstimate(text, url, fetchText, headSize = async () => 0) {
  let bandwidth = 0, height = 0, mediaUrl = url, media = text;
  if (/#EXT-X-STREAM-INF/.test(text)) {
    const lines = text.split(/\r?\n/);
    let best = null;
    for (let i = 0; i < lines.length; i++) {
      if (!lines[i].startsWith("#EXT-X-STREAM-INF")) continue;
      const a = attrs(lines[i].slice(lines[i].indexOf(":") + 1));
      const uri = (lines.slice(i + 1).find((l) => l.trim() && !l.startsWith("#")) || "").trim();
      const bw = Number(a.BANDWIDTH || a["AVERAGE-BANDWIDTH"] || 0);
      if (uri && (!best || bw > best.bw)) best = { bw, avg: Number(a["AVERAGE-BANDWIDTH"] || 0), uri, h: Number((a.RESOLUTION || "x0").split("x")[1]) };
    }
    if (!best) return { size: 0, exact: false, duration: 0, height: 0 };
    bandwidth = best.avg || best.bw;
    height = best.h;
    mediaUrl = new URL(best.uri, url).href;
    media = await fetchText(mediaUrl);
  }
  let duration = 0, ranged = 0, segs = 0, allRanged = true, firstSeg = "", firstDur = 0;
  const lines = media.split(/\r?\n/);
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i];
    if (l.startsWith("#EXTINF:")) {
      const d = parseFloat(l.slice(8));
      duration += d;
      segs++;
      const next = lines.slice(i + 1).find((x) => x.trim() && (!x.startsWith("#") || x.startsWith("#EXT-X-BYTERANGE")));
      if (next && next.startsWith("#EXT-X-BYTERANGE:")) ranged += Number(next.slice(17).split("@")[0]);
      else allRanged = false;
      if (!firstSeg) {
        const uri = lines.slice(i + 1).find((x) => x.trim() && !x.startsWith("#"));
        if (uri) { firstSeg = new URL(uri.trim(), mediaUrl).href; firstDur = d; }
      }
    }
  }
  if (segs && allRanged && ranged) return { size: ranged, exact: true, duration, height };
  if (bandwidth && duration) return { size: Math.round((bandwidth * duration) / 8), exact: false, duration, height };
  if (firstSeg && firstDur > 0) {
    const s = await headSize(firstSeg).catch(() => 0);
    if (s) return { size: Math.round((s * duration) / firstDur), exact: false, duration, height };
  }
  return { size: 0, exact: false, duration, height };
}

const isoDuration = (s) => {
  const m = /P(?:(\d+)D)?T?(?:(\d+)H)?(?:(\d+)M)?(?:([\d.]+)S)?/.exec(s || "");
  return m ? (+m[1] || 0) * 86400 + (+m[2] || 0) * 3600 + (+m[3] || 0) * 60 + (+m[4] || 0) : 0;
};

/** Estimate a DASH manifest: best video + best audio bandwidth x duration. */
export function dashEstimate(xml) {
  const duration = isoDuration((/mediaPresentationDuration="([^"]+)"/.exec(xml) || [])[1]);
  let video = 0, audio = 0, height = 0;
  for (const set of xml.split(/<AdaptationSet/).slice(1)) {
    const head = set.slice(0, set.indexOf(">"));
    for (const rep of set.split(/<Representation/).slice(1)) {
      const r = rep.slice(0, rep.indexOf(">"));
      const mime = (/mimeType="([^"]+)"/.exec(r) || /mimeType="([^"]+)"/.exec(head) || [])[1] || "";
      const bw = Number((/bandwidth="(\d+)"/.exec(r) || [])[1] || 0);
      if (mime.startsWith("video")) {
        if (bw > video) { video = bw; height = Number((/height="(\d+)"/.exec(r) || [])[1] || 0); }
      } else if (mime.startsWith("audio")) audio = Math.max(audio, bw);
    }
  }
  const bw = video + audio;
  return { size: bw && duration ? Math.round((bw * duration) / 8) : 0, exact: false, duration, height };
}

export function clock(sec) {
  if (!sec) return "";
  sec = Math.round(sec);
  const h = Math.floor(sec / 3600), m = Math.floor((sec % 3600) / 60), s = sec % 60;
  const p = (n) => String(n).padStart(2, "0");
  return h ? `${h}:${p(m)}:${p(s)}` : `${m}:${p(s)}`;
}
