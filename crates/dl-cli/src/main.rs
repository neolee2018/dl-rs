use anyhow::{bail, Context, Result};
use clap::Parser;
use dl_core::{DlError, DownloadOptions, Downloader};
use indicatif::{HumanBytes, ProgressBar, ProgressStyle};
use std::path::PathBuf;
use std::time::Duration;

/// dl - a lightweight multi-connection downloader
#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// URL to download
    url: String,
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
    /// Hide the progress bar
    #[arg(short, long)]
    quiet: bool,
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
            tracing_subscriber::EnvFilter::try_from_env("DL_LOG").unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .with_timer(tracing_subscriber::fmt::time::uptime())
        .init();
    let a = Args::parse();

    let mut opts = DownloadOptions::new(&a.url);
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
    for h in &a.headers {
        let Some((k, v)) = h.split_once(':') else {
            bail!("bad header (want 'Name: value'): {h}")
        };
        opts.headers
            .push((k.trim().to_string(), v.trim().to_string()));
    }
    if let Some(r) = a.referer {
        opts.headers.push(("Referer".into(), r));
    }

    let dl = Downloader::new(opts).context("creating downloader")?;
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
