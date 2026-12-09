//! `wret capture`: explore a live site in CloakBrowser, record all traffic and
//! the state graph.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, IsTerminal};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use regex::Regex;
use serde::Serialize;
use url::Url;

use crate::archive::{Archive, ArchiveDir, CaptureReport, Exchange, FORMAT, RequestRef};
use crate::browser::{BrowserOptions, Recording, Session};
use crate::failure::Failure;
use crate::filter::{Scope, UrlFilter};
use crate::graph::{Action, Graph, StateId};
use crate::probe::{self, Settle};
use crate::sourcemap;

/// Clicks skipped by default: labels that usually change data on the server.
const DANGEROUS_LABEL: &str = r"(?i)\b(delete|remove|log ?out|sign ?out|unsubscribe|deactivate|cancel (account|subscription)|pay|purchase|buy|checkout|place order|submit|send)\b|xóa|đăng xuất|thanh toán|mua";

#[derive(Debug, Clone)]
pub struct Limits {
    pub max_states: usize,
    pub max_depth: usize,
    pub max_actions: usize,
    pub delay: Duration,
    pub settle: Settle,
    /// Also click data-changing labels and submit POST forms and forms with
    /// such labels.
    pub click_everything: bool,
    /// `--fill NAME=VALUE`: the value typed into fields with that `name` or `id`.
    pub fill: Vec<(String, String)>,
    /// Save a full-page PNG of every new state.
    pub screenshots: bool,
    pub sourcemaps: SourceMaps,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_states: 50,
            max_depth: 5,
            max_actions: 30,
            delay: Duration::from_millis(250),
            settle: Settle::default(),
            click_everything: false,
            fill: Vec::new(),
            screenshots: true,
            sourcemaps: SourceMaps::InScope,
        }
    }
}

/// Called once per new state with its id and URL (MCP progress notifications).
pub type OnState<'a> = &'a (dyn Fn(StateId, &str) + Send + Sync);

/// Which source maps capture fetches after exploring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceMaps {
    Off,
    /// Maps of scripts and stylesheets the exploration scope allows.
    InScope,
    /// Maps of every recorded script and stylesheet, third parties included.
    All,
}

#[derive(Serialize)]
pub struct Summary {
    pub states: usize,
    pub edges: usize,
    pub exchanges: usize,
    pub report: CaptureReport,
}

const LOGIN_PROMPT: &str =
    "log in in the browser window if the site needs it, then press Enter here to start exploring";

/// A person can log in only with a visible window, a profile that keeps the
/// login, and a terminal to press Enter in; agents and CI never wait.
fn should_wait_for_login(headed: bool, has_profile_dir: bool, stdin_is_tty: bool) -> bool {
    headed && has_profile_dir && stdin_is_tty
}

/// Resolves after one line (or EOF) on stdin. The read runs on a detached
/// thread so Ctrl-C can end capture while it is still blocked.
async fn wait_for_enter() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::stdin().lock().read_line(&mut line);
        let _ = tx.send(());
    });
    let _ = rx.await;
}

pub async fn run(
    root: &Url,
    out: &Path,
    filter: UrlFilter,
    browser: &BrowserOptions,
    limits: Limits,
    on_state: OnState<'_>,
) -> Result<Summary> {
    let dir = ArchiveDir::create(out)?;
    let clock_ms = now_ms();
    let mut session = Session::launch(browser, Some(clock_ms)).await?;
    // Log in before recording starts: the archive then holds the logged-in
    // page as the first recording of every request, and no login traffic.
    let interrupted = if should_wait_for_login(
        browser.headed,
        browser.profile_dir.is_some(),
        std::io::stdin().is_terminal(),
    ) {
        let login = async {
            session.goto(root.as_str()).await?;
            eprintln!("{LOGIN_PROMPT}");
            wait_for_enter().await;
            anyhow::Ok(())
        };
        tokio::select! {
            r = login => r.map(|()| false),
            _ = tokio::signal::ctrl_c() => Ok(true),
        }
    } else {
        Ok(false)
    };
    match interrupted {
        Ok(false) => {}
        Ok(true) => {
            session.close().await?;
            anyhow::bail!("interrupted before exploring: nothing captured");
        }
        Err(e) => {
            let _ = session.close().await;
            return Err(e);
        }
    }
    let recording = session.record(dir.clone()).await?;
    let mut explorer = Explorer {
        session: &session,
        dir: dir.clone(),
        recording: recording.clone(),
        root_url: root.to_string(),
        clock_ms,
        // A persistent profile carries the user's login: never wipe it.
        clean_navigation: browser.profile_dir.is_none(),
        filter,
        limits: limits.clone(),
        danger: Regex::new(DANGEROUS_LABEL).context("danger regex")?,
        graph: Graph::default(),
        paths: Vec::new(),
        depth: Vec::new(),
        nav_cache: HashMap::new(),
        clicked_links: HashSet::new(),
        at: None,
        report: CaptureReport::default(),
        on_state,
    };
    let explored = tokio::select! {
        r = explorer.explore(root) => r,
        _ = tokio::signal::ctrl_c() => {
            eprintln!("interrupted: saving what was captured so far");
            Ok(())
        }
    };
    let fetched = explorer.fetch_sourcemaps().await;
    let graph = std::mem::take(&mut explorer.graph);
    let mut report = std::mem::take(&mut explorer.report);
    // Let the last responses land before saving.
    report
        .slow
        .extend(session.settle(limits.settle.quiet, limits.settle.max).await);
    report.failed.extend(session.take_failed());
    report.slow = dedup(report.slow);
    report.failed = dedup(report.failed);
    report.excluded = dedup(report.excluded);
    report.never_finished = session.never_finished();
    let archive = Archive {
        format: FORMAT,
        root_url: root.to_string(),
        clock_ms: Some(clock_ms),
        exchanges: relabel_maps(recording.snapshot(), &fetched),
        streams: recording.streams(),
        report: Some(report.clone()),
    };
    dir.save(&archive, &graph)?;
    session.close().await?;
    explored?;
    Ok(Summary {
        states: graph.states.len(),
        edges: graph.edges.len(),
        exchanges: archive.exchanges.len(),
        report,
    })
}

struct Explorer<'a> {
    session: &'a Session,
    dir: ArchiveDir,
    recording: Recording,
    root_url: String,
    clock_ms: i64,
    /// Delete cookies and storage before each navigation (see `probe::perform`).
    clean_navigation: bool,
    filter: UrlFilter,
    limits: Limits,
    danger: Regex,
    graph: Graph,
    /// Actions that reach each state from a fresh tab.
    paths: Vec<Vec<Action>>,
    depth: Vec<usize>,
    /// Navigate targets already visited: URL -> state it produced.
    /// and the requests that first load triggered.
    nav_cache: HashMap<String, (StateId, Vec<RequestRef>)>,
    /// Link targets already followed by clicking.
    clicked_links: HashSet<String>,
    on_state: OnState<'a>,
    /// State the tab is in right now, if known.
    at: Option<StateId>,
    report: CaptureReport,
}

impl Explorer<'_> {
    async fn explore(&mut self, root: &Url) -> Result<()> {
        let start = Action::Navigate {
            url: root.to_string(),
        };
        let first = self
            .step(None, &start)
            .await?
            .map(|(id, _)| id)
            .context("root page is outside the capture scope or failed to load")
            .context(Failure::RootUnreachable)?;
        self.paths.push(vec![start]);
        self.depth.push(0);
        let mut queue = VecDeque::from([first]);
        while let Some(state) = queue.pop_front() {
            if self.depth[state] >= self.limits.max_depth {
                continue;
            }
            for action in self.actions_from(state).await? {
                if let Some((to, true)) = self.transition(state, &action).await? {
                    queue.push_back(to);
                    self.save_progress()?;
                }
                if self.report.hit_state_limit {
                    return Ok(());
                }
                tokio::time::sleep(self.limits.delay).await;
            }
        }
        Ok(())
    }

    /// Fetches, from the page, the source maps that recorded scripts and
    /// stylesheets reference and that are not recorded yet, so the recording
    /// picks them up; maps the page could not fetch are loaded through CDP
    /// instead. Maps still not recorded go to `sourcemaps_missing`.
    /// Returns the URLs fetched.
    async fn fetch_sourcemaps(&mut self) -> Vec<String> {
        if self.limits.sourcemaps == SourceMaps::Off {
            return Vec::new();
        }
        let recorded = self.recording.snapshot();
        let wanted = self.wanted_maps(&recorded);
        if wanted.is_empty() {
            return wanted;
        }
        eprintln!("fetching {} source maps", wanted.len());
        let js = format!(
            "Promise.all({}.map(u => fetch(u, {{mode: 'no-cors'}}).then(() => true, () => false)))",
            serde_json::to_string(&wanted).unwrap_or_default()
        );
        if let Err(e) = self.session.eval::<Vec<bool>>(&js).await {
            eprintln!("fetch source maps: {e:#}");
        }
        let settle = self.limits.settle;
        let slow = self.session.settle(settle.quiet, settle.max).await;
        self.report.slow.extend(slow);
        let in_page: HashSet<String> = held(&self.recording.snapshot())
            .into_iter()
            .map(str::to_string)
            .collect();
        for url in &wanted {
            if in_page.contains(url) {
                eprintln!("source map recorded (in-page fetch): {url}");
                continue;
            }
            // The page's CSP (connect-src) or the document the tab ended on can
            // block the in-page fetch; a blank helper tab has neither.
            match self.load_map(url).await {
                Ok(status) => {
                    eprintln!("source map recorded (loadNetworkResource, {status}): {url}");
                }
                Err(e) => {
                    eprintln!("source map missing: {url}: {e:#}");
                    self.report.sourcemaps_missing.push(url.clone());
                }
            }
        }
        wanted
    }

    /// Loads one map outside the page and records it unless the recording
    /// already caught it. Errors unless the load answered 2xx.
    async fn load_map(&self, url: &str) -> Result<i64> {
        let loaded = self.session.load_resource(url).await?;
        if !held(&self.recording.snapshot()).contains(url) {
            self.recording.record_external(&self.dir, url, &loaded)?;
        }
        anyhow::ensure!(
            (200..300).contains(&loaded.status),
            "HTTP {}",
            loaded.status
        );
        Ok(loaded.status)
    }

    /// External map URLs referenced by recorded scripts and stylesheets (in
    /// scope unless `SourceMaps::All`) that the recording does not hold.
    fn wanted_maps(&self, recorded: &[Exchange]) -> Vec<String> {
        let have = held(recorded);
        let mut wanted = Vec::new();
        for ex in recorded
            .iter()
            .filter(|e| matches!(e.resource_type.as_str(), "Script" | "Stylesheet"))
        {
            let in_scope = Url::parse(&ex.url).is_ok_and(|u| self.filter.allows(&u));
            if self.limits.sourcemaps != SourceMaps::All && !in_scope {
                continue;
            }
            let Some(body) = ex.body.as_deref().and_then(|h| self.dir.body(h).ok()) else {
                continue;
            };
            let Some(url) = sourcemap::map_url(&ex.url, &ex.headers, &body) else {
                continue;
            };
            if url.starts_with("data:") || have.contains(url.as_str()) || wanted.contains(&url) {
                continue;
            }
            wanted.push(url);
        }
        wanted
    }

    /// Writes the archive as it stands, so an interrupted capture keeps its work.
    fn save_progress(&self) -> Result<()> {
        let report = CaptureReport {
            never_finished: self.session.never_finished(),
            ..self.report.clone()
        };
        let archive = Archive {
            format: FORMAT,
            root_url: self.root_url.clone(),
            clock_ms: Some(self.clock_ms),
            exchanges: self.recording.snapshot(),
            streams: self.recording.streams(),
            report: Some(report),
        };
        self.dir.save(&archive, &self.graph)
    }

    async fn perform(&mut self, action: &Action) -> Result<()> {
        let clean = if self.clean_navigation {
            self.recording.origins()
        } else {
            Vec::new()
        };
        let mut slow = Vec::new();
        let done =
            probe::perform_collecting(self.session, action, self.limits.settle, &clean, &mut slow)
                .await;
        self.report.slow = dedup(
            std::mem::take(&mut self.report.slow)
                .into_iter()
                .chain(slow)
                .collect(),
        );
        done
    }

    /// In-scope actions available in `state`: clicks and form fills first
    /// (they need the tab in `state`), then navigations (they do not).
    async fn actions_from(&mut self, state: StateId) -> Result<Vec<Action>> {
        if !self.reach(state).await? {
            return Ok(Vec::new());
        }
        let mut seen = HashSet::new();
        let mut clicks = Vec::new();
        let mut navs = Vec::new();
        for c in probe::candidates(self.session).await? {
            if !self.limits.click_everything && self.danger.is_match(&c.label) {
                self.report.skipped_dangerous += 1;
                continue;
            }
            if !c.is_link() {
                let action = c.click();
                if seen.insert(action.clone()) {
                    clicks.push(action);
                }
                continue;
            }
            match Url::parse(&c.url).map(|u| self.filter.scope(&u)) {
                Ok(Scope::In) => {}
                // Only links the flags could bring into scope are reported;
                // other origins are never explored.
                Ok(Scope::Excluded) => {
                    self.report.excluded.push(c.url.clone());
                    continue;
                }
                Ok(Scope::OffOrigin) | Err(_) => continue,
            }
            // Click each link target once, as a user would: single-page apps
            // (Next.js <Link>, React Router) navigate client-side and fetch
            // data a full page load never requests. Elsewhere the link is
            // followed by loading its URL, which the navigation cache answers.
            if self.clicked_links.insert(c.url.clone()) {
                clicks.push(c.click());
            } else {
                let action = c.navigate();
                if seen.insert(action.clone()) {
                    navs.push(action);
                }
            }
        }
        for form in probe::forms(self.session).await? {
            if form.has_password() {
                // Logging in is the user's job (`--headed --profile-dir`).
                eprintln!("skip form {:?}: it has a password field", form.label);
                continue;
            }
            if !self.limits.click_everything
                && (form.method == "post" || self.danger.is_match(&form.label))
            {
                self.report.skipped_dangerous += 1;
                continue;
            }
            if let Some(action) = form.action(&self.limits.fill)
                && seen.insert(action.clone())
            {
                clicks.push(action);
            }
        }
        clicks.extend(navs);
        clicks.truncate(self.limits.max_actions);
        Ok(clicks)
    }

    /// Performs `action` from `from` and records the edge. Returns the target
    /// state and whether it is new; `None` when the result is out of scope.
    async fn transition(
        &mut self,
        from: StateId,
        action: &Action,
    ) -> Result<Option<(StateId, bool)>> {
        if let Action::Navigate { url } = action {
            if let Some((to, requests)) = self.nav_cache.get(url).cloned() {
                self.graph.record_calls(Some(from), action, to, requests);
                self.graph.add_edge(from, action.clone(), to);
                return Ok(Some((to, false)));
            }
        } else if self.at != Some(from) && !self.reach(from).await? {
            return Ok(None);
        }
        let before = self.graph.states.len();
        let Some((to, requests)) = self.step(Some(from), action).await? else {
            return Ok(None);
        };
        let new = self.graph.states.len() > before;
        if new {
            let mut path = match action {
                Action::Navigate { .. } => Vec::new(),
                Action::Click { .. } | Action::Fill { .. } => self.paths[from].clone(),
            };
            path.push(action.clone());
            self.paths.push(path);
            self.depth.push(self.depth[from] + 1);
        }
        if let Action::Navigate { url } = action {
            self.nav_cache.insert(url.clone(), (to, requests));
        }
        self.graph.add_edge(from, action.clone(), to);
        Ok(Some((to, new)))
    }

    /// Performs one action and interns the resulting state. Also returns the
    /// requests the action triggered, which are recorded as its calls.
    async fn step(
        &mut self,
        from: Option<StateId>,
        action: &Action,
    ) -> Result<Option<(StateId, Vec<RequestRef>)>> {
        self.at = None;
        self.recording.take_log(); // traffic of earlier actions is not this action's
        if let Err(e) = self.perform(action).await {
            eprintln!("skip {action:?}: {e:#}");
            return Ok(None);
        }
        let obs = probe::observe(self.session).await?;
        let requests = self.recording.take_log();
        let landed = Url::parse(&obs.url).ok();
        if let Some(url) = &landed
            && self.graph.states.is_empty()
            && !self.filter.allows(url)
        {
            // The start page redirected to another origin (www -> apex, http -> https):
            // explore the site the user actually lands on.
            eprintln!("start page redirected to {url}; exploring that origin");
            self.filter = self.filter.with_origin(url);
        }
        if !landed.is_some_and(|u| self.filter.allows(&u)) {
            return Ok(None);
        }
        if self.graph.states.len() >= self.limits.max_states
            && self.graph.find(&obs.url, &obs.fingerprint).is_none()
        {
            self.report.hit_state_limit = true;
            return Ok(None);
        }
        let (id, new) = self.graph.intern(&obs.url, &obs.title, &obs.fingerprint);
        if new {
            eprintln!("state {id}: {} — {}", obs.url, obs.title);
            (self.on_state)(id, &obs.url);
            self.save_snapshot(id, &obs).await?;
        }
        self.graph.record_calls(from, action, id, requests.clone());
        self.at = Some(id);
        Ok(Some((id, requests)))
    }

    /// Stores the DOM, visible text and (unless disabled) a screenshot of a new
    /// state. A failed screenshot is reported and leaves the state without one.
    async fn save_snapshot(&mut self, id: StateId, obs: &probe::Observation) -> Result<()> {
        let dom = self.dir.put_body(obs.dom.as_bytes())?;
        let text = self.dir.put_body(obs.text.as_bytes())?;
        let screenshot = if self.limits.screenshots {
            match self.session.screenshot().await {
                Ok(png) => Some(self.dir.put_body(&png)?),
                Err(e) => {
                    eprintln!("state {id}: screenshot failed: {e:#}");
                    None
                }
            }
        } else {
            None
        };
        let state = &mut self.graph.states[id];
        state.dom = Some(dom);
        state.text = Some(text);
        state.screenshot = screenshot;
        Ok(())
    }

    /// Replays the path to `state` from a fresh load. False when the page no
    /// longer lands there (non-deterministic UI); the state is then not expanded.
    async fn reach(&mut self, state: StateId) -> Result<bool> {
        if self.at == Some(state) {
            return Ok(true);
        }
        self.at = None;
        for action in self.paths[state].clone() {
            if self.perform(&action).await.is_err() {
                self.report.unreachable += 1;
                return Ok(false);
            }
        }
        let obs = probe::observe(self.session).await?;
        let target = &self.graph.states[state];
        if obs.fingerprint != target.fingerprint {
            self.report.unreachable += 1;
            return Ok(false);
        }
        self.recording.take_log(); // replayed traffic belongs to no action
        self.at = Some(state);
        Ok(true)
    }
}

/// URLs the recording holds a whole success body for.
fn held(recorded: &[Exchange]) -> HashSet<&str> {
    recorded
        .iter()
        .filter(|e| e.body.is_some() && (200..300).contains(&e.status))
        .map(|e| e.url.as_str())
        .collect()
}

/// Source maps capture fetched itself are not the site's API calls: their
/// exchanges (CDP labels them `Fetch` or `Xhr`) become `Other`.
fn relabel_maps(mut exchanges: Vec<Exchange>, fetched: &[String]) -> Vec<Exchange> {
    for ex in &mut exchanges {
        if matches!(ex.resource_type.as_str(), "Fetch" | "Xhr") && fetched.contains(&ex.url) {
            ex.resource_type = "Other".into();
        }
    }
    exchanges
}

fn dedup(urls: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    urls.into_iter()
        .filter(|u| seen.insert(u.clone()))
        .collect()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(url: &str, kind: &str) -> Exchange {
        Exchange {
            method: "GET".into(),
            url: url.into(),
            resource_type: kind.into(),
            variant: None,
            request_body: None,
            request_headers: vec![],
            status: 200,
            headers: vec![],
            body: None,
        }
    }

    #[test]
    fn waits_for_login_only_with_window_profile_and_terminal() {
        assert!(should_wait_for_login(true, true, true));
        assert!(!should_wait_for_login(false, true, true), "no window");
        assert!(!should_wait_for_login(true, false, true), "no profile");
        assert!(!should_wait_for_login(true, true, false), "no terminal");
    }

    #[test]
    fn relabel_maps_only_touches_fetched_api_exchanges() -> anyhow::Result<()> {
        let fetched = vec!["https://a.test/app.js.map".to_string()];
        let got = relabel_maps(
            vec![
                ex("https://a.test/app.js.map", "Xhr"),
                ex("https://a.test/api", "Fetch"),
                ex("https://a.test/app.js", "Script"),
            ],
            &fetched,
        );
        let kinds: Vec<&str> = got.iter().map(|e| e.resource_type.as_str()).collect();
        anyhow::ensure!(kinds == ["Other", "Fetch", "Script"], "{kinds:?}");
        Ok(())
    }

    #[test]
    fn dangerous_label_skips_data_changing_clicks_only() -> anyhow::Result<()> {
        let danger = Regex::new(DANGEROUS_LABEL)?;
        for label in [
            "Delete",
            "Log out",
            "Logout",
            "SIGN OUT",
            "Pay now",
            "Place order",
            "Cancel subscription",
            "Xóa giỏ hàng",
            "Đăng xuất",
        ] {
            anyhow::ensure!(danger.is_match(label), "should skip {label:?}");
        }
        for label in [
            "Display",
            "Payments history",
            "Subscribe",
            "Cancel",
            "Sender",
            "Log in",
        ] {
            anyhow::ensure!(!danger.is_match(label), "should click {label:?}");
        }
        Ok(())
    }
}
