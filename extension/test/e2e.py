"""End-to-end check in a real Chromium with the extension loaded.

1. takeover: clicking a download link on a local page must end up as a file
   written by `dl` through the native host
2. sniffing: open a YouTube watch page, play it, and report what the
   extension captured and what the page's player data offers

usage: python3 e2e.py <dir with dl + dl-nmhost> [youtube_url]
"""
import hashlib, http.server, json, os, shutil, subprocess, sys, tempfile, threading, time
from pathlib import Path
from playwright.sync_api import sync_playwright

EXT = Path(__file__).resolve().parent.parent
BIN = Path(sys.argv[1]).resolve()
YT = sys.argv[2] if len(sys.argv) > 2 else "https://www.youtube.com/watch?v=jNQXAC9IVRw"
HOME = Path.home()
DL_DIR = HOME / "Downloads"

def serve(root: Path):
    class H(http.server.SimpleHTTPRequestHandler):
        def __init__(s, *a, **k): super().__init__(*a, directory=str(root), **k)
        def log_message(s, *a): pass
        def _fake(s, ctype, n):
            s.send_response(200); s.send_header("Content-Type", ctype); s.send_header("Content-Length", str(n))
            s.send_header("Access-Control-Allow-Origin", "*"); s.end_headers(); s.wfile.write(b"\0" * n)
        def do_POST(s):
            s.rfile.read(int(s.headers.get("Content-Length") or 0))
            s._fake("application/vnd.yt-ump", 2048)
        def do_GET(s):
            if s.path.startswith("/videoplayback"):
                return s._fake("video/mp4" if "itag=137" in s.path else "audio/webm", 100000)
            if s.path.endswith(".m3u8"):
                return s._fake("application/vnd.apple.mpegurl", 200)
            return super().do_GET()
        def guess_type(s, path):
            return "video/mp4" if str(path).endswith(".mp4") else super().guess_type(path)
        def end_headers(s):
            if s.path.endswith(".zip"):
                s.send_header("Content-Disposition", 'attachment; filename="payload.zip"')
            super().end_headers()
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{srv.server_address[1]}"

def main():
    report = {}
    out = subprocess.run([str(BIN / "dl-nmhost"), "install"], capture_output=True, text=True)
    report["host_install"] = out.stdout.strip().splitlines()[0] if out.returncode == 0 else out.stderr
    udd = Path(tempfile.mkdtemp())
    (udd / "NativeMessagingHosts").mkdir()
    shutil.copy(HOME / ".config/chromium/NativeMessagingHosts/com.neolee.dl.json", udd / "NativeMessagingHosts")

    site = Path(tempfile.mkdtemp())
    data = os.urandom(3 * 1024 * 1024)
    (site / "payload.zip").write_bytes(data)
    (site / "index.html").write_text('<a id="z" href="/payload.zip" download>zip</a>')
    movie = os.urandom(2 * 1024 * 1024)
    (site / "movie.mp4").write_bytes(movie)
    G = "http://rr1---sn-mock.googlevideo.com/videoplayback?id=abc"
    (site / "media.html").write_text(f"""<video src="/movie.mp4" muted autoplay preload="auto"></video>
<script>
fetch("{G}&itag=137&mime=video%2Fmp4&clen=5000000&range=0-99999&rn=1");
fetch("{G}&itag=137&mime=video%2Fmp4&clen=5000000&range=100000-199999&rn=2");
fetch("{G}&itag=251&mime=audio%2Fwebm&clen=900000&range=0-9999&rn=3");
fetch("{G}&ump=1&sabr=1&rn=4", {{method: "POST", body: "x"}});
fetch("/live/master.m3u8");
</script>""")
    base = serve(site)
    port = base.rsplit(":", 1)[1]
    DL_DIR.mkdir(exist_ok=True)
    for f in DL_DIR.glob("payload*.zip"): f.unlink()

    proxy = None
    env_proxy = os.environ.get("HTTPS_PROXY") or os.environ.get("https_proxy")
    if env_proxy:  # sandbox egress proxy (credentials never printed)
        from urllib.parse import urlparse
        u = urlparse(env_proxy)
        proxy = {"server": f"{u.scheme}://{u.hostname}:{u.port}", "username": u.username or "", "password": u.password or "",
                 "bypass": "127.0.0.1,localhost,rr1---sn-mock.googlevideo.com"}
    with sync_playwright() as p:
        ctx = p.chromium.launch_persistent_context(
            str(udd), channel="chromium", headless=True, accept_downloads=True, proxy=proxy,
            env={**os.environ, "NO_PROXY": "127.0.0.1,localhost", "no_proxy": "127.0.0.1,localhost"},
            args=[f"--disable-extensions-except={EXT}", f"--load-extension={EXT}", "--autoplay-policy=no-user-gesture-required",
                  f"--host-resolver-rules=MAP rr1---sn-mock.googlevideo.com 127.0.0.1:{port}"] + (["--disable-http2"] if proxy else []),
        )
        sw = ctx.service_workers[0] if ctx.service_workers else ctx.wait_for_event("serviceworker", timeout=15000)
        report["extension_id"] = sw.url.split("/")[2]
        report["host_ping"] = sw.evaluate("""() => new Promise(r => chrome.runtime.sendNativeMessage('com.neolee.dl', {action:'ping'}, x => r(x || chrome.runtime.lastError?.message)))""")

        # ---- 1. takeover
        page = ctx.new_page()
        page.goto(base + "/")
        page.click("#z")
        got = None
        for _ in range(60):
            files = [f for f in DL_DIR.glob("payload*.zip") if not f.name.endswith((".dlpart", ".dlstate"))]
            if files and files[0].stat().st_size == len(data):
                got = files[0]; break
            time.sleep(0.25)
        report["takeover"] = {
            "file": str(got) if got else None,
            "sha_match": bool(got) and hashlib.sha256(got.read_bytes()).hexdigest() == hashlib.sha256(data).hexdigest(),
        }

        # ---- 2. sniffing on a controlled page (mp4, HLS, googlevideo GET + SABR POST)
        mp = ctx.new_page()
        mp.goto(base + "/media.html")
        time.sleep(3)
        tid = sw.evaluate("async () => (await chrome.tabs.query({url: '*://127.0.0.1/media.html'}))[0]?.id")
        items = sw.evaluate(f"async () => (await chrome.storage.session.get('tab:{tid}'))['tab:{tid}'] || []")
        badge = sw.evaluate(f"async () => chrome.action.getBadgeText({{tabId: {tid}}})")
        mp4 = next((i for i in items if i["kind"] == "Video"), None)
        for f in DL_DIR.glob("movie*.mp4"): f.unlink()
        sent = sw.evaluate("""async (u) => new Promise(r => chrome.runtime.sendNativeMessage('com.neolee.dl',
                 {action: 'download', url: u, filename: 'movie.mp4'}, r))""", mp4["url"]) if mp4 else None
        got_movie = None
        for _ in range(40):
            f = DL_DIR / "movie.mp4"
            if f.exists() and f.stat().st_size == len(movie):
                got_movie = f; break
            time.sleep(0.25)
        report["sniff_mock"] = {
            "badge": badge,
            "items": [{k: v for k, v in i.items() if k in ("kind", "itag", "mime", "size", "sabr", "hits")} | {"url": (i.get("url") or "")[:90]} for i in items],
            "download_from_list": {"host_reply": sent, "file_ok": bool(got_movie) and got_movie.read_bytes() == movie},
        }

        # ---- 3. YouTube sniffing (live site)
        try:
            report["youtube"] = youtube(ctx, sw)
        except Exception as e:
            report["youtube"] = {"error": str(e)[:300]}
        ctx.close()
    print(json.dumps(report, indent=2, ensure_ascii=False))

def youtube(ctx, sw):
        yt = ctx.new_page()
        reqs = []
        yt.on("request", lambda r: "googlevideo.com/videoplayback" in r.url and reqs.append((r.method, r.url[:160])))
        yt.goto(YT, wait_until="domcontentloaded", timeout=45000)
        time.sleep(4)
        for label in ["Accept all", "Reject all", "全部接受"]:
            b = yt.get_by_role("button", name=label)
            if b.count():
                b.first.click(); time.sleep(3); break
        try:
            yt.evaluate("() => { const v = document.querySelector('video'); if (v) { v.muted = true; v.play(); } }")
        except Exception:
            pass
        time.sleep(15)
        yt.screenshot(path="/tmp/yt.png")
        tab_id = sw.evaluate("async () => (await chrome.tabs.query({url: '*://*.youtube.com/*'}))[0]?.id")
        sniffed = sw.evaluate(f"async () => (await chrome.storage.session.get('tab:{tab_id}'))['tab:{tab_id}'] || []")
        pr = yt.evaluate("""() => {
            const pr = window.ytInitialPlayerResponse || (document.querySelector('#movie_player')?.getPlayerResponse?.());
            if (!pr) return null;
            const sd = pr.streamingData || {};
            const f = [...(sd.formats||[]), ...(sd.adaptiveFormats||[])];
            return { status: pr.playabilityStatus?.status, reason: pr.playabilityStatus?.reason, title: pr.videoDetails?.title,
                     formats: f.length, direct: f.filter(x => x.url).length, ciphered: f.filter(x => x.signatureCipher || x.cipher).length,
                     sabr: !!sd.serverAbrStreamingUrl, hls: !!sd.hlsManifestUrl };
        }""")
        video_time = yt.evaluate("() => document.querySelector('video')?.currentTime ?? null")
        blocked = "unusual traffic" in yt.content() or "/sorry/" in yt.url
        return {
            "blocked_by_google": blocked,
            "page_title": yt.title(),
            "video_currentTime": video_time,
            "player_response": pr,
            "googlevideo_requests": {"total": len(reqs), "POST": sum(1 for m, _ in reqs if m == "POST"), "GET": sum(1 for m, _ in reqs if m == "GET"), "sample": reqs[:3]},
            "sniffed": [{k: v for k, v in s.items() if k in ("kind", "itag", "mime", "size", "sabr", "hits")} | {"has_url": bool(s.get("url"))} for s in sniffed],
        }

main()
