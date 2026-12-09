//! wret — Website Reverse Engineering Toolkit.
//!
//! capture → explore a live site in CloakBrowser, record every request and the UI state graph
//! browse  → open the offline replica (all traffic answered from the archive)
//! verify  → property-based check that the replica behaves like the recording
//! apis    → list the API endpoints the site called, optionally as an OpenAPI 3.1 spec
//! serve   → the offline replica as an HTTP(S) proxy for any browser
//! export  → a folder of screens, APIs and assets an AI agent reads to rebuild the site
//! mcp     → the commands above as MCP tools over stdio, for agents without a shell

mod archive;
mod browser;
mod capture;
mod determinism;
mod export;
mod failure;
mod fill;
mod filter;
mod graph;
mod inspect;
mod mcp;
mod openapi;
mod probe;
mod serve;
mod sourcemap;
mod stream;
mod verify;

use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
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
    /// Print one JSON document on stdout (errors as {"error", "code"}); logs go to stderr
    #[arg(long, global = true)]
    json: bool,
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
        #[arg(long, default_value_t = serve::DEFAULT_PORT)]
        port: u16,
        /// Address to listen on
        #[arg(long, default_value_t = serve::DEFAULT_BIND)]
        bind: IpAddr,
    },
    /// Write a folder of screens, APIs and assets for an AI agent (replaces a previous export)
    Export {
        archive: PathBuf,
        /// Output directory: missing, empty, or a previous export
        out: PathBuf,
        /// Cut example request/response bodies longer than this many bytes
        #[arg(long, default_value_t = export::ExportOptions::default().max_example_bytes)]
        max_example_bytes: usize,
    },
    /// Serve capture, verify, export, inspect and serve as MCP tools over stdio
    Mcp,
}

#[derive(Subcommand)]
enum InspectCmd {
    /// List the recorded UI states
    Screens { archive: PathBuf },
    /// List the API operations (templated paths, statuses, times requested)
    Apis { archive: PathBuf },
    /// List what the replica cannot reproduce, with the fix for each
    Gaps { archive: PathBuf },
    /// Print a recorded response body (text, cut to --max-bytes; binary shows its export path)
    Body {
        archive: PathBuf,
        url: String,
        #[arg(long, default_value_t = inspect::DEFAULT_MAX_BYTES)]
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
    /// Also write the plain-file export folder here once the archive is saved (same as `wret export`)
    #[arg(long, value_name = "DIR")]
    export: Option<PathBuf>,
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
    #[arg(long, default_value_t = capture::Limits::default().max_states)]
    max_states: usize,
    /// Maximum number of actions from the start page
    #[arg(short, long, default_value_t = capture::Limits::default().max_depth)]
    depth: usize,
    /// Maximum actions tried per state
    #[arg(long, default_value_t = capture::Limits::default().max_actions)]
    max_actions: usize,
    /// Milliseconds to wait between actions
    #[arg(long, default_value_t = millis(capture::Limits::default().delay))]
    delay: u64,
    /// Also click elements labelled delete/logout/pay/submit/... and submit POST forms (off by default: they change server data)
    #[arg(long)]
    click_everything: bool,
    /// Type VALUE into form fields whose name (or id) is NAME, instead of the sample value for its type
    #[arg(long, value_name = "NAME=VALUE", value_parser = fill::parse_override)]
    fill: Vec<(String, String)>,
    /// Do not save a screenshot of each state
    #[arg(long)]
    no_screenshots: bool,
    /// Do not fetch the source maps scripts and stylesheets reference
    #[arg(long, conflicts_with = "sourcemaps_all")]
    no_sourcemaps: bool,
    /// Also fetch source maps of out-of-scope (third-party) scripts and stylesheets
    #[arg(long)]
    sourcemaps_all: bool,
    #[command(flatten)]
    settle: SettleArgs,
    #[command(flatten)]
    browser: BrowserArgs,
}

#[derive(Args)]
struct VerifyArgs {
    archive: PathBuf,
    /// Number of random walks to check
    #[arg(long, default_value_t = verify::Params::default().cases)]
    cases: u32,
    /// Maximum actions per walk
    #[arg(long, default_value_t = verify::Params::default().max_steps)]
    max_steps: usize,
    #[command(flatten)]
    settle: SettleArgs,
    #[command(flatten)]
    browser: BrowserArgs,
}

#[derive(Args)]
struct SettleArgs {
    /// After an action, the page counts as settled once the network is idle this long (ms)
    #[arg(long, default_value_t = millis(Settle::default().quiet))]
    quiet_ms: u64,
    /// Upper bound on waiting for a page to settle (ms)
    #[arg(long, default_value_t = millis(Settle::default().max))]
    settle_max_ms: u64,
}

/// A default duration as the whole milliseconds a flag takes.
fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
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
    let cli = Cli::parse();
    let json = cli.json;
    match run(cli).await {
        Ok(code) => code,
        Err(e) => {
            let code = failure::exit_code(&e);
            if json {
                println!(
                    "{}",
                    serde_json::json!({"error": format!("{e:#}"), "code": code})
                );
            } else {
                eprintln!("error: {e:#}");
            }
            ExitCode::from(code)
        }
    }
}

/// Prints `value` as the command's one JSON document.
fn emit<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let json = cli.json;
    match cli.command {
        Command::Capture(args) => capture(args, json).await,
        Command::Browse { archive, browser } => browse(&archive, &browser.options()?, json).await,
        Command::Verify(args) => verify(args, json).await,
        Command::Apis { archive, openapi } => apis(&archive, openapi.as_deref(), json),
        Command::Inspect { what } => inspect_cmd(what, json),
        Command::Serve {
            archive,
            port,
            bind,
        } => {
            serve::run(&archive, std::net::SocketAddr::new(bind, port), json).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Mcp => {
            mcp::run().await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Export {
            archive,
            out,
            max_example_bytes,
        } => {
            let opts = export::ExportOptions { max_example_bytes };
            let index = export::write(&ArchiveDir::open(&archive)?, &out, &opts)?;
            if json {
                emit(&index)?;
            } else {
                println!(
                    "exported {} screens, {} API operations, {} assets, {} gaps to {}",
                    index.screens.len(),
                    index.apis.len(),
                    index.assets.len(),
                    index.gaps.len(),
                    out.display()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn inspect_cmd(what: InspectCmd, json: bool) -> Result<ExitCode> {
    match what {
        InspectCmd::Screens { archive } => {
            let screens = inspect::screens(&ArchiveDir::open(&archive)?)?;
            if json {
                emit(&screens)?;
            } else {
                for s in &screens {
                    println!("{:<4} {}  {}", s.id, s.url, s.title);
                }
            }
        }
        InspectCmd::Apis { archive } => {
            let apis = inspect::apis(&ArchiveDir::open(&archive)?)?;
            if json {
                emit(&apis)?;
            } else {
                for a in &apis {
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
        }
        InspectCmd::Gaps { archive } => {
            let gaps = inspect::gaps(&ArchiveDir::open(&archive)?)?;
            if json {
                emit(&gaps)?;
            } else {
                for g in &gaps {
                    println!("{:<14} {}  -> {}", g.kind, g.detail, g.fix);
                }
            }
        }
        InspectCmd::Body {
            archive,
            url,
            max_bytes,
        } => {
            let b = inspect::read_body(&ArchiveDir::open(&archive)?, &url, max_bytes)?;
            if json {
                emit(&b)?;
                return Ok(ExitCode::SUCCESS);
            }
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

async fn capture(args: CaptureArgs, json: bool) -> Result<ExitCode> {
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
        fill: args.fill,
        screenshots: !args.no_screenshots,
        sourcemaps: match (args.no_sourcemaps, args.sourcemaps_all) {
            (true, _) => capture::SourceMaps::Off,
            (_, true) => capture::SourceMaps::All,
            _ => capture::SourceMaps::InScope,
        },
    };
    let s = capture::run(
        &args.url,
        &args.output,
        filter,
        &args.browser.options()?,
        limits,
        &|_, _| {},
    )
    .await?;
    let exported = match &args.export {
        Some(out) => Some(export::write(
            &ArchiveDir::open(&args.output)?,
            out,
            &export::ExportOptions::default(),
        )?),
        None => None,
    };
    if json {
        #[derive(Serialize)]
        struct Captured<'a> {
            #[serde(flatten)]
            summary: &'a capture::Summary,
            #[serde(skip_serializing_if = "Option::is_none")]
            export: Option<&'a std::path::Path>,
        }
        emit(&Captured {
            summary: &s,
            export: args.export.as_deref(),
        })?;
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "captured {} states, {} transitions, {} exchanges into {}",
        s.states,
        s.edges,
        s.exchanges,
        args.output.display()
    );
    if let (Some(index), Some(out)) = (&exported, &args.export) {
        println!(
            "exported {} screens, {} API operations, {} assets, {} gaps to {}",
            index.screens.len(),
            index.apis.len(),
            index.assets.len(),
            index.gaps.len(),
            out.display()
        );
    }
    if s.report.hit_state_limit {
        println!(
            "stopped at --max-states {}; more states exist",
            args.max_states
        );
    }
    if s.report.skipped_dangerous > 0 {
        println!(
            "skipped {} clicks on data-changing labels or POST forms (use --click-everything to include)",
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

async fn browse(archive: &std::path::Path, opts: &BrowserOptions, json: bool) -> Result<ExitCode> {
    let dir = ArchiveDir::open(archive)?;
    let (recorded, _) = dir.load()?;
    let opts = BrowserOptions {
        headed: true,
        ..opts.clone()
    };
    let mut session = Session::launch(&opts, recorded.clock_ms).await?;
    let streams = recorded.recorded_streams().map(<[_]>::to_vec);
    let never_finished = recorded
        .report
        .map(|r| r.never_finished)
        .unwrap_or_default();
    let misses = session
        .replay(dir, recorded.exchanges, never_finished, streams.as_deref())
        .await?;
    session.goto(&recorded.root_url).await?;
    let replaying = format!(
        "replaying {} offline — close the window to exit",
        recorded.root_url
    );
    if json {
        eprintln!("{replaying}");
    } else {
        println!("{replaying}");
    }
    session.wait_closed().await?;
    let missed = misses.take();
    if json {
        emit(&serde_json::json!({"root_url": recorded.root_url, "missed": missed}))?;
    } else if !missed.is_empty() {
        println!("{} requests were not in the archive:", missed.len());
        for m in missed {
            println!("  {} {} ({})", m.method, m.url, m.resource_type);
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn verify(args: VerifyArgs, json: bool) -> Result<ExitCode> {
    let params = verify::Params {
        cases: args.cases,
        max_steps: args.max_steps,
        settle: args.settle.settle(),
    };
    let r = verify::run(&args.archive, &args.browser.options()?, params).await?;
    if json {
        emit(&r)?;
        return Ok(if r.failure.is_none() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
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
    for m in &r.held_open {
        println!(
            "held open (never finished during capture): {} {}",
            m.method, m.url
        );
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

fn apis(
    archive: &std::path::Path,
    openapi: Option<&std::path::Path>,
    json: bool,
) -> Result<ExitCode> {
    let dir = ArchiveDir::open(archive)?;
    let (recorded, graph) = dir.load()?;
    if json {
        emit(&export::index(&recorded, &graph).apis)?;
    } else {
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
    }
    if let Some(out) = openapi {
        let spec = openapi::build_spec(&recorded.exchanges, |hash| dir.body(hash).ok());
        let paths = spec["paths"].as_object().map_or(0, |p| p.len());
        std::fs::write(out, serde_json::to_vec_pretty(&spec)?)
            .with_context(|| format!("write {}", out.display()))?;
        let wrote = format!(
            "wrote OpenAPI 3.1 spec ({paths} paths) to {}",
            out.display()
        );
        if json {
            eprintln!("{wrote}");
        } else {
            println!("{wrote}");
        }
    }
    Ok(ExitCode::SUCCESS)
}
