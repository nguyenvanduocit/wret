//! `wret capture`: explore a live site in CloakBrowser, record all traffic and
//! the state graph.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use regex::Regex;
use serde::Serialize;
use url::Url;

use crate::archive::{Archive, ArchiveDir, CaptureReport, FORMAT, RequestRef};
use crate::browser::{BrowserOptions, Recording, Session};
use crate::failure::Failure;
use crate::filter::UrlFilter;
use crate::graph::{Action, Graph, StateId};
use crate::probe::{self, Settle};

/// Clicks skipped by default: labels that usually change data on the server.
const DANGEROUS_LABEL: &str = r"(?i)\b(delete|remove|log ?out|sign ?out|unsubscribe|deactivate|cancel (account|subscription)|pay|purchase|buy|checkout|place order|submit|send)\b|xóa|đăng xuất|thanh toán|mua";

#[derive(Debug, Clone)]
pub struct Limits {
    pub max_states: usize,
    pub max_depth: usize,
    pub max_actions: usize,
    pub delay: Duration,
    pub settle: Settle,
    pub click_everything: bool,
    /// Save a full-page PNG of every new state.
    pub screenshots: bool,
}

#[derive(Serialize)]
pub struct Summary {
    pub states: usize,
    pub edges: usize,
    pub exchanges: usize,
    pub report: CaptureReport,
}

pub async fn run(
    root: &Url,
    out: &Path,
    filter: UrlFilter,
    browser: &BrowserOptions,
    limits: Limits,
) -> Result<Summary> {
    let dir = ArchiveDir::create(out)?;
    let clock_ms = now_ms();
    let mut session = Session::launch(browser, Some(clock_ms)).await?;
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
    };
    let explored = tokio::select! {
        r = explorer.explore(root) => r,
        _ = tokio::signal::ctrl_c() => {
            eprintln!("interrupted: saving what was captured so far");
            Ok(())
        }
    };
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
    let archive = Archive {
        format: FORMAT,
        root_url: root.to_string(),
        clock_ms: Some(clock_ms),
        exchanges: recording.snapshot(),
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

    /// Writes the archive as it stands, so an interrupted capture keeps its work.
    fn save_progress(&self) -> Result<()> {
        let archive = Archive {
            format: FORMAT,
            root_url: self.root_url.clone(),
            clock_ms: Some(self.clock_ms),
            exchanges: self.recording.snapshot(),
            report: Some(self.report.clone()),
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

    /// In-scope actions available in `state`: clicks first (they need the tab
    /// in `state`), then navigations (they do not).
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
            if !Url::parse(&c.url).is_ok_and(|u| self.filter.allows(&u)) {
                self.report.excluded.push(c.url.clone());
                continue;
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
                Action::Click { .. } => self.paths[from].clone(),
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
