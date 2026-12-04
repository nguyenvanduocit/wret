//! Imperative shell around CloakBrowser over the Chrome DevTools Protocol:
//! launching, recording traffic, replaying traffic, waiting for the page to settle.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::fetch::{
    self, ContinueRequestParams, EventRequestPaused, FailRequestParams, FulfillRequestParams,
    GetResponseBodyParams, HeaderEntry, RequestPattern, RequestStage,
};
use chromiumoxide::cdp::browser_protocol::network::{
    ErrorReason, EventLoadingFailed, EventLoadingFinished, EventRequestWillBeSent, Headers,
    Request, SetBypassServiceWorkerParams, SetCacheDisabledParams, SetExtraHttpHeadersParams,
};
use chromiumoxide::page::Page;
use futures::StreamExt;
use serde::de::DeserializeOwned;
use tokio::task::JoinHandle;

use crate::archive::{
    ArchiveDir, Exchange, Match, ReplayIndex, RequestKey, request_variant, sha256_hex,
};

#[derive(Debug, Clone, Default)]
pub struct BrowserOptions {
    /// Chromium binary; defaults to the newest CloakBrowser build in `~/.cloakbrowser`.
    pub executable: Option<PathBuf>,
    pub headed: bool,
    /// Persistent profile (log in once with `--headed`, reuse the session).
    pub profile_dir: Option<PathBuf>,
    pub proxy: Option<String>,
    pub user_agent: Option<String>,
    pub headers: Vec<(String, String)>,
}

/// A running browser with one tab.
pub struct Session {
    browser: Browser,
    handler: JoinHandle<()>,
    tasks: Vec<JoinHandle<()>>,
    temp_profile: Option<PathBuf>,
    pub page: Arc<Page>,
    inflight: Arc<Mutex<HashSet<String>>>,
}

impl Session {
    pub async fn launch(opts: &BrowserOptions) -> Result<Self> {
        let executable = match &opts.executable {
            Some(p) => p.clone(),
            None => find_cloakbrowser()?,
        };
        let (profile, temp_profile) = match &opts.profile_dir {
            Some(p) => (p.clone(), None),
            None => {
                let p =
                    std::env::temp_dir().join(format!("wret-{}-{}", std::process::id(), nanos()));
                (p.clone(), Some(p))
            }
        };
        let mut config = BrowserConfig::builder()
            .chrome_executable(executable)
            .user_data_dir(profile)
            .viewport(None)
            .window_size(1280, 900)
            // chromiumoxide's defaults include --enable-automation, which sets
            // navigator.webdriver and defeats CloakBrowser's stealth.
            .disable_default_args()
            .args(launch_args(opts));
        if opts.headed {
            config = config.with_head();
        } else {
            config = config.new_headless_mode();
        }
        let config = config.build().map_err(|e| anyhow!("browser config: {e}"))?;
        let (browser, mut handler) = Browser::launch(config)
            .await
            .context("launch browser (install CloakBrowser with `npx cloakbrowser install` or pass --browser)")?;
        let handler = tokio::spawn(async move { while handler.next().await.is_some() {} });

        let page = Arc::new(browser.new_page("about:blank").await?);
        // Service workers fetch outside the page's interception; bypass them so
        // every request is seen by record and replay.
        page.execute(SetBypassServiceWorkerParams::new(true))
            .await?;
        // A cached resource comes back as a bodiless 304, which cannot be replayed.
        page.execute(SetCacheDisabledParams::new(true)).await?;
        if !opts.headers.is_empty() {
            let map: serde_json::Map<String, serde_json::Value> = opts
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                .collect();
            page.execute(SetExtraHttpHeadersParams::new(Headers::new(map)))
                .await?;
        }

        let mut session = Self {
            browser,
            handler,
            tasks: Vec::new(),
            temp_profile,
            page,
            inflight: Arc::default(),
        };
        session.track_inflight().await?;
        Ok(session)
    }

    async fn track_inflight(&mut self) -> Result<()> {
        let mut sent = self.page.event_listener::<EventRequestWillBeSent>().await?;
        let mut done = self.page.event_listener::<EventLoadingFinished>().await?;
        let mut failed = self.page.event_listener::<EventLoadingFailed>().await?;
        let inflight = self.inflight.clone();
        self.tasks.push(tokio::spawn(async move {
            loop {
                let (id, add) = tokio::select! {
                    Some(e) = sent.next() => (e.request_id.inner().clone(), true),
                    Some(e) = done.next() => (e.request_id.inner().clone(), false),
                    Some(e) = failed.next() => (e.request_id.inner().clone(), false),
                    else => break,
                };
                if let Ok(mut set) = inflight.lock() {
                    if add {
                        set.insert(id)
                    } else {
                        set.remove(&id)
                    };
                }
            }
        }));
        Ok(())
    }

    /// Records every response the page receives into `dir`.
    pub async fn record(&mut self, dir: ArchiveDir) -> Result<Recording> {
        let recording = Recording::default();
        let mut paused = self.page.event_listener::<EventRequestPaused>().await?;
        self.page
            .execute(
                fetch::EnableParams::builder()
                    .pattern(
                        RequestPattern::builder()
                            .url_pattern("*")
                            .request_stage(RequestStage::Response)
                            .build(),
                    )
                    .build(),
            )
            .await?;
        let page = self.page.clone();
        let sink = recording.clone();
        self.tasks.push(tokio::spawn(async move {
            while let Some(event) = paused.next().await {
                if let Err(e) = record_one(&page, &dir, &event, &sink).await {
                    eprintln!("record {}: {e:#}", event.request.url);
                }
                if let Err(e) = page
                    .execute(ContinueRequestParams::new(event.request_id.clone()))
                    .await
                {
                    eprintln!("continue {}: {e:#}", event.request.url);
                }
            }
        }));
        Ok(recording)
    }

    /// Answers every request from the archive; nothing reaches the network.
    pub async fn replay(&mut self, dir: ArchiveDir, exchanges: Vec<Exchange>) -> Result<Misses> {
        let misses = Misses::default();
        let index = ReplayIndex::new(&exchanges);
        let mut paused = self.page.event_listener::<EventRequestPaused>().await?;
        self.page
            .execute(
                fetch::EnableParams::builder()
                    .pattern(RequestPattern::builder().url_pattern("*").build())
                    .build(),
            )
            .await?;
        let page = self.page.clone();
        let sink = misses.clone();
        self.tasks.push(tokio::spawn(async move {
            while let Some(event) = paused.next().await {
                let req = &event.request;
                let key = RequestKey::new(
                    &req.method,
                    &req.url,
                    request_variant(&request_headers(req)),
                    request_body(req).map(|b| sha256_hex(&b)),
                );
                let found = index.lookup(&key);
                let result = match found {
                    Some(m) => fulfill(&page, &dir, &event, &exchanges[m.index()]).await,
                    None => {
                        sink.push(Miss {
                            method: req.method.clone(),
                            url: req.url.clone(),
                            resource_type: format!("{:?}", event.resource_type),
                        });
                        page.execute(FailRequestParams::new(
                            event.request_id.clone(),
                            ErrorReason::InternetDisconnected,
                        ))
                        .await
                        .map(|_| ())
                        .map_err(Into::into)
                    }
                };
                if let Err(e) = result {
                    eprintln!("replay {}: {e:#}", req.url);
                }
                if matches!(found, Some(Match::BodyDiffers(_))) {
                    sink.note_body_differs();
                }
            }
        }));
        Ok(misses)
    }

    /// Waits until no request has been in flight for `quiet`, or `max` passes.
    pub async fn settle(&self, quiet: Duration, max: Duration) {
        let start = Instant::now();
        let mut idle_since = Instant::now();
        while start.elapsed() < max {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let busy = self.inflight.lock().map(|s| !s.is_empty()).unwrap_or(false);
            if busy {
                idle_since = Instant::now();
            } else if idle_since.elapsed() >= quiet {
                return;
            }
        }
    }

    pub async fn eval<T: DeserializeOwned>(&self, js: &str) -> Result<T> {
        let result = self.page.evaluate(js).await?;
        result.into_value().context("decode evaluate result")
    }

    pub async fn goto(&self, url: &str) -> Result<()> {
        if let Ok(mut set) = self.inflight.lock() {
            set.clear();
        }
        self.page.goto(url).await?;
        Ok(())
    }

    /// Blocks until the user closes the browser window.
    pub async fn wait_closed(mut self) -> Result<()> {
        let waited = self.browser.wait().await;
        self.release();
        waited.map(|_| ()).map_err(Into::into)
    }

    pub async fn close(mut self) -> Result<()> {
        let closed = self.browser.close().await;
        let _ = self.browser.wait().await;
        self.release();
        closed.map(|_| ()).map_err(Into::into)
    }

    /// Stops background tasks and deletes the temporary profile, once the browser is gone.
    fn release(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        self.handler.abort();
        if let Some(p) = &self.temp_profile {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

/// Exchanges recorded so far, shared with the recording task.
#[derive(Debug, Clone, Default)]
pub struct Recording(Arc<Mutex<Vec<Exchange>>>);

impl Recording {
    pub fn snapshot(&self) -> Vec<Exchange> {
        self.0.lock().map(|v| v.clone()).unwrap_or_default()
    }
    /// Keeps the exchange unless the same request already got the same response
    /// (headers are ignored: `Date` and friends change on every response).
    fn push(&self, ex: Exchange) {
        let same = |o: &Exchange| {
            (
                &o.method,
                &o.url,
                &o.variant,
                &o.request_body,
                o.status,
                &o.body,
            ) == (
                &ex.method,
                &ex.url,
                &ex.variant,
                &ex.request_body,
                ex.status,
                &ex.body,
            )
        };
        if let Ok(mut v) = self.0.lock()
            && !v.iter().any(same)
        {
            v.push(ex);
        }
    }
}

/// A request the archive could not answer during replay.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Miss {
    pub method: String,
    pub url: String,
    pub resource_type: String,
}

#[derive(Debug, Clone, Default)]
pub struct Misses {
    list: Arc<Mutex<Vec<Miss>>>,
    body_differs: Arc<Mutex<usize>>,
}

impl Misses {
    pub fn take(&self) -> Vec<Miss> {
        self.list
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }
    pub fn body_differs(&self) -> usize {
        self.body_differs.lock().map(|n| *n).unwrap_or(0)
    }
    fn push(&self, m: Miss) {
        if let Ok(mut v) = self.list.lock() {
            v.push(m);
        }
    }
    fn note_body_differs(&self) {
        if let Ok(mut n) = self.body_differs.lock() {
            *n += 1;
        }
    }
}

async fn record_one(
    page: &Page,
    dir: &ArchiveDir,
    event: &EventRequestPaused,
    sink: &Recording,
) -> Result<()> {
    let req = &event.request;
    let status = event.response_status_code.unwrap_or(0);
    if event.response_error_reason.is_some() || status == 0 || status == 304 {
        return Ok(()); // network failure or cache revalidation: nothing to replay
    }
    let body = if (300..400).contains(&status) {
        None // redirects have no readable body
    } else {
        let resp = page
            .execute(GetResponseBodyParams::new(event.request_id.clone()))
            .await?;
        let bytes = if resp.result.base64_encoded {
            BASE64_STANDARD.decode(&resp.result.body)?
        } else {
            resp.result.body.clone().into_bytes()
        };
        Some(dir.put_body(&bytes)?)
    };
    let request_body = match request_body(req) {
        Some(b) => Some(dir.put_body(&b)?),
        None => None,
    };
    sink.push(Exchange {
        method: req.method.clone(),
        url: req.url.clone(),
        resource_type: format!("{:?}", event.resource_type),
        variant: request_variant(&request_headers(req)),
        request_body,
        status,
        headers: event
            .response_headers
            .iter()
            .flatten()
            .map(|h| (h.name.clone(), h.value.clone()))
            .collect(),
        body,
    });
    Ok(())
}

async fn fulfill(
    page: &Page,
    dir: &ArchiveDir,
    event: &EventRequestPaused,
    ex: &Exchange,
) -> Result<()> {
    let mut params = FulfillRequestParams::new(event.request_id.clone(), ex.status);
    params.response_headers = Some(
        ex.headers
            .iter()
            // The body is served decoded and whole; stale encoding/length headers would corrupt it.
            .filter(|(k, _)| {
                !matches!(
                    k.to_ascii_lowercase().as_str(),
                    "content-encoding" | "content-length" | "transfer-encoding"
                )
            })
            .map(|(k, v)| HeaderEntry::new(k.clone(), v.clone()))
            .collect(),
    );
    if let Some(hash) = &ex.body {
        params.body = Some(BASE64_STANDARD.encode(dir.body(hash)?).into());
    }
    page.execute(params).await?;
    Ok(())
}

fn request_headers(req: &Request) -> Vec<(String, String)> {
    req.headers
        .inner()
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Raw request body bytes, joined from CDP post-data entries.
fn request_body(req: &Request) -> Option<Vec<u8>> {
    let entries = req.post_data_entries.as_ref()?;
    let mut out = Vec::new();
    for e in entries {
        if let Some(b) = &e.bytes {
            out.extend(BASE64_STANDARD.decode(AsRef::<str>::as_ref(b)).ok()?);
        }
    }
    Some(out)
}

fn launch_args(opts: &BrowserOptions) -> Vec<String> {
    let mut args = vec![
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--password-store=basic".to_string(),
        "--use-mock-keychain".to_string(),
        "--disable-background-timer-throttling".to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        format!("--fingerprint={}", 10_000 + nanos() % 90_000),
    ];
    if cfg!(target_os = "macos") {
        args.push("--fingerprint-platform=macos".to_string());
    }
    if let Some(p) = &opts.proxy {
        args.push(format!("--proxy-server={p}"));
    }
    if let Some(ua) = &opts.user_agent {
        args.push(format!("--user-agent={ua}"));
    }
    args
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Newest `~/.cloakbrowser/chromium-<version>` build.
fn find_cloakbrowser() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
    let base = Path::new(&home).join(".cloakbrowser");
    let mut builds: Vec<(Vec<u64>, PathBuf)> = std::fs::read_dir(&base)
        .with_context(|| {
            format!(
                "read {} (install with `npx cloakbrowser install`)",
                base.display()
            )
        })?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let version = name.strip_prefix("chromium-")?;
            let key = version.split('.').filter_map(|p| p.parse().ok()).collect();
            Some((key, e.path()))
        })
        .collect();
    builds.sort();
    let (_, dir) = builds
        .pop()
        .ok_or_else(|| anyhow!("no chromium-* build in {}", base.display()))?;
    let binary = if cfg!(target_os = "macos") {
        dir.join("Chromium.app/Contents/MacOS/Chromium")
    } else {
        dir.join("chrome")
    };
    anyhow::ensure!(
        binary.is_file(),
        "CloakBrowser binary missing at {}",
        binary.display()
    );
    Ok(binary)
}
