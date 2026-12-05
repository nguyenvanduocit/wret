//! wret — Website Reverse Engineering Toolkit.
//!
//! capture → explore a live site in CloakBrowser, record every request and the UI state graph
//! browse  → open the offline replica (all traffic answered from the archive)
//! verify  → property-based check that the replica behaves like the recording
//! apis    → list the API endpoints the site called, optionally as an OpenAPI 3.1 spec
//! serve   → the offline replica as an HTTP(S) proxy for any browser
//! export  → a folder of screens, APIs and assets an AI agent reads to rebuild the site

mod archive;
mod browser;
mod capture;
mod export;
mod filter;
mod graph;
mod inspect;
mod openapi;
mod probe;
mod serve;
mod verify;

use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use url::Url;

use crate::archive::{ArchiveDir, api_endpoints};
use crate::browser::{BrowserOptions, Session};
use crate::filter::UrlFilter;
use crate::probe::Settle;

#[derive(Parser)]
#[command(
    version,
    about = "Website Reverse Engineering Toolkit: capture a site with a real browser, replay it offline, verify the replica"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Explore a live site, recording all traffic and the UI state graph
    Capture(CaptureArgs),
    /// Open the offline replica in a browser window (nothing reaches the network)
    Browse {
        archive: PathBuf,
        #[command(flatten)]
        browser: BrowserArgs,
    },
    /// Check that the offline replica behaves like the recording
    Verify(VerifyArgs),
    /// List the API endpoints (XHR/fetch) recorded in an archive
    Apis {
        archive: PathBuf,
        /// Also write an OpenAPI 3.1 spec (JSON) inferred from the recorded traffic
        #[arg(long, value_name = "FILE")]
        openapi: Option<PathBuf>,
    },
    /// Answer a quick question about an archive without a full export
    Inspect {
        #[command(subcommand)]
        what: InspectCmd,
    },
    /// Serve the offline replica as an HTTP(S) proxy, usable from any browser
    Serve {
        archive: PathBuf,
        /// Port to listen on
        #[arg(long, default_value_t = 8899)]
        port: u16,
        /// Address to listen on
        #[arg(long, default_value = "127.0.0.1")]
        bind: IpAddr,
    },
    /// Write a folder of screens, APIs and assets for an AI agent (replaces a previous export)
    Export {
        archive: PathBuf,
        /// Output directory: missing, empty, or a previous export
        out: PathBuf,
        /// Cut example request/response bodies longer than this many bytes
        #[arg(long, default_value_t = 65536)]
        max_example_bytes: usize,
    },
}

#[derive(Subcommand)]
enum InspectCmd {
    /// List the recorded UI states
    Screens { archive: PathBuf },
    /// List the API operations (templated paths, statuses, call counts)
    Apis { archive: PathBuf },
    /// List what the replica cannot reproduce, with the fix for each
    Gaps { archive: PathBuf },
    /// Print a recorded response body (text, cut to --max-bytes; binary shows its export path)
    Body {
        archive: PathBuf,
        url: String,
        #[arg(long, default_value_t = 32768)]
        max_bytes: usize,
    },
}

#[derive(Args)]
struct CaptureArgs {
    /// Start URL; exploration stays on its origin
    url: Url,
    /// Archive directory to write
    #[arg(short, long, default_value = "archive")]
    output: PathBuf,
    /// Only explore pages whose URL matches one of these regexes
    #[arg(short = 'n', long = "include")]
    include: Vec<String>,
    /// Never explore pages whose URL matches one of these regexes
    #[arg(short = 'x', long = "exclude")]
    exclude: Vec<String>,
    /// Disable the built-in deny list (login, logout, signup, wp-admin, MediaWiki Special:*)
    #[arg(long)]
    no_default_excludes: bool,
    /// Stop after this many distinct UI states
    #[arg(long, default_value_t = 50)]
    max_states: usize,
    /// Maximum number of actions from the start page
    #[arg(short, long, default_value_t = 5)]
    depth: usize,
    /// Maximum actions tried per state
    #[arg(long, default_value_t = 30)]
    max_actions: usize,
    /// Milliseconds to wait between actions
    #[arg(long, default_value_t = 250)]
    delay: u64,
    /// Also click elements labelled delete/logout/pay/submit/... (off by default: they change server data)
    #[arg(long)]
    click_everything: bool,
    /// Do not save a screenshot of each state
    #[arg(long)]
    no_screenshots: bool,
    #[command(flatten)]
    settle: SettleArgs,
    #[command(flatten)]
    browser: BrowserArgs,
}

#[derive(Args)]
struct VerifyArgs {
    archive: PathBuf,
    /// Number of random walks to check
    #[arg(long, default_value_t = 32)]
    cases: u32,
    /// Maximum actions per walk
    #[arg(long, default_value_t = 8)]
    max_steps: usize,
    #[command(flatten)]
    settle: SettleArgs,
    #[command(flatten)]
    browser: BrowserArgs,
}

#[derive(Args)]
struct SettleArgs {
    /// After an action, the page counts as settled once the network is idle this long (ms)
    #[arg(long, default_value_t = 500)]
    quiet_ms: u64,
    /// Upper bound on waiting for a page to settle (ms)
    #[arg(long, default_value_t = 10_000)]
    settle_max_ms: u64,
}

impl SettleArgs {
    fn settle(&self) -> Settle {
        Settle {
            quiet: Duration::from_millis(self.quiet_ms),
            max: Duration::from_millis(self.settle_max_ms),
        }
    }
}

#[derive(Args)]
struct BrowserArgs {
    /// Chromium binary (default: newest CloakBrowser build in ~/.cloakbrowser)
    #[arg(long)]
    browser: Option<PathBuf>,
    /// Show the browser window
    #[arg(long)]
    headed: bool,
    /// Persistent browser profile directory (log in once with --headed, then reuse)
    #[arg(long)]
    profile_dir: Option<PathBuf>,
    /// Proxy: scheme://host:port (http, https, socks5)
    #[arg(short, long)]
    proxy: Option<String>,
    /// User agent override
    #[arg(short = 'a', long)]
    user_agent: Option<String>,
    /// Extra request header "Name: value" (repeatable)
    #[arg(short = 'H', long = "header")]
    headers: Vec<String>,
    /// Run the browser without its sandbox (CI containers)
    #[arg(long)]
    no_sandbox: bool,
}

impl BrowserArgs {
    fn options(&self) -> Result<BrowserOptions> {
        let headers = self
            .headers
            .iter()
            .map(|h| {
                h.split_once(':')
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                    .with_context(|| format!("header {h:?} must look like \"Name: value\""))
            })
            .collect::<Result<_>>()?;
        Ok(BrowserOptions {
            executable: self.browser.clone(),
            headed: self.headed,
            profile_dir: self.profile_dir.clone(),
            proxy: self.proxy.clone(),
            user_agent: self.user_agent.clone(),
            headers,
            no_sandbox: self.no_sandbox,
        })
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Capture(args) => capture(args).await,
        Command::Browse { archive, browser } => browse(&archive, &browser.options()?).await,
        Command::Verify(args) => verify(args).await,
        Command::Apis { archive, openapi } => apis(&archive, openapi.as_deref()),
        Command::Inspect { what } => inspect_cmd(what),
        Command::Serve {
            archive,
            port,
            bind,
        } => {
            serve::run(&archive, std::net::SocketAddr::new(bind, port)).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Export {
            archive,
            out,
            max_example_bytes,
        } => {
            let opts = export::ExportOptions { max_example_bytes };
            let index = export::write(&ArchiveDir::open(&archive)?, &out, &opts)?;
            println!(
                "exported {} screens, {} API operations, {} assets, {} gaps to {}",
                index.screens.len(),
                index.apis.len(),
                index.assets.len(),
                index.gaps.len(),
                out.display()
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn inspect_cmd(what: InspectCmd) -> Result<ExitCode> {
    match what {
        InspectCmd::Screens { archive } => {
            for s in inspect::screens(&ArchiveDir::open(&archive)?)? {
                println!("{:<4} {}  {}", s.id, s.url, s.title);
            }
        }
        InspectCmd::Apis { archive } => {
            for a in inspect::apis(&ArchiveDir::open(&archive)?)? {
                let statuses: Vec<String> = a.statuses.iter().map(i64::to_string).collect();
                println!(
                    "{:<7} {}  [{}] x{}",
                    a.method,
                    a.path,
                    statuses.join(","),
                    a.calls
                );
            }
        }
        InspectCmd::Gaps { archive } => {
            for g in inspect::gaps(&ArchiveDir::open(&archive)?)? {
                println!("{:<14} {}  -> {}", g.kind, g.detail, g.fix);
            }
        }
        InspectCmd::Body {
            archive,
            url,
            max_bytes,
        } => {
            let b = inspect::read_body(&ArchiveDir::open(&archive)?, &url, max_bytes)?;
            match (&b.text, &b.binary_path) {
                (Some(text), _) => {
                    print!("{text}");
                    if b.truncated {
                        eprintln!("\n[truncated to {max_bytes} bytes]");
                    }
                }
                (None, Some(path)) => println!("binary body; after `wret export` see {path}"),
                (None, None) => println!("binary body"),
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn capture(args: CaptureArgs) -> Result<ExitCode> {
    let filter = UrlFilter::new(
        &args.url,
        &args.include,
        &args.exclude,
        !args.no_default_excludes,
    )?;
    let limits = capture::Limits {
        max_states: args.max_states,
        max_depth: args.depth,
        max_actions: args.max_actions,
        delay: Duration::from_millis(args.delay),
        settle: args.settle.settle(),
        click_everything: args.click_everything,
        screenshots: !args.no_screenshots,
    };
    let s = capture::run(
        &args.url,
        &args.output,
        filter,
        &args.browser.options()?,
        limits,
    )
    .await?;
    println!(
        "captured {} states, {} transitions, {} exchanges into {}",
        s.states,
        s.edges,
        s.exchanges,
        args.output.display()
    );
    if s.report.hit_state_limit {
        println!(
            "stopped at --max-states {}; more states exist",
            args.max_states
        );
    }
    if s.report.skipped_dangerous > 0 {
        println!(
            "skipped {} clicks on data-changing labels (use --click-everything to include)",
            s.report.skipped_dangerous
        );
    }
    if s.report.unreachable > 0 {
        println!(
            "{} times a recorded state could not be reached again (non-deterministic UI)",
            s.report.unreachable
        );
    }
    Ok(ExitCode::SUCCESS)
}

async fn browse(archive: &std::path::Path, opts: &BrowserOptions) -> Result<ExitCode> {
    let dir = ArchiveDir::open(archive)?;
    let (recorded, _) = dir.load()?;
    let opts = BrowserOptions {
        headed: true,
        ..opts.clone()
    };
    let mut session = Session::launch(&opts, recorded.clock_ms).await?;
    let misses = session.replay(dir, recorded.exchanges).await?;
    session.goto(&recorded.root_url).await?;
    println!(
        "replaying {} offline — close the window to exit",
        recorded.root_url
    );
    session.wait_closed().await?;
    let missed = misses.take();
    if !missed.is_empty() {
        println!("{} requests were not in the archive:", missed.len());
        for m in missed {
            println!("  {} {} ({})", m.method, m.url, m.resource_type);
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn verify(args: VerifyArgs) -> Result<ExitCode> {
    let params = verify::Params {
        cases: args.cases,
        max_steps: args.max_steps,
        settle: args.settle.settle(),
    };
    let r = verify::run(&args.archive, &args.browser.options()?, params).await?;
    println!(
        "coverage: {}/{} transitions, {}/{} states",
        r.edges_covered, r.edges_total, r.states_covered, r.states_total
    );
    if r.body_differs > 0 {
        println!(
            "{} requests matched a recording with a different body (served the first recording)",
            r.body_differs
        );
    }
    if !r.minor_misses.is_empty() {
        println!(
            "{} non-critical resources missing from the archive:",
            r.minor_misses.len()
        );
        for m in &r.minor_misses {
            println!("  {} {} ({})", m.method, m.url, m.resource_type);
        }
    }
    match r.failure {
        None => {
            println!("PASS: {} walks replayed identically", args.cases);
            Ok(ExitCode::SUCCESS)
        }
        Some((actions, reason)) => {
            println!("FAIL: {reason}");
            println!("minimal failing walk from the root:");
            if actions.is_empty() {
                println!("  (none: the root page itself fails)");
            }
            for (i, a) in actions.iter().enumerate() {
                println!("  {}. {a:?}", i + 1);
            }
            Ok(ExitCode::FAILURE)
        }
    }
}

fn apis(archive: &std::path::Path, openapi: Option<&std::path::Path>) -> Result<ExitCode> {
    let dir = ArchiveDir::open(archive)?;
    let (recorded, _) = dir.load()?;
    for ep in api_endpoints(&recorded.exchanges) {
        let statuses: Vec<String> = ep.statuses.iter().map(i64::to_string).collect();
        println!(
            "{:<7} {}  [{}] x{}",
            ep.method,
            ep.url,
            statuses.join(","),
            ep.calls
        );
    }
    if let Some(out) = openapi {
        let spec = openapi::build_spec(&recorded.exchanges, |hash| dir.body(hash).ok());
        let paths = spec["paths"].as_object().map_or(0, |p| p.len());
        std::fs::write(out, serde_json::to_vec_pretty(&spec)?)
            .with_context(|| format!("write {}", out.display()))?;
        println!(
            "wrote OpenAPI 3.1 spec ({paths} paths) to {}",
            out.display()
        );
    }
    Ok(ExitCode::SUCCESS)
}
