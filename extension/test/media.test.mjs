import { test } from "node:test";
import assert from "node:assert/strict";
import { classify, youtubeInfo, formatsFromPlayerResponse, totalSize } from "../media.js";

const H = (o) => Object.entries(o).map(([name, value]) => ({ name, value }));

test("mp4 file is listed with its full size", () => {
  const r = classify({ url: "https://cdn.x.com/v/movie.mp4", statusCode: 206, responseHeaders: H({ "Content-Type": "video/mp4", "Content-Range": "bytes 0-1/90000000" }) });
  assert.equal(r.kind, "Video");
  assert.equal(r.size, 90000000);
});

test("HLS manifest by type and by extension", () => {
  assert.equal(classify({ url: "https://x.com/a/master.m3u8?t=1", statusCode: 200, responseHeaders: H({ "content-type": "text/plain" }) }).kind, "HLS");
  assert.equal(classify({ url: "https://x.com/play", statusCode: 200, responseHeaders: H({ "content-type": "application/vnd.apple.mpegURL".toLowerCase() }) }).kind, "HLS");
  assert.equal(classify({ url: "https://x.com/m.mpd", statusCode: 200, responseHeaders: [] }).kind, "DASH");
});

test("segments and small files are ignored", () => {
  assert.equal(classify({ url: "https://x.com/seg-12.m4s", statusCode: 200, responseHeaders: H({ "content-type": "video/mp4", "content-length": "9000000" }) }), null);
  assert.equal(classify({ url: "https://x.com/s.ts", statusCode: 200, responseHeaders: H({ "content-type": "video/mp2t", "content-length": "9000000" }) }), null);
  assert.equal(classify({ url: "https://x.com/beep.mp3", statusCode: 200, responseHeaders: H({ "content-type": "audio/mpeg", "content-length": "1000" }) }), null);
});

test("googlevideo GET is grouped by itag and loses volatile params", () => {
  const u = "https://rr1---sn-x.googlevideo.com/videoplayback?id=abc&itag=137&mime=video%2Fmp4&clen=5000000&range=0-1000&rn=3&rbuf=0";
  const a = youtubeInfo(u, "GET");
  const b = youtubeInfo(u.replace("range=0-1000", "range=1001-2000").replace("rn=3", "rn=4"), "GET");
  assert.equal(a.key, b.key);
  assert.equal(a.size, 5000000);
  assert.equal(a.sabr, false);
  assert.ok(!a.url.includes("range=") && !a.url.includes("rn="));
});

test("googlevideo SABR POST is marked and has no file URL", () => {
  const r = youtubeInfo("https://rr1---sn-x.googlevideo.com/videoplayback?id=abc&ump=1&sabr=1", "POST");
  assert.equal(r.sabr, true);
  assert.equal(r.url, null);
});

test("player response summary", () => {
  const s = formatsFromPlayerResponse({
    videoDetails: { title: "T" },
    playabilityStatus: { status: "OK" },
    streamingData: { serverAbrStreamingUrl: "https://x", adaptiveFormats: [{ itag: 137, mimeType: "video/mp4", signatureCipher: "s=..." }] },
  });
  assert.equal(s.formats[0].ciphered, true);
  assert.equal(s.sabrOnly, true);
});

test("totalSize falls back to content-length", () => {
  assert.equal(totalSize(200, H({ "content-length": "42" })), 42);
});

test("player headers are captured for replay, cookies are not", async () => {
  const { replayable, classify } = await import("../media.js");
  const h = replayable([
    { name: "Origin", value: "https://site" },
    { name: "Referer", value: "https://site/watch" },
    { name: "Cookie", value: "a=1" },
    { name: "X-Play-Token", value: "t" },
    { name: "User-Agent", value: "UA" },
  ]);
  assert.deepEqual(h, [["Origin", "https://site"], ["Referer", "https://site/watch"], ["X-Play-Token", "t"]]);
  const it = classify({ url: "https://cdn/x/index.m3u8", method: "GET", responseHeaders: [{ name: "content-type", value: "application/vnd.apple.mpegurl" }], headers: h });
  assert.deepEqual(it.headers, h);
});
