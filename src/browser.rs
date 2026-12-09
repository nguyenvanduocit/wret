//! Imperative shell around CloakBrowser over the Chrome DevTools Protocol:
//! launching, recording traffic, replaying traffic, waiting for the page to settle.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::dom_storage::{self, StorageId};
use chromiumoxide::cdp::browser_protocol::fetch::{
    self, ContinueRequestParams, EventRequestPaused, FailRequestParams, FulfillRequestParams,
    GetResponseBodyParams, HeaderEntry, RequestPattern, RequestStage,
};
use chromiumoxide::cdp::browser_protocol::io;
use chromiumoxide::cdp::browser_protocol::network::{
    self, ClearBrowserCookiesParams, ErrorReason, EventEventSourceMessageReceived,
    EventLoadingFailed, EventLoadingFinished, EventRequestWillBeSent, EventWebSocketCreated,
    EventWebSocketFrameReceived, EventWebSocketFrameSent, Headers, LoadNetworkResourceOptions,
    LoadNetworkResourceParams, Request, ResourceType, SetBypassServiceWorkerParams,
    SetCacheDisabledParams, SetExtraHttpHeadersParams,
};
use chromiumoxide::cdp::browser_protocol::page::AddScriptToEvaluateOnNewDocumentParams;
use chromiumoxide::cdp::browser_protocol::storage::ClearDataForOriginParams;
use chromiumoxide::cdp::browser_protocol::target::{
    DetachFromTargetParams, EventAttachedToTarget, SetAutoAttachParams,
};
use chromiumoxide::cdp::js_protocol::runtime::{
    AddBindingParams, EventBindingCalled, RunIfWaitingForDebuggerParams,
};
use chromiumoxide::page::{Page, ScreenshotParams};
use futures::StreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::{RwLock, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use crate::archive::{
    ArchiveDir, Exchange, Match, ReplayIndex, RequestKey, RequestRef, origins_of, parse_range,
    range_reply, request_variant, sha256_hex, strip_query,
};
use crate::determinism::page_determinism_js;
use crate::failure::Failure;
use crate::stream::{self, MISS_BINDING, OnMiss, Stream, StreamLog};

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
    /// Run Chromium without its sandbox (CI containers that forbid user namespaces).
    pub no_sandbox: bool,
}

/// A running browser with one tab, plus the popups and new tabs its pages open.
pub struct Session {
    /// Shared with the task that adopts opened pages; locked for writing only
    /// to close the browser or to wait for it to exit.
    browser: Arc<RwLock<Browser>>,
    handler: JoinHandle<()>,
    tasks: Vec<JoinHandle<()>>,
    /// Adopts the pages the site opens (see [`Opened`]).
    opener: JoinHandle<()>,
    temp_profile: Option<PathBuf>,
    pub page: Arc<Page>,
    /// How requests are intercepted, set by `record` or `replay`; opened pages
    /// are intercepted the same way.
    interception: Arc<Mutex<Option<Interception>>>,
    /// Popups and new tabs opened so far; `goto` closes them.
    opened: Arc<Mutex<Vec<Page>>>,
    /// Requests in flight, by CDP request id.
    inflight: Arc<Mutex<HashMap<String, Inflight>>>,
    /// URLs of requests that may stay open by design (long-poll, media streams)
    /// and were still loading when a settle timed out. Later settles ignore them
    /// instead of waiting the full timeout every time.
    persistent: Mutex<HashSet<String>>,
    /// URLs of requests that failed to load, until `take_failed` drains them.
    failed: Arc<Mutex<Vec<String>>>,
}

/// A request the page is waiting for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Inflight {
    /// URL without query.
    url: String,
    /// XHR, fetch, media and the like may stay open on purpose (long-poll,
    /// streaming); documents, scripts, styles, images and fonts always finish,
    /// so one of those still loading is a slow server, not a stream.
    may_stay_open: bool,
}

impl Session {
    /// Launches the browser. Every document it loads sees a clock starting at
    /// `clock_ms` and a fixed random seed (see [`crate::determinism`]).
    pub async fn launch(opts: &BrowserOptions, clock_ms: Option<i64>) -> Result<Self> {
        Self::launch_unclassified(opts, clock_ms)
            .await
            .context(Failure::BrowserLaunch)
    }

    async fn launch_unclassified(opts: &BrowserOptions, clock_ms: Option<i64>) -> Result<Self> {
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

        let setup = PageSetup {
            determinism_js: page_determinism_js(clock_ms),
            headers: opts.headers.clone(),
        };
        let page = Arc::new(browser.new_page("about:blank").await?);
        setup.apply(&page).await?;
        let inflight: Arc<Mutex<HashMap<String, Inflight>>> = Arc::default();
        let failed: Arc<Mutex<Vec<String>>> = Arc::default();
        let tracking = track_inflight(&page, inflight.clone(), failed.clone()).await?;
        // Popups and new tabs are targets of their own, outside the page's
        // request interception. Auto-attaching at browser level pauses each new
        // target before it loads anything; `Opened` sets it up like the page,
        // then lets it run.
        let attached = browser.event_listener::<EventAttachedToTarget>().await?;
        browser
            .execute(
                SetAutoAttachParams::builder()
                    .auto_attach(true)
                    .wait_for_debugger_on_start(true)
                    .flatten(true)
                    .build()
                    .map_err(|e| anyhow!("setAutoAttach params: {e}"))?,
            )
            .await?;
        let browser = Arc::new(RwLock::new(browser));
        let interception: Arc<Mutex<Option<Interception>>> = Arc::default();
        let opened: Arc<Mutex<Vec<Page>>> = Arc::default();
        let opener = tokio::spawn(
            Opened {
                browser: browser.clone(),
                setup,
                interception: interception.clone(),
                inflight: inflight.clone(),
                failed: failed.clone(),
                pages: opened.clone(),
            }
            .run(attached),
        );

        Ok(Self {
            browser,
            handler,
            tasks: vec![tokio::spawn(tracking)],
            opener,
            temp_profile,
            page,
            interception,
            opened,
            inflight,
            persistent: Mutex::default(),
            failed,
        })
    }

    /// Records every response the page, and every page it opens, receives into `dir`.
    pub async fn record(&mut self, dir: ArchiveDir) -> Result<Recording> {
        let recording = Recording::default();
        self.record_streams(&recording).await?;
        self.intercept(Interception::Record {
            dir,
            sink: recording.clone(),
            seq: Arc::default(),
            slots: Arc::new(Semaphore::new(RECORD_CONCURRENCY)),
        })
        .await?;
        Ok(recording)
    }

    /// Records WebSocket messages and server-sent events from `Network` events
    /// (`Fetch` sees neither).
    async fn record_streams(&mut self, recording: &Recording) -> Result<()> {
        let mut created = self.page.event_listener::<EventWebSocketCreated>().await?;
        let mut requests = self.page.event_listener::<EventRequestWillBeSent>().await?;
        let mut sent = self
            .page
            .event_listener::<EventWebSocketFrameSent>()
            .await?;
        let mut received = self
            .page
            .event_listener::<EventWebSocketFrameReceived>()
            .await?;
        let mut events = self
            .page
            .event_listener::<EventEventSourceMessageReceived>()
            .await?;
        let log = recording.streams.clone();
        self.tasks.push(tokio::spawn(async move {
            loop {
                // `biased`: a connection is opened in the log before its messages
                // arrive (see `track_inflight`).
                tokio::select! {
                    biased;
                    Some(e) = created.next() => {
                        if let Ok(mut log) = log.lock() {
                            log.websocket_opened(e.request_id.inner(), &e.url);
                        }
                    }
                    Some(e) = requests.next() => {
                        if e.r#type == Some(ResourceType::EventSource)
                            && let Ok(mut log) = log.lock()
                        {
                            log.event_source_opened(e.request_id.inner(), &e.request.url);
                        }
                    }
                    Some(e) = sent.next() => {
                        if let Ok(mut log) = log.lock() {
                            let f = &e.response;
                            log.frame(e.request_id.inner(), *e.timestamp.inner(), true, f.opcode, &f.payload_data);
                        }
                    }
                    Some(e) = received.next() => {
                        if let Ok(mut log) = log.lock() {
                            let f = &e.response;
                            log.frame(e.request_id.inner(), *e.timestamp.inner(), false, f.opcode, &f.payload_data);
                        }
                    }
                    Some(e) = events.next() => {
                        if let Ok(mut log) = log.lock() {
                            let event = stream::Event {
                                event: e.event_name.clone(),
                                id: e.event_id.clone(),
                                data: e.data.clone(),
                            };
                            log.event(e.request_id.inner(), *e.timestamp.inner(), event);
                        }
                    }
                    else => break,
                }
            }
        }));
        Ok(())
    }

    /// Answers requests from the main page and its popups from the archive.
    /// An unrecorded request to a `never_finished` URL (without query) is held
    /// open, as the live server held it. With `streams` (`None`: the archive
    /// predates stream recording), `WebSocket` and `EventSource` play the
    /// recording back and a connection to an unrecorded URL is a miss.
    pub async fn replay(
        &mut self,
        dir: ArchiveDir,
        exchanges: Vec<Exchange>,
        never_finished: Vec<String>,
        streams: Option<&[Stream]>,
    ) -> Result<Misses> {
        let misses = Misses::default();
        if let Some(streams) = streams {
            self.replay_streams(streams, misses.clone()).await?;
        }
        self.intercept(Interception::Replay(Arc::new(Replayer {
            index: ReplayIndex::new(&exchanges),
            exchanges,
            dir,
            misses: misses.clone(),
            never_finished,
        })))
        .await?;
        Ok(misses)
    }

    /// Installs the stream replay script in every document; it reports
    /// connections to unrecorded URLs through a binding.
    async fn replay_streams(&mut self, streams: &[Stream], misses: Misses) -> Result<()> {
        let mut called = self.page.event_listener::<EventBindingCalled>().await?;
        self.page
            .execute(AddBindingParams::new(MISS_BINDING))
            .await?;
        self.page
            .execute(AddScriptToEvaluateOnNewDocumentParams::new(
                stream::replay_js(streams, OnMiss::Report),
            ))
            .await?;
        self.tasks.push(tokio::spawn(async move {
            #[derive(serde::Deserialize)]
            struct StreamMiss {
                kind: String,
                url: String,
            }
            while let Some(e) = called.next().await {
                if e.name != MISS_BINDING {
                    continue;
                }
                match serde_json::from_str::<StreamMiss>(&e.payload) {
                    Ok(m) => misses.push(Miss {
                        method: "GET".into(),
                        url: m.url,
                        resource_type: m.kind,
                    }),
                    Err(err) => eprintln!("stream miss {:?}: {err}", e.payload),
                }
            }
        }));
        Ok(())
    }

    /// Intercepts the page's requests, and those of pages opened from now on.
    async fn intercept(&mut self, how: Interception) -> Result<()> {
        let answering = how.start(self.page.clone()).await?;
        self.tasks.push(tokio::spawn(answering));
        if let Ok(mut current) = self.interception.lock() {
            *current = Some(how);
        }
        Ok(())
    }

    /// Waits until no request has been in flight for `quiet`, or `max` passes.
    /// At a timeout, open requests that may stay open by design (long-poll,
    /// streaming) are remembered and ignored from then on; slow ones of a kind
    /// that always finishes are reported and waited for again next time.
    pub async fn settle(&self, quiet: Duration, max: Duration) -> Vec<String> {
        let start = Instant::now();
        let mut idle_since = Instant::now();
        while start.elapsed() < max {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if self.pending().is_empty() {
                if idle_since.elapsed() >= quiet {
                    return Vec::new();
                }
            } else {
                idle_since = Instant::now();
            }
        }
        let (open, slow): (Vec<_>, Vec<_>) =
            self.pending().into_iter().partition(|r| r.may_stay_open);
        if let Ok(mut persistent) = self.persistent.lock() {
            for r in open {
                eprintln!("never finishes loading, ignored from now on: {}", r.url);
                persistent.insert(r.url);
            }
        }
        if let Some(first) = slow.first() {
            eprintln!(
                "{} resources still loading after {}s, not waited for (slow server? raise --settle-max-ms), e.g. {}",
                slow.len(),
                max.as_secs(),
                first.url
            );
        }
        slow.into_iter().map(|r| r.url).collect()
    }

    /// URLs (without query) learned as never finishing, sorted.
    pub fn never_finished(&self) -> Vec<String> {
        let mut urls: Vec<String> = self
            .persistent
            .lock()
            .map(|p| p.iter().cloned().collect())
            .unwrap_or_default();
        urls.sort();
        urls
    }

    /// Treats `urls` (without query) as never finishing from the start, so
    /// settle does not wait for them.
    pub fn expect_open(&self, urls: &[String]) {
        if let Ok(mut persistent) = self.persistent.lock() {
            persistent.extend(urls.iter().cloned());
        }
    }

    /// URLs of requests that failed to load since the last call.
    pub fn take_failed(&self) -> Vec<String> {
        self.failed
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }

    /// In-flight requests whose URL is not known to be persistent.
    fn pending(&self) -> Vec<Inflight> {
        let persistent = self
            .persistent
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default();
        self.inflight
            .lock()
            .map(|m| {
                m.values()
                    .filter(|r| !persistent.contains(&r.url))
                    .cloned()
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Deletes cookies and all storage (localStorage, IndexedDB, cache, ...) for
    /// the given origins, so the next page load starts from a clean slate.
    /// sessionStorage belongs to the tab, not the origin, so `clearDataForOrigin`
    /// leaves it; it is cleared per origin with `DOMStorage.clear`, which answers
    /// "Frame not found" when no frame of that origin is loaded (nothing to clear
    /// in the pages the tab shows).
    pub async fn clear_site_data(&self, origins: &[String]) -> Result<()> {
        if origins.is_empty() {
            return Ok(());
        }
        self.page
            .execute(ClearBrowserCookiesParams::default())
            .await?;
        for origin in origins {
            self.page
                .execute(ClearDataForOriginParams::new(origin.clone(), "all"))
                .await?;
            let session_storage = StorageId {
                security_origin: Some(origin.clone()),
                storage_key: None,
                is_local_storage: false,
            };
            let _ = self
                .page
                .execute(dom_storage::ClearParams::new(session_storage))
                .await;
        }
        Ok(())
    }

    pub async fn eval<T: DeserializeOwned>(&self, js: &str) -> Result<T> {
        let result = self.page.evaluate(js).await?;
        result.into_value().context("decode evaluate result")
    }

    /// Loads `url` with `Network.loadNetworkResource` in a helper `about:blank`
    /// tab of the same browser (same proxy and profile): the page's own
    /// Content-Security-Policy (`connect-src`) applies to that call in the
    /// page's frame, a blank tab has none. The tab is closed afterwards.
    /// Errors when the browser could not load the URL at all.
    pub async fn load_resource(&self, url: &str) -> Result<Loaded> {
        let tab = self.browser.read().await.new_page("about:blank").await?;
        let loaded = load_in(&tab, url).await;
        if let Err(e) = tab.close().await {
            eprintln!("close helper tab: {e:#}");
        }
        loaded
    }

    /// Full-page PNG of what the page shows now.
    pub async fn screenshot(&self) -> Result<Vec<u8>> {
        let params = ScreenshotParams::builder().full_page(true).build();
        Ok(self.page.screenshot(params).await?)
    }

    /// Loads `url` in the page. Popups and tabs opened earlier are closed first:
    /// the page starts as if it were the only tab.
    pub async fn goto(&self, url: &str) -> Result<()> {
        let opened = self
            .opened
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        for page in opened {
            // A popup that closed itself (the end of an OAuth flow) is gone already.
            let _ = page.close().await;
        }
        if let Ok(mut map) = self.inflight.lock() {
            map.clear();
        }
        self.page.goto(url).await?;
        Ok(())
    }

    /// Blocks until the user closes the browser window. Pages opened meanwhile
    /// are still adopted, so the browser is checked for exit, not waited on.
    pub async fn wait_closed(mut self) -> Result<()> {
        let waited = loop {
            match self.browser.write().await.try_wait() {
                Ok(None) => {}
                done => break done,
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        self.release();
        waited.map(|_| ()).map_err(Into::into)
    }

    pub async fn close(mut self) -> Result<()> {
        let mut browser = self.browser.write().await;
        let closed = browser.close().await;
        let _ = browser.wait().await;
        drop(browser);
        self.release();
        closed.map(|_| ()).map_err(Into::into)
    }

    /// Stops background tasks and deletes the temporary profile, once the browser is gone.
    fn release(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        self.opener.abort();
        self.handler.abort();
        if let Some(p) = &self.temp_profile {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

impl Drop for Session {
    /// A session dropped without `close` (a cancelled MCP tool call) kills the
    /// browser and waits briefly for it to exit, so it stops writing to the
    /// temporary profile before `release` deletes it.
    fn drop(&mut self) {
        // The adopting task may hold the browser for a moment; once aborted it lets go.
        self.opener.abort();
        let mut browser = None;
        for _ in 0..100 {
            browser = self.browser.try_write().ok();
            if browser.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(child) = browser.as_mut().and_then(|b| b.get_mut_child()) {
            let child = child.as_mut_inner();
            if matches!(child.try_wait(), Ok(None)) && child.start_kill().is_ok() {
                for _ in 0..100 {
                    if !matches!(child.try_wait(), Ok(None)) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        drop(browser);
        self.release();
    }
}

/// `Network.loadNetworkResource` of `url` in `page`'s main frame, read to the end.
async fn load_in(page: &Page, url: &str) -> Result<Loaded> {
    let frame = page
        .mainframe()
        .await?
        .context("helper tab has no main frame")?;
    let params = LoadNetworkResourceParams::builder()
        .frame_id(frame)
        .url(url)
        .options(LoadNetworkResourceOptions::new(true, true))
        .build()
        .map_err(|e| anyhow!("loadNetworkResource params: {e}"))?;
    let resource = page.execute(params).await?.result.resource;
    let (true, Some(stream)) = (resource.success, resource.stream) else {
        anyhow::bail!(
            "load failed: {}",
            resource
                .net_error_name
                .unwrap_or_else(|| "no stream".into())
        );
    };
    let mut body = Vec::new();
    let read: Result<()> = loop {
        let chunk = match page.execute(io::ReadParams::new(stream.clone())).await {
            Ok(c) => c.result,
            Err(e) => break Err(e.into()),
        };
        if chunk.base64_encoded.unwrap_or(false) {
            match BASE64_STANDARD.decode(&chunk.data) {
                Ok(bytes) => body.extend(bytes),
                Err(e) => break Err(e.into()),
            }
        } else {
            body.extend(chunk.data.into_bytes());
        }
        if chunk.eof {
            break Ok(());
        }
    };
    let closed = page.execute(io::CloseParams::new(stream)).await;
    read?;
    closed?;
    let headers = resource
        .headers
        .and_then(|h| h.inner().as_object().cloned())
        .into_iter()
        .flatten()
        .map(|(k, v)| (k, v.as_str().map_or_else(|| v.to_string(), str::to_string)))
        .collect();
    Ok(Loaded {
        // HTTP status codes are small integers; CDP sends them as a double.
        status: resource.http_status_code.map_or(0, |s| s as i64),
        headers,
        body,
    })
}

/// A response loaded by [`Session::load_resource`].
#[derive(Debug)]
pub struct Loaded {
    pub status: i64,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Exchanges recorded so far, shared with the recording task.
#[derive(Debug, Clone, Default)]
pub struct Recording {
    exchanges: Arc<Mutex<Vec<(u64, Exchange)>>>,
    /// Every exchange pushed since the last `take_log`, duplicates included.
    log: Arc<Mutex<Vec<(u64, RequestRef)>>>,
    streams: Arc<Mutex<StreamLog>>,
}

impl Recording {
    pub fn snapshot(&self) -> Vec<Exchange> {
        self.exchanges
            .lock()
            .map(|v| v.iter().map(|(_, e)| e.clone()).collect())
            .unwrap_or_default()
    }
    /// WebSocket and EventSource connections recorded so far.
    pub fn streams(&self) -> Vec<Stream> {
        self.streams
            .lock()
            .map(|log| log.streams())
            .unwrap_or_default()
    }
    /// Origins of everything recorded so far.
    pub fn origins(&self) -> Vec<String> {
        self.exchanges
            .lock()
            .map(|v| origins_of(v.iter().map(|(_, e)| e.url.as_str())))
            .unwrap_or_default()
    }
    /// Drains the requests of every exchange pushed since the last call, in
    /// event order, including ones `push` deduplicated out of the archive.
    pub fn take_log(&self) -> Vec<RequestRef> {
        let mut log = self
            .log
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        log.sort_by_key(|(seq, _)| *seq);
        log.into_iter().map(|(_, r)| r).collect()
    }
    /// Records a GET of `url` that wret loaded itself, outside the page's
    /// traffic (`resource_type` "Other"), after everything recorded so far.
    pub fn record_external(&self, dir: &ArchiveDir, url: &str, loaded: &Loaded) -> Result<()> {
        let body = dir.put_body(&loaded.body)?;
        self.push(
            u64::MAX,
            Exchange {
                method: "GET".into(),
                url: url.into(),
                resource_type: "Other".into(),
                variant: None,
                request_body: None,
                request_headers: Vec::new(),
                status: loaded.status,
                headers: loaded.headers.clone(),
                body: Some(body),
            },
        );
        Ok(())
    }
    /// Inserts the exchange at its place in event order (`seq`). Of two equal
    /// exchanges (same request, same response; headers are ignored: `Date` and
    /// friends change on every response) only the earlier one is kept.
    fn push(&self, seq: u64, ex: Exchange) {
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
        if let Ok(mut log) = self.log.lock() {
            log.push((seq, RequestRef::of(&ex)));
        }
        let Ok(mut v) = self.exchanges.lock() else {
            return;
        };
        if let Some(at) = v.iter().position(|(_, o)| same(o)) {
            if v[at].0 < seq {
                return;
            }
            v.remove(at);
        }
        let at = v.partition_point(|(s, _)| *s < seq);
        v.insert(at, (seq, ex));
    }
}

/// A request the archive could not answer during replay.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct Miss {
    pub method: String,
    pub url: String,
    pub resource_type: String,
}

#[derive(Debug, Clone, Default)]
pub struct Misses {
    list: Arc<Mutex<Vec<Miss>>>,
    body_differs: Arc<Mutex<usize>>,
    /// Requests held open because the live site never answered them; kept for
    /// the whole run (`take` does not drain them).
    held_open: Arc<Mutex<Vec<Miss>>>,
}

impl Misses {
    pub fn take(&self) -> Vec<Miss> {
        self.list
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }
    /// Requests held open so far, each once, in arrival order.
    pub fn held_open(&self) -> Vec<Miss> {
        self.held_open.lock().map(|v| v.clone()).unwrap_or_default()
    }
    pub fn body_differs(&self) -> usize {
        self.body_differs.lock().map(|n| *n).unwrap_or(0)
    }
    fn push(&self, m: Miss) {
        if let Ok(mut v) = self.list.lock() {
            v.push(m);
        }
    }
    fn note_held_open(&self, m: Miss) {
        if let Ok(mut v) = self.held_open.lock()
            && !v.contains(&m)
        {
            v.push(m);
        }
    }
    fn note_body_differs(&self) {
        if let Ok(mut n) = self.body_differs.lock() {
            *n += 1;
        }
    }
}

/// What every page gets before its first document runs: the main page at
/// launch, popups and new tabs when they open.
#[derive(Debug, Clone)]
struct PageSetup {
    determinism_js: String,
    headers: Vec<(String, String)>,
}

impl PageSetup {
    async fn apply(&self, page: &Page) -> Result<()> {
        // Service workers fetch outside the page's interception; bypass them so
        // every request is seen by record and replay.
        page.execute(SetBypassServiceWorkerParams::new(true))
            .await?;
        // A cached resource comes back as a bodiless 304, which cannot be replayed.
        page.execute(SetCacheDisabledParams::new(true)).await?;
        page.execute(AddScriptToEvaluateOnNewDocumentParams::new(
            self.determinism_js.clone(),
        ))
        .await?;
        if !self.headers.is_empty() {
            let map: serde_json::Map<String, serde_json::Value> = self
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                .collect();
            page.execute(SetExtraHttpHeadersParams::new(Headers::new(map)))
                .await?;
        }
        Ok(())
    }
}

/// Subscribes to `page`'s network events and returns the loop that keeps
/// `inflight` (requests the page waits for) and `failed` up to date.
async fn track_inflight(
    page: &Page,
    inflight: Arc<Mutex<HashMap<String, Inflight>>>,
    failed_urls: Arc<Mutex<Vec<String>>>,
) -> Result<impl Future<Output = ()> + Send + 'static> {
    let mut sent = page.event_listener::<EventRequestWillBeSent>().await?;
    let mut done = page.event_listener::<EventLoadingFinished>().await?;
    let mut failed = page.event_listener::<EventLoadingFailed>().await?;
    Ok(async move {
        loop {
            // `biased`: the three listeners are separate channels. Events are
            // queued in protocol order, so draining `sent` first guarantees a
            // request is added before its finish removes it; a random pick
            // could remove first and leave the request "in flight" forever.
            let (id, started) = tokio::select! {
                biased;
                Some(e) = sent.next() => {
                    // Streams never finish loading; they are not part of "settled".
                    let streaming = matches!(e.r#type, Some(ResourceType::EventSource | ResourceType::WebSocket));
                    let finite = matches!(e.r#type, Some(ResourceType::Document | ResourceType::Script | ResourceType::Stylesheet | ResourceType::Image | ResourceType::Font));
                    let request = Inflight { url: strip_query(&e.request.url), may_stay_open: !finite };
                    (e.request_id.inner().clone(), (!streaming).then_some(request))
                }
                Some(e) = done.next() => (e.request_id.inner().clone(), None),
                Some(e) = failed.next() => {
                    let id = e.request_id.inner().clone();
                    let url = inflight
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&id).map(|r| r.url.clone()));
                    // ERR_ABORTED (a navigation cutting off requests) is not a failure.
                    if e.canceled != Some(true)
                        && let (Some(url), Ok(mut list)) = (url, failed_urls.lock())
                    {
                        list.push(url);
                    }
                    (id, None)
                }
                else => break,
            };
            if let Ok(mut map) = inflight.lock() {
                match started {
                    Some(request) => map.insert(id, request),
                    None => map.remove(&id),
                };
            }
        }
    })
}

/// How a page's requests are intercepted; the same for the main page and the
/// pages it opens, so one recording (in one event order) or one archive
/// covers them all.
#[derive(Clone)]
enum Interception {
    Record {
        dir: ArchiveDir,
        sink: Recording,
        /// Taken on arrival, across all pages: the recording's event order.
        seq: Arc<AtomicU64>,
        slots: Arc<Semaphore>,
    },
    Replay(Arc<Replayer>),
}

impl Interception {
    /// Enables `Fetch` on `page` and returns the loop answering its paused requests.
    async fn start(&self, page: Arc<Page>) -> Result<impl Future<Output = ()> + Send + 'static> {
        let mut paused = page.event_listener::<EventRequestPaused>().await?;
        let mut pattern = RequestPattern::builder().url_pattern("*");
        if matches!(self, Self::Record { .. }) {
            pattern = pattern.request_stage(RequestStage::Response);
        }
        page.execute(
            fetch::EnableParams::builder()
                .pattern(pattern.build())
                .build(),
        )
        .await?;
        let how = self.clone();
        Ok(async move {
            match how {
                // A media-heavy page pauses hundreds of responses at once and a
                // large video body can take longer than the CDP timeout, so each
                // response is handled on its own (a slow one blocks no other).
                // The sequence number keeps the recording in the browser's event
                // order, which decides which response replay serves first.
                Interception::Record {
                    dir,
                    sink,
                    seq,
                    slots,
                } => {
                    while let Some(event) = paused.next().await {
                        let seq = seq.fetch_add(1, Ordering::SeqCst) + 1;
                        let Ok(slot) = slots.clone().acquire_owned().await else {
                            break;
                        };
                        let (page, dir, sink) = (page.clone(), dir.clone(), sink.clone());
                        tokio::spawn(async move {
                            match record_one(&page, &dir, &event).await {
                                Ok(Some(exchange)) => sink.push(seq, exchange),
                                Ok(None) => {}
                                Err(e) => eprintln!("record {}: {e:#}", event.request.url),
                            }
                            if let Err(e) = page
                                .execute(ContinueRequestParams::new(event.request_id.clone()))
                                .await
                            {
                                eprintln!("continue {}: {e:#}", event.request.url);
                            }
                            drop(slot);
                        });
                    }
                }
                Interception::Replay(replayer) => {
                    while let Some(event) = paused.next().await {
                        replayer.answer(&page, &event).await;
                    }
                }
            }
        })
    }
}

/// Adopts the pages the site opens (`window.open`, `target=_blank`, OAuth
/// popups): each is paused at its start by the browser-level auto-attach, gets
/// the page's setup, its network tracking and the current interception, then
/// runs. Targets nobody opened (wret's own helper tabs, service workers) are
/// let go untouched.
struct Opened {
    browser: Arc<RwLock<Browser>>,
    setup: PageSetup,
    interception: Arc<Mutex<Option<Interception>>>,
    inflight: Arc<Mutex<HashMap<String, Inflight>>>,
    failed: Arc<Mutex<Vec<String>>>,
    pages: Arc<Mutex<Vec<Page>>>,
}

impl Opened {
    async fn run(
        self,
        mut attached: impl futures::Stream<Item = Arc<EventAttachedToTarget>> + Unpin,
    ) {
        // Dropped with this task: the opened pages' loops stop with it.
        let mut loops = JoinSet::new();
        while let Some(event) = attached.next().await {
            eprintln!(
                "DEBUG attached type={} opener={:?} waiting={} session={:?} url={}",
                event.target_info.r#type,
                event.target_info.opener_id,
                event.waiting_for_debugger,
                event.session_id,
                event.target_info.url
            );
            let opened =
                event.target_info.r#type == "page" && event.target_info.opener_id.is_some();
            // Settle waits while the page is set up: its requests start only after.
            let marker = format!("target:{}", event.target_info.target_id.inner());
            if let (true, Ok(mut map)) = (opened, self.inflight.lock()) {
                let url = strip_query(&event.target_info.url);
                map.insert(
                    marker.clone(),
                    Inflight {
                        url,
                        may_stay_open: false,
                    },
                );
            }
            let adopted = if opened {
                match self.adopt(&event, &mut loops).await {
                    Ok(page) => Some(page),
                    Err(e) => {
                        eprintln!("opened page {}: {e:#}", event.target_info.url);
                        None
                    }
                }
            } else {
                None
            };
            // Our auto-attach session holds the new target paused until it is
            // told to run, or until it detaches. If the page handle uses that
            // very session, keep it and run; otherwise detach it.
            let resumed = match &adopted {
                Some(page) if page.session_id() == &event.session_id => page
                    .execute(RunIfWaitingForDebuggerParams::default())
                    .await
                    .map(|_| ()),
                _ => self
                    .browser
                    .read()
                    .await
                    .execute(
                        DetachFromTargetParams::builder()
                            .session_id(event.session_id.clone())
                            .build(),
                    )
                    .await
                    .map(|_| ()),
            };
            eprintln!(
                "DEBUG resumed {:?} adopted_session={:?}",
                resumed.as_ref().err().map(|e| e.to_string()),
                adopted.as_ref().map(|p| p.session_id().clone())
            );
            if let Err(e) = resumed {
                eprintln!("resume {}: {e:#}", event.target_info.url);
            }
            if let Ok(mut map) = self.inflight.lock() {
                map.remove(&marker);
            }
            if let (Some(page), Ok(mut pages)) = (adopted, self.pages.lock()) {
                pages.push(page);
            }
        }
    }

    /// Sets up an opened page while it is paused, before its document loads.
    async fn adopt(&self, event: &EventAttachedToTarget, loops: &mut JoinSet<()>) -> Result<Page> {
        let page = self.page_of(event).await?;
        // The handle may use a session the browser library attached on its
        // own, where nothing is enabled yet.
        page.execute(network::EnableParams::default()).await?;
        self.setup.apply(&page).await?;
        loops.spawn(track_inflight(&page, self.inflight.clone(), self.failed.clone()).await?);
        let how = self.interception.lock().ok().and_then(|h| h.clone());
        if let Some(how) = how {
            loops.spawn(how.start(Arc::new(page.clone())).await?);
        }
        Ok(page)
    }

    /// The browser library's handle for the attached target, once it knows the target.
    async fn page_of(&self, event: &EventAttachedToTarget) -> Result<Page> {
        let target = event.target_info.target_id.clone();
        for _ in 0..100 {
            if let Ok(page) = self.browser.read().await.get_page(target.clone()).await {
                return Ok(page);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::bail!("no page handle for target {target:?} after 5s")
    }
}

/// Paused responses whose bodies are fetched at the same time while recording.
const RECORD_CONCURRENCY: usize = 32;

/// The exchange for one paused response, or `None` when there is nothing to replay.
async fn record_one(
    page: &Page,
    dir: &ArchiveDir,
    event: &EventRequestPaused,
) -> Result<Option<Exchange>> {
    let req = &event.request;
    let status = event.response_status_code.unwrap_or(0);
    if event.response_error_reason.is_some() || status == 0 || status == 304 {
        return Ok(None); // network failure or cache revalidation: nothing to replay
    }
    let headers: Vec<(String, String)> = event
        .response_headers
        .iter()
        .flatten()
        .map(|h| (h.name.clone(), h.value.clone()))
        .collect();
    if is_event_stream(&headers) {
        // The body never ends (reading it would hold the stream until the CDP
        // timeout); an EventSource's events are recorded as a stream
        // (`record_streams`). `Fetch` does not label the response `EventSource`.
        return Ok(None);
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
    Ok(Some(Exchange {
        method: req.method.clone(),
        url: req.url.clone(),
        resource_type: format!("{:?}", event.resource_type),
        variant: request_variant(&request_headers(req)),
        request_body,
        request_headers: request_headers(req),
        status,
        headers,
        body,
    }))
}

/// A `text/event-stream` response: server-sent events, a body that never ends.
fn is_event_stream(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("content-type")
            && v.trim_start()
                .get(..17)
                .is_some_and(|p| p.eq_ignore_ascii_case("text/event-stream"))
    })
}

/// Answers paused requests from the archive.
struct Replayer {
    index: ReplayIndex,
    exchanges: Vec<Exchange>,
    dir: ArchiveDir,
    misses: Misses,
    /// URLs (without query) the live site never answered during capture.
    never_finished: Vec<String>,
}

/// A response to send back to the page.
struct Reply {
    status: i64,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

impl Replayer {
    async fn answer(&self, page: &Page, event: &EventRequestPaused) {
        let req = &event.request;
        let headers = request_headers(req);
        let key = RequestKey::new(
            &req.method,
            &req.url,
            request_variant(&headers),
            request_body(req).map(|b| sha256_hex(&b)),
        );
        let range = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("range"))
            .and_then(|(_, v)| parse_range(v));
        let found = self.index.lookup(&key);
        if matches!(found, Some(Match::BodyDiffers(_))) {
            self.misses.note_body_differs();
        }
        let reply = match range {
            Some(r) => self.range_reply(&key, r),
            None => found
                .map(|m| self.full_reply(&self.exchanges[m.index()]))
                .transpose(),
        };
        let miss = || Miss {
            method: req.method.clone(),
            url: req.url.clone(),
            resource_type: format!("{:?}", event.resource_type),
        };
        let sent = match reply {
            Ok(Some(reply)) => fulfill(page, event, reply).await,
            // Left paused: the page waits on it as it waited on the live server.
            Ok(None) if held_open(&req.url, &self.never_finished) => {
                self.misses.note_held_open(miss());
                Ok(())
            }
            Ok(None) => {
                self.misses.push(miss());
                fail(page, event).await
            }
            // A reply that cannot be built must still release the request, or the page hangs.
            Err(e) => {
                eprintln!("replay {}: {e:#}", req.url);
                fail(page, event).await
            }
        };
        if let Err(e) = sent {
            eprintln!("replay {}: {e:#}", req.url);
        }
    }

    fn full_reply(&self, ex: &Exchange) -> Result<Reply> {
        let body = ex.body.as_deref().map(|h| self.dir.body(h)).transpose()?;
        Ok(Reply {
            status: ex.status,
            headers: ex.headers.clone(),
            body,
        })
    }

    /// Cuts the requested bytes out of any recording (200 or 206) that holds them.
    fn range_reply(
        &self,
        key: &RequestKey,
        range: crate::archive::ByteRange,
    ) -> Result<Option<Reply>> {
        for &i in self.index.candidates(key) {
            let ex = &self.exchanges[i];
            let Some(hash) = &ex.body else { continue };
            if let Some(part) = range_reply(range, ex, &self.dir.body(hash)?) {
                return Ok(Some(Reply {
                    status: 206,
                    headers: part.headers,
                    body: Some(part.body),
                }));
            }
        }
        Ok(None)
    }
}

async fn fulfill(page: &Page, event: &EventRequestPaused, reply: Reply) -> Result<()> {
    let mut params = FulfillRequestParams::new(event.request_id.clone(), reply.status);
    params.response_headers = Some(
        reply
            .headers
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
    if let Some(body) = reply.body {
        params.body = Some(BASE64_STANDARD.encode(body).into());
    }
    page.execute(params).await?;
    Ok(())
}

async fn fail(page: &Page, event: &EventRequestPaused) -> Result<()> {
    page.execute(FailRequestParams::new(
        event.request_id.clone(),
        ErrorReason::InternetDisconnected,
    ))
    .await?;
    Ok(())
}

/// Whether replay holds an unrecorded request to `url` open: the live site
/// never answered its URL (without query) during capture.
fn held_open(url: &str, never_finished: &[String]) -> bool {
    never_finished.contains(&strip_query(url))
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

/// Chromium switches, written WITHOUT the leading `--`: chromiumoxide adds it
/// (`"fingerprint=1"` becomes `--fingerprint=1`; `"--x"` would become `----x`,
/// which Chromium silently ignores).
fn launch_args(opts: &BrowserOptions) -> Vec<String> {
    let mut args = vec![
        "no-first-run".to_string(),
        "no-default-browser-check".to_string(),
        "password-store=basic".to_string(),
        "use-mock-keychain".to_string(),
        "disable-background-timer-throttling".to_string(),
        "disable-backgrounding-occluded-windows".to_string(),
        "disable-renderer-backgrounding".to_string(),
        // Keep cross-site iframes in the page's process: request interception is
        // set up on the page, so out-of-process iframes would bypass record and replay.
        "disable-site-isolation-trials".to_string(),
        "disable-features=IsolateOrigins,site-per-process".to_string(),
        // Clicks are run by script, not by a user gesture: without this,
        // `window.open` from a click handler is blocked and no popup opens.
        "disable-popup-blocking".to_string(),
        format!("fingerprint={}", 10_000 + nanos() % 90_000),
    ];
    if opts.no_sandbox {
        args.push("no-sandbox".to_string());
    }
    if cfg!(target_os = "macos") {
        args.push("fingerprint-platform=macos".to_string());
    }
    if let Some(p) = &opts.proxy {
        args.push(format!("proxy-server={p}"));
    }
    if let Some(ua) = &opts.user_agent {
        args.push(format!("user-agent={ua}"));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(url: &str, body: &str) -> Exchange {
        Exchange {
            method: "GET".into(),
            url: url.into(),
            resource_type: "Fetch".into(),
            variant: None,
            request_body: None,
            request_headers: vec![],
            status: 200,
            headers: vec![],
            body: Some(body.into()),
        }
    }

    #[test]
    fn take_log_keeps_duplicates_in_seq_order() {
        let rec = Recording::default();
        rec.push(2, exchange("http://h/a", "x"));
        rec.push(1, exchange("http://h/b", "y"));
        rec.push(3, exchange("http://h/a", "x"));
        let kept: Vec<String> = rec.snapshot().into_iter().map(|e| e.url).collect();
        assert_eq!(kept, ["http://h/b", "http://h/a"]);
        let log: Vec<String> = rec.take_log().into_iter().map(|r| r.url).collect();
        assert_eq!(log, ["http://h/b", "http://h/a", "http://h/a"]);
        assert!(rec.take_log().is_empty());
    }

    #[test]
    fn held_open_matches_never_finished_urls_without_query() {
        let never = vec!["http://h/poll".to_string()];
        assert!(held_open("http://h/poll?since=3", &never));
        assert!(held_open("http://h/poll", &never));
        assert!(!held_open("http://h/poll2", &never));
        assert!(!held_open("http://h/other?x=http://h/poll", &never));
        assert!(!held_open("http://h/poll", &[]));
    }

    #[test]
    fn held_open_requests_are_kept_once_and_survive_take() {
        let misses = Misses::default();
        let m = |url: &str| Miss {
            method: "GET".into(),
            url: url.into(),
            resource_type: "Fetch".into(),
        };
        misses.note_held_open(m("http://h/poll?a=1"));
        misses.note_held_open(m("http://h/poll?a=1"));
        misses.note_held_open(m("http://h/poll?a=2"));
        misses.take();
        assert_eq!(
            misses.held_open(),
            [m("http://h/poll?a=1"), m("http://h/poll?a=2")]
        );
    }

    #[test]
    fn launch_args_carry_no_dashes_because_chromiumoxide_adds_them() {
        let opts = BrowserOptions {
            proxy: Some("socks5://h:1".into()),
            user_agent: Some("UA".into()),
            ..BrowserOptions::default()
        };
        let args = launch_args(&opts);
        assert!(args.iter().all(|a| !a.starts_with('-')), "{args:?}");
        assert!(args.contains(&"proxy-server=socks5://h:1".to_string()));
        assert!(args.contains(&"user-agent=UA".to_string()));
    }
}
