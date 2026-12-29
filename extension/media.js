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
