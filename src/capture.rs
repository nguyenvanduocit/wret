//! `wret capture`: explore a live site in CloakBrowser, record all traffic and
//! the state graph.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use regex::Regex;
use url::Url;

use crate::archive::{Archive, ArchiveDir, FORMAT};
use crate::browser::{BrowserOptions, Recording, Session};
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
}

pub struct Summary {
    pub states: usize,
    pub edges: usize,
    pub exchanges: usize,
    pub skipped_dangerous: usize,
    pub unreachable: usize,
    pub hit_state_limit: bool,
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
        skipped_dangerous: 0,
        unreachable: 0,
        hit_state_limit: false,
    };
    let explored = tokio::select! {
        r = explorer.explore(root) => r,
        _ = tokio::signal::ctrl_c() => {
            eprintln!("interrupted: saving what was captured so far");
            Ok(())
        }
    };
    let graph = std::mem::take(&mut explorer.graph);
    let (skipped_dangerous, unreachable, hit_state_limit) = (
        explorer.skipped_dangerous,
        explorer.unreachable,
        explorer.hit_state_limit,
    );
    // Let the last responses land before saving.
    session.settle(limits.settle.quiet, limits.settle.max).await;
    let archive = Archive {
        format: FORMAT,
        root_url: root.to_string(),
        clock_ms: Some(clock_ms),
        exchanges: recording.snapshot(),
        report: None,
    };
    dir.save(&archive, &graph)?;
    session.close().await?;
    explored?;
    Ok(Summary {
        states: graph.states.len(),
        edges: graph.edges.len(),
        exchanges: archive.exchanges.len(),
        skipped_dangerous,
        unreachable,
        hit_state_limit,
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
    nav_cache: HashMap<String, StateId>,
    /// Link targets already followed by clicking.
    clicked_links: HashSet<String>,
    /// State the tab is in right now, if known.
    at: Option<StateId>,
    skipped_dangerous: usize,
    unreachable: usize,
    hit_state_limit: bool,
}

impl Explorer<'_> {
    async fn explore(&mut self, root: &Url) -> Result<()> {
        let start = Action::Navigate {
            url: root.to_string(),
        };
        let first = self
            .step(&start)
            .await?
            .context("root page is outside the capture scope")?;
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
                if self.hit_state_limit {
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
            report: None,
        };
        self.dir.save(&archive, &self.graph)
    }

    async fn perform(&self, action: &Action) -> Result<()> {
        let clean = if self.clean_navigation {
            self.recording.origins()
        } else {
            Vec::new()
        };
        probe::perform(self.session, action, self.limits.settle, &clean).await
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
                self.skipped_dangerous += 1;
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
            if let Some(&to) = self.nav_cache.get(url) {
                self.graph.add_edge(from, action.clone(), to);
                return Ok(Some((to, false)));
            }
        } else if self.at != Some(from) && !self.reach(from).await? {
            return Ok(None);
        }
        let before = self.graph.states.len();
        let Some(to) = self.step(action).await? else {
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
            self.nav_cache.insert(url.clone(), to);
        }
        self.graph.add_edge(from, action.clone(), to);
        Ok(Some((to, new)))
    }

    /// Performs one action and interns the resulting state.
    async fn step(&mut self, action: &Action) -> Result<Option<StateId>> {
        self.at = None;
        if let Err(e) = self.perform(action).await {
            eprintln!("skip {action:?}: {e:#}");
            return Ok(None);
        }
        let obs = probe::observe(self.session).await?;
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
            self.hit_state_limit = true;
            return Ok(None);
        }
        let (id, new) = self.graph.intern(&obs.url, &obs.title, &obs.fingerprint);
        if new {
            eprintln!("state {id}: {} — {}", obs.url, obs.title);
        }
        self.at = Some(id);
        Ok(Some(id))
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
                self.unreachable += 1;
                return Ok(false);
            }
        }
        let obs = probe::observe(self.session).await?;
        let target = &self.graph.states[state];
        if obs.fingerprint != target.fingerprint {
            self.unreachable += 1;
            return Ok(false);
        }
        self.at = Some(state);
        Ok(true)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
