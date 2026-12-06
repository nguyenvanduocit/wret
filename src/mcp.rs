//! `wret mcp`: the CLI commands as MCP tools over stdio.
//!
//! Each tool calls the function its CLI command calls and returns the same
//! JSON document `--json` prints, as text content. A failure is a tool error
//! whose text starts with its class (`BrowserLaunch`, `Archive`,
//! `RootUnreachable`, or `Error`). Stdout carries the MCP transport, so every
//! log line goes to stderr.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ProgressNotificationParam, RequestMetaObject,
    ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{
    Peer, RoleServer, ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use url::Url;

use crate::archive::ArchiveDir;
use crate::browser::BrowserOptions;
use crate::failure::Failure;
use crate::filter::UrlFilter;
use crate::graph::StateId;
use crate::{capture, export, inspect, serve, verify};

/// Serves the tools on stdin/stdout until the client disconnects.
pub async fn run() -> Result<()> {
    let service = Wret::new()
        .serve(rmcp::transport::stdio())
        .await
        .context("start MCP server")?;
    service.waiting().await.context("MCP server")?;
    Ok(())
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CaptureParams {
    /// Start URL; exploration stays on its origin
    url: String,
    /// Archive directory to write
    out: PathBuf,
    /// Stop after this many distinct UI states (default 50)
    max_states: Option<usize>,
    /// Maximum number of actions from the start page (default 5)
    depth: Option<usize>,
    /// Also click elements labelled delete/logout/pay/submit/... and submit POST forms (they change server data)
    click_everything: Option<bool>,
    /// Value to type into form fields by field name (or id), e.g. {"q": "shoes"}; other fields get a sample value for their type
    fill: Option<std::collections::BTreeMap<String, String>>,
    /// Persistent browser profile directory, e.g. one logged in with `wret capture --headed --profile-dir`
    profile_dir: Option<PathBuf>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VerifyParams {
    /// Archive directory
    archive: PathBuf,
    /// Number of random walks to check (default 32)
    cases: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExportParams {
    /// Archive directory
    archive: PathBuf,
    /// Output directory: missing, empty, or a previous export (replaced)
    out: PathBuf,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ArchiveParams {
    /// Archive directory
    archive: PathBuf,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadBodyParams {
    /// Archive directory
    archive: PathBuf,
    /// URL of the recorded response
    url: String,
    /// Cut text bodies to this many bytes (default 32768)
    max_bytes: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ServeStartParams {
    /// Archive directory
    archive: PathBuf,
    /// Port to listen on, on 127.0.0.1 (default 8899)
    port: Option<u16>,
}

#[derive(Clone)]
pub struct Wret {
    tool_router: ToolRouter<Self>,
    /// The one proxy `serve_start` runs until `serve_stop`.
    serving: Arc<Mutex<Option<serve::Running>>>,
}

impl Wret {
    pub fn new() -> Self {
        Wret {
            tool_router: Self::tool_router(),
            serving: Arc::default(),
        }
    }
}

#[tool_router]
impl Wret {
    #[tool(
        description = "Explore a live site in a real browser, recording all traffic and the UI state graph into `out`. Long-running; sends a progress notification per new state when the call carries a progress token. Returns the capture summary."
    )]
    async fn capture(
        &self,
        Parameters(p): Parameters<CaptureParams>,
        meta: RequestMetaObject,
        peer: Peer<RoleServer>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let defaults = capture::Limits::default();
        let limits = capture::Limits {
            max_states: p.max_states.unwrap_or(defaults.max_states),
            max_depth: p.depth.unwrap_or(defaults.max_depth),
            click_everything: p.click_everything.unwrap_or(defaults.click_everything),
            fill: p.fill.unwrap_or_default().into_iter().collect(),
            ..defaults
        };
        let browser = BrowserOptions {
            profile_dir: p.profile_dir,
            ..BrowserOptions::default()
        };
        let total = limits.max_states;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(StateId, String)>();
        let forward = meta.get_progress_token().map(|token| {
            tokio::spawn(async move {
                while let Some((id, url)) = rx.recv().await {
                    let note = ProgressNotificationParam::new(token.clone(), (id + 1) as f64)
                        .with_total(total as f64)
                        .with_message(format!("state {id}: {url}"));
                    if let Err(e) = peer.notify_progress(note).await {
                        eprintln!("progress notification: {e}");
                    }
                }
            })
        });
        let on_state = move |id: StateId, url: &str| {
            // The receiver is gone when the client asked for no progress.
            let _ = tx.send((id, url.to_string()));
        };
        let summary = unless_cancelled(&ctx, async {
            let url = Url::parse(&p.url).with_context(|| format!("url {:?}", p.url))?;
            let filter = UrlFilter::new(&url, &[], &[], true)?;
            capture::run(&url, &p.out, filter, &browser, limits, &on_state).await
        })
        .await;
        drop(on_state);
        if let Some(forward) = forward
            && let Err(e) = forward.await
        {
            eprintln!("progress notifications: {e}");
        }
        reply(summary)
    }

    #[tool(
        description = "Check in a real browser, offline, that the replica of `archive` behaves like the recording (random walks over the state graph). Returns the verify report; `failure` is null on PASS."
    )]
    async fn verify(
        &self,
        Parameters(p): Parameters<VerifyParams>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let defaults = verify::Params::default();
        let params = verify::Params {
            cases: p.cases.unwrap_or(defaults.cases),
            ..defaults
        };
        let browser = BrowserOptions::default();
        reply(unless_cancelled(&ctx, verify::run(&p.archive, &browser, params)).await)
    }

    #[tool(
        description = "Write a folder of screens, APIs (OpenAPI, examples, auth), assets and sources for rebuilding the site; start reading at `out/INDEX.md`. Returns the export index."
    )]
    async fn export(&self, Parameters(p): Parameters<ExportParams>) -> CallToolResult {
        reply(
            ArchiveDir::open(&p.archive)
                .and_then(|dir| export::write(&dir, &p.out, &export::ExportOptions::default())),
        )
    }

    #[tool(description = "List the recorded UI states of an archive.")]
    async fn inspect_screens(&self, Parameters(p): Parameters<ArchiveParams>) -> CallToolResult {
        reply(ArchiveDir::open(&p.archive).and_then(|dir| inspect::screens(&dir)))
    }

    #[tool(
        description = "List the API operations of an archive (templated paths, statuses, times requested)."
    )]
    async fn inspect_apis(&self, Parameters(p): Parameters<ArchiveParams>) -> CallToolResult {
        reply(ArchiveDir::open(&p.archive).and_then(|dir| inspect::apis(&dir)))
    }

    #[tool(
        description = "List what the replica cannot reproduce, each with the capture flag or step that fixes it."
    )]
    async fn inspect_gaps(&self, Parameters(p): Parameters<ArchiveParams>) -> CallToolResult {
        reply(ArchiveDir::open(&p.archive).and_then(|dir| inspect::gaps(&dir)))
    }

    #[tool(
        description = "Read a recorded response body: text cut to `max_bytes` (default 32768) with `truncated`; a binary body returns `binary_path`, its path in a `wret export` folder, instead."
    )]
    async fn read_body(&self, Parameters(p): Parameters<ReadBodyParams>) -> CallToolResult {
        let max_bytes = p.max_bytes.unwrap_or(inspect::DEFAULT_MAX_BYTES);
        reply(
            ArchiveDir::open(&p.archive)
                .and_then(|dir| inspect::read_body(&dir, &p.url, max_bytes)),
        )
    }

    #[tool(
        description = "Serve the offline replica of `archive` as an HTTP(S) proxy on 127.0.0.1 until serve_stop (one at a time). Returns the proxy address, the CA certificate, its SPKI hash and the Chromium flags that route a browser through it."
    )]
    async fn serve_start(&self, Parameters(p): Parameters<ServeStartParams>) -> CallToolResult {
        let mut serving = self.serving.lock().await;
        let started = match &*serving {
            Some(running) => Err(anyhow::anyhow!(
                "a proxy is already serving on {}; call serve_stop first",
                running.listening.listen
            )),
            None => {
                let addr =
                    SocketAddr::new(serve::DEFAULT_BIND, p.port.unwrap_or(serve::DEFAULT_PORT));
                serve::start(&p.archive, addr, true).await
            }
        };
        reply(started.map(|running| {
            let listening = running.listening.clone();
            *serving = Some(running);
            listening
        }))
    }

    #[tool(description = "Stop the proxy serve_start started. Returns what it was serving on.")]
    async fn serve_stop(&self) -> CallToolResult {
        let stopped = self
            .serving
            .lock()
            .await
            .take()
            .map(serve::Running::stop)
            .context("no proxy is running; call serve_start first");
        reply(stopped)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Wret {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("wret", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "wret captures a website with a real browser, replays it offline and exports \
                 what an agent needs to rebuild it: capture, then inspect_gaps, then verify, \
                 then export and read INDEX.md.",
            )
    }
}

/// Runs `work` unless the client cancels the call first (`notifications/cancelled`).
/// rmcp only signals cancellation; dropping `work` drops its browser session,
/// which kills the browser process.
async fn unless_cancelled<T>(
    ctx: &RequestContext<RoleServer>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        done = work => done,
        _ = ctx.ct.cancelled() => Err(anyhow::anyhow!("cancelled by the client")),
    }
}

/// A tool error's text: the failure class (`Error` when unclassified), then the message.
fn error_text(e: &anyhow::Error) -> String {
    let class = e
        .downcast_ref::<Failure>()
        .map_or_else(|| "Error".to_string(), |f| format!("{f:?}"));
    format!("{class}: {e:#}")
}

/// The tool result for `result`: its `--json` document, or a tool error.
fn reply<T: Serialize>(result: Result<T>) -> CallToolResult {
    match result.and_then(|v| Ok(serde_json::to_string(&v)?)) {
        Ok(json) => CallToolResult::success(vec![ContentBlock::text(json)]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(error_text(&e))]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn tool_list_matches_spec() {
        let mut names: Vec<String> = Wret::new()
            .tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "capture",
                "export",
                "inspect_apis",
                "inspect_gaps",
                "inspect_screens",
                "read_body",
                "serve_start",
                "serve_stop",
                "verify",
            ]
        );
    }

    #[test]
    fn error_text_starts_with_class() {
        let archive = anyhow!("no archive.json")
            .context(Failure::Archive)
            .context("open x");
        assert!(error_text(&archive).starts_with("Archive: open x"));
        let launch = anyhow!("not found").context(Failure::BrowserLaunch);
        assert!(error_text(&launch).starts_with("BrowserLaunch: "));
        let root = anyhow!("refused").context(Failure::RootUnreachable);
        assert!(error_text(&root).starts_with("RootUnreachable: "));
        assert_eq!(error_text(&anyhow!("bad url")), "Error: bad url");
    }

    #[test]
    fn reply_is_the_json_document_or_a_tool_error() -> Result<()> {
        let ok = reply(Ok(vec![1, 2]));
        assert_eq!(ok.is_error, Some(false));
        let text = |r: &CallToolResult| {
            r.content
                .first()
                .and_then(|c| c.as_text())
                .map(|t| t.text.clone())
        };
        assert_eq!(text(&ok).as_deref(), Some("[1,2]"));
        let err = reply::<()>(Err(anyhow!("x").context(Failure::Archive)));
        assert_eq!(err.is_error, Some(true));
        assert!(text(&err).context("no text")?.starts_with("Archive: "));
        Ok(())
    }
}
