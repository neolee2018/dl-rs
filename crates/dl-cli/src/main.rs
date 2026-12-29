use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use dl_core::{DlError, DownloadOptions, Job};
use indicatif::{HumanBytes, ProgressBar, ProgressStyle};
use std::path::PathBuf;
use std::time::Duration;

/// dl - a lightweight multi-connection downloader
///
/// `dl <URL>` downloads in the foreground. The subcommands talk to the
/// background queue (`dl add` starts it when needed).
#[derive(Parser, Debug)]
#[command(
    version,
    about,
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Args {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// URL to download
    #[arg(required = true)]
    url: Option<String>,
    /// Output file (default: name from the server, in --dir)
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// Directory for the file when --output is not given
    #[arg(short, long, default_value = ".")]
    dir: PathBuf,
    /// Maximum parallel connections
    #[arg(short = 'c', long, default_value_t = 8)]
    connections: usize,
    /// Do not split ranges smaller than this (e.g. 512K, 2M)
    #[arg(long, default_value = "2M", value_parser = parse_size)]
    min_split: u64,
    /// Extra header, repeatable: -H "Cookie: a=b"
    #[arg(short = 'H', long = "header")]
    headers: Vec<String>,
    /// Referer header
    #[arg(long)]
    referer: Option<String>,
    /// User-Agent header
    #[arg(long)]
    user_agent: Option<String>,
    /// Speed limit, e.g. 500K or 5M (bytes per second)
    #[arg(long, value_parser = parse_size)]
    limit: Option<u64>,
    /// Proxy URL: http://host:port or socks5h://host:port
    #[arg(long)]
    proxy: Option<String>,
    /// Ignore HTTP(S)_PROXY and system proxy settings
    #[arg(long)]
    no_proxy: bool,
    /// Verify the finished file against this SHA-256
    #[arg(long)]
    sha256: Option<String>,
    /// Consecutive failures per connection before giving up
    #[arg(long, default_value_t = 10)]
    retries: u32,
    /// Seconds without data before a connection is restarted
    #[arg(long, default_value_t = 30)]
    read_timeout: u64,
    /// What the URL is: auto (guess from .m3u8 / .mpd), file, hls, dash,
    /// or page (a web page: find the video it plays)
    #[arg(long, default_value = "auto")]
    kind: String,
    /// Hide the progress bar
    #[arg(short, long)]
    quiet: bool,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run the background download queue (normally started automatically)
    Daemon {
        /// Downloads running at the same time
        #[arg(long, default_value_t = 3)]
        max: usize,
        /// Default download directory (default: ~/Downloads)
        #[arg(short, long)]
        dir: Option<PathBuf>,
        /// Connections per download
        #[arg(short = 'c', long, default_value_t = 8)]
        connections: usize,
        /// Ignore HTTP(S)_PROXY and system proxy settings
        #[arg(long)]
        no_proxy: bool,
    },
    /// Add a URL to the background queue
    Add {
        url: String,
        /// File name (default: from the server)
        #[arg(short, long)]
        output: Option<String>,
        /// Target directory (default: the daemon's)
        #[arg(short, long)]
        dir: Option<PathBuf>,
        #[arg(short = 'c', long)]
        connections: Option<usize>,
        #[arg(short = 'H', long = "header")]
        headers: Vec<String>,
        #[arg(long)]
        referer: Option<String>,
        #[arg(long)]
        user_agent: Option<String>,
        /// auto, file, hls, dash or page
        #[arg(long, default_value = "auto")]
        kind: String,
    },
    /// Show or change queue settings (download folder, parallel downloads,
    /// connections per download)
    Config {
        /// Default download folder, e.g. D:\Downloads
        #[arg(long)]
        dir: Option<String>,
        /// Downloads running at the same time (1-16)
        #[arg(long)]
        max_active: Option<usize>,
        /// Connections per download (1-32)
        #[arg(long)]
        connections: Option<usize>,
    },
    /// Show the media a web page plays (uses yt-dlp when installed)
    Info {
        url: String,
        #[arg(short = 'H', long = "header")]
        headers: Vec<String>,
        /// Print the raw result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show the queue
    List {
        /// Refresh every second until Ctrl+C
        #[arg(short, long)]
        watch: bool,
    },
    /// Pause a download
    Pause { id: u64 },
    /// Resume a paused or failed download
    Resume { id: u64 },
    /// Remove a download from the queue
    Remove {
        id: u64,
        /// Also delete the file / partial file
        #[arg(long)]
        delete: bool,
    },
    /// Remove finished and failed entries
    Clear,
    /// Stop the daemon (running downloads resume next start)
    Stop,
}

fn parse_headers(hs: &[String]) -> Result<Vec<(String, String)>> {
    hs.iter()
        .map(|h| {
            let (k, v) = h
                .split_once(':')
                .with_context(|| format!("bad header (want 'Name: value'): {h}"))?;
            Ok((k.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

fn queue_call(req: dl_ipc::Request) -> Result<dl_ipc::Response> {
    let r = dl_ipc::call(&dl_ipc::state_dir(), &req)?;
    if !r.ok {
        bail!("{}", r.error.unwrap_or_default());
    }
    Ok(r)
}

fn print_list(tasks: &[dl_ipc::TaskInfo]) {
    if tasks.is_empty() {
        println!("queue is empty");
        return;
    }
    println!(
        "{:>4}  {:<8} {:>6}  {:>10}  {:>11}  FILE",
        "ID", "STATUS", "DONE", "SIZE", "SPEED"
    );
    for t in tasks {
        let pct = t
            .total
            .filter(|&x| x > 0)
            .map(|x| format!("{:.0}%", t.downloaded as f64 * 100.0 / x as f64))
            .unwrap_or_else(|| "-".into());
        let size = t
            .total
            .map(|x| HumanBytes(x).to_string())
            .unwrap_or_else(|| HumanBytes(t.downloaded).to_string());
        let speed = if t.speed > 0 {
            format!("{}/s", HumanBytes(t.speed))
        } else {
            String::new()
        };
        let name = t
            .file
            .as_deref()
            .map(|f| {
                std::path::Path::new(f)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .unwrap_or_else(|| t.url.clone());
        let status = format!("{:?}", t.status).to_lowercase();
        println!(
            "{:>4}  {:<8} {:>6}  {:>10}  {:>11}  {}",
            t.id, status, pct, size, speed, name
        );
        if let Some(e) = &t.error {
            println!("      error: {e}");
        }
    }
}

async fn run_cmd(cmd: Cmd) -> Result<()> {
    use dl_ipc::Request;
    match cmd {
        Cmd::Daemon {
            max,
            dir,
            connections,
            no_proxy,
        } => {
            let mut cfg = dl_daemon::Config::new(dl_ipc::state_dir());
            cfg.max_active = max.max(1);
            cfg.default_connections = connections.clamp(1, 32);
            cfg.system_proxy = !no_proxy;
            if let Some(d) = dir {
                cfg.default_dir = d;
            }
            dl_daemon::run(cfg).await
        }
        Cmd::Add {
            url,
            output,
            dir,
            connections,
            headers,
            referer,
            user_agent,
            kind,
        } => {
            let mut hs = parse_headers(&headers)?;
            if let Some(r) = referer {
                hs.push(("Referer".into(), r));
            }
            let dir = dir
                .map(|d| std::path::absolute(d).map(|p| p.to_string_lossy().into_owned()))
                .transpose()?;
            let task = dl_ipc::NewTask {
                url,
                headers: hs,
                user_agent,
                dir,
                filename: output,
                connections,
                kind: (kind != "auto").then_some(kind),
            };
            let exe = std::env::current_exe()?;
            let state = dl_ipc::state_dir();
            tokio::task::spawn_blocking(move || dl_ipc::ensure_daemon(&exe, &state)).await??;
            let r = queue_call(Request::Add { task })?;
            println!("queued as #{}", r.id.unwrap_or_default());
            Ok(())
        }
        Cmd::List { watch } => loop {
            let r = queue_call(Request::List)?;
            if watch {
                print!("\x1b[2J\x1b[H");
            }
            print_list(r.tasks.as_deref().unwrap_or_default());
            if !watch {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        },
        Cmd::Info { url, headers, json } => {
            let mut o = DownloadOptions::new(url);
            o.headers = parse_headers(&headers)?;
            let info = dl_core::extract::extract(&o).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
                return Ok(());
            }
            println!("title:     {}", info.title.as_deref().unwrap_or("-"));
            println!("parser:    {}", info.extractor);
            for (i, f) in info.choice().iter().enumerate() {
                println!(
                    "{}  {} {} {}",
                    if i == 0 { "download:" } else { "        +" },
                    f.kind,
                    f.id,
                    f.url
                );
            }
            println!("formats:");
            for f in &info.formats {
                let res = f.height.map(|h| format!("{h}p")).unwrap_or_default();
                let av = match (f.has_video(), f.has_audio()) {
                    (true, true) => "video+audio",
                    (true, false) => "video",
                    (false, true) => "audio",
                    _ => "",
                };
                let size = f
                    .filesize
                    .map(|s| HumanBytes(s).to_string())
                    .unwrap_or_default();
                println!(
                    "  {:<10} {:<5} {:<6} {:<12} {:>10}  {}",
                    f.id, f.kind, res, av, size, f.ext
                );
            }
            Ok(())
        }
        Cmd::Pause { id } => queue_call(Request::Pause { id }).map(|_| ()),
        Cmd::Resume { id } => queue_call(Request::Resume { id }).map(|_| ()),
        Cmd::Remove { id, delete } => queue_call(Request::Remove {
            id,
            delete_file: delete,
        })
        .map(|_| ()),
        Cmd::Clear => queue_call(Request::Clear).map(|_| ()),
        Cmd::Config {
            dir,
            max_active,
            connections,
        } => {
            let any = dir.is_some() || max_active.is_some() || connections.is_some();
            let set = any.then_some(dl_ipc::Settings {
                default_dir: dir,
                max_active,
                connections,
            });
            let r = queue_call(Request::Config { set })?;
            let s = r.settings.unwrap_or_default();
            println!("download folder:   {}", s.default_dir.unwrap_or_default());
            println!("parallel downloads: {}", s.max_active.unwrap_or_default());
            println!("connections:       {}", s.connections.unwrap_or_default());
            Ok(())
        }
        Cmd::Stop => queue_call(Request::Shutdown).map(|_| println!("daemon stopping")),
    }
}

fn parse_size(s: &str) -> std::result::Result<u64, String> {
    let s = s.trim();
    let (num, mult) = match s.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&s[..s.len() - 1], 1024u64),
        Some('M') => (&s[..s.len() - 1], 1024 * 1024),
        Some('G') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    let n: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("invalid size: {s}"))?;
    Ok((n * mult as f64) as u64)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("DL_LOG").unwrap_or_else(|_| {
                if std::env::args().nth(1).as_deref() == Some("daemon") {
                    "info".into()
                } else {
                    "warn".into()
                }
            }),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_timer(tracing_subscriber::fmt::time::uptime())
        .init();
    let a = Args::parse();
    if let Some(cmd) = a.cmd {
        return run_cmd(cmd).await;
    }
    let url = a.url.expect("clap enforces the URL");

    let mut opts = DownloadOptions::new(&url);
    opts.output = a.output;
    opts.dir = a.dir;
    opts.connections = a.connections.clamp(1, 32);
    opts.min_split = a.min_split.max(64 * 1024);
    opts.rate_limit = a.limit;
    opts.proxy = a.proxy;
    opts.system_proxy = !a.no_proxy;
    opts.sha256 = a.sha256;
    opts.max_retries = a.retries;
    opts.read_timeout = Duration::from_secs(a.read_timeout.max(1));
    if let Some(ua) = a.user_agent {
        opts.user_agent = ua;
    }
    opts.headers = parse_headers(&a.headers)?;
    if let Some(r) = a.referer {
        opts.headers.push(("Referer".into(), r));
    }

    let kind = (a.kind != "auto").then_some(a.kind.as_str());
    let dl = Job::new(opts, kind).context("creating downloader")?;
    let cancel = dl.cancel_handle();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\nstopping, saving progress...");
            cancel.cancel();
        }
    });

    let progress = dl.progress();
    let bar = if a.quiet {
        ProgressBar::hidden()
    } else {
        ProgressBar::new(0)
    };
    let ui = {
        let bar = bar.clone();
        let p = progress.clone();
        tokio::spawn(async move {
            let mut styled = false;
            loop {
                if !styled {
                    if let Some(t) = p.total() {
                        bar.set_length(t);
                        bar.set_style(
                            ProgressStyle::with_template(
                                "{msg} [{bar:30}] {bytes}/{total_bytes} {binary_bytes_per_sec} eta {eta}",
                            )
                            .unwrap()
                            .progress_chars("=> "),
                        );
                        styled = true;
                    } else {
                        bar.set_style(
                            ProgressStyle::with_template("{msg} {bytes} {binary_bytes_per_sec}")
                                .unwrap(),
                        );
                    }
                }
                bar.set_position(p.downloaded());
                bar.set_message(format!("{} conn", p.connections()));
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
    };

    let res = dl.run().await;
    ui.abort();
    bar.set_position(progress.downloaded());
    bar.finish_and_clear();

    match res {
        Ok(path) => {
            println!(
                "saved {} ({})",
                path.display(),
                HumanBytes(progress.downloaded())
            );
            Ok(())
        }
        Err(DlError::Cancelled) => {
            if progress.resumable() {
                eprintln!(
                    "paused at {}; run the same command to resume",
                    HumanBytes(progress.downloaded())
                );
            } else {
                eprintln!("cancelled (server does not support resume)");
            }
            std::process::exit(130);
        }
        Err(e) => Err(e.into()),
    }
}
