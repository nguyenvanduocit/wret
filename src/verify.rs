//! `wret verify`: property-based check that the offline replica behaves like
//! the recording.
//!
//! Property: for any walk through the recorded state graph, replaying the
//! walk's actions against the archive (no network) lands on every expected
//! state — same URL, same page fingerprint — and every document, script,
//! stylesheet, XHR and fetch request is answered from the archive.
//! proptest generates the walks and shrinks a failure to the shortest one.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use proptest::collection::vec;
use proptest::test_runner::{Config, TestCaseError, TestError, TestRunner};

use crate::archive::{ArchiveDir, normalize_url};
use crate::browser::{BrowserOptions, Miss, Misses, Session};
use crate::graph::{Action, Graph, State};
use crate::probe::{self, Settle};

/// Resource types the replica cannot work without.
const CRITICAL: &[&str] = &["Document", "Script", "Stylesheet", "Xhr", "Fetch"];

#[derive(Debug, Clone, Copy)]
pub struct Params {
    pub cases: u32,
    pub max_steps: usize,
    pub settle: Settle,
}

#[derive(Debug)]
pub struct Report {
    pub edges_total: usize,
    pub edges_covered: usize,
    pub states_total: usize,
    pub states_covered: usize,
    /// Minimal failing walk and the reason, if the property failed.
    pub failure: Option<(Vec<Action>, String)>,
    pub minor_misses: Vec<Miss>,
    pub body_differs: usize,
}

pub async fn run(archive: &Path, browser: &BrowserOptions, params: Params) -> Result<Report> {
    let dir = ArchiveDir::open(archive)?;
    let (archive, graph) = dir.load()?;
    anyhow::ensure!(!graph.states.is_empty(), "archive has no recorded states");
    let mut session = Session::launch(browser).await?;
    let misses = session.replay(dir, archive.exchanges).await?;

    let graph = Arc::new(graph);
    let covered = Arc::new(Mutex::new(Coverage::default()));
    let handle = tokio::runtime::Handle::current();
    let (outcome, session) = {
        let (graph, covered, misses) = (graph.clone(), covered.clone(), misses.clone());
        tokio::task::spawn_blocking(move || {
            let mut runner = TestRunner::new(Config {
                cases: params.cases,
                failure_persistence: None,
                max_shrink_iters: 64,
                ..Config::default()
            });
            // An empty walk checks the root page alone; picks never exceed the
            // widest branching, so shrinking converges in a few runs.
            let strategy = vec(0..max_out_degree(&graph), 0..=params.max_steps);
            let outcome = runner.run(&strategy, |picks| {
                handle.block_on(check_walk(
                    &session,
                    &graph,
                    &picks,
                    &misses,
                    &covered,
                    params.settle,
                ))
            });
            (outcome, session)
        })
        .await?
    };
    session.close().await?;

    let failure = match outcome {
        Ok(()) => None,
        Err(TestError::Fail(reason, picks)) => {
            let actions = graph
                .walk(&picks)
                .iter()
                .map(|&e| graph.edges[e].action.clone())
                .collect();
            Some((actions, reason.to_string()))
        }
        Err(TestError::Abort(reason)) => return Err(anyhow!("verification aborted: {reason}")),
    };
    let cov = covered
        .lock()
        .map_err(|_| anyhow!("coverage lock poisoned"))?;
    let mut minor_misses = cov.minor_misses.iter().cloned().collect::<Vec<_>>();
    minor_misses.sort_by(|a, b| a.url.cmp(&b.url));
    Ok(Report {
        edges_total: graph.edges.len(),
        edges_covered: cov.edges.len(),
        states_total: graph.states.len(),
        states_covered: cov.states.len(),
        failure,
        minor_misses,
        body_differs: misses.body_differs(),
    })
}

#[derive(Debug, Default)]
struct Coverage {
    edges: HashSet<usize>,
    states: HashSet<usize>,
    minor_misses: HashSet<Miss>,
}

/// One test case: walk from the root, checking every state along the way.
async fn check_walk(
    session: &Session,
    graph: &Graph,
    picks: &[usize],
    misses: &Misses,
    covered: &Mutex<Coverage>,
    settle: Settle,
) -> Result<(), TestCaseError> {
    let root = &graph.states[0];
    misses.take();
    let start = Action::Navigate {
        url: root.url.clone(),
    };
    probe::perform(session, &start, settle)
        .await
        .map_err(fail("load root"))?;
    expect_state(session, root, misses, covered, "root").await?;
    for (step, &edge) in graph.walk(picks).iter().enumerate() {
        let e = &graph.edges[edge];
        let ctx = format!("step {} {:?}", step + 1, e.action);
        probe::perform(session, &e.action, settle)
            .await
            .map_err(fail(&ctx))?;
        expect_state(session, &graph.states[e.to], misses, covered, &ctx).await?;
        if let Ok(mut c) = covered.lock() {
            c.edges.insert(edge);
        }
    }
    Ok(())
}

async fn expect_state(
    session: &Session,
    expected: &State,
    misses: &Misses,
    covered: &Mutex<Coverage>,
    ctx: &str,
) -> Result<(), TestCaseError> {
    let obs = probe::observe(session).await.map_err(fail(ctx))?;
    let (critical, minor): (Vec<Miss>, Vec<Miss>) = misses
        .take()
        .into_iter()
        .partition(|m| CRITICAL.contains(&m.resource_type.as_str()));
    if let Ok(mut c) = covered.lock() {
        c.minor_misses.extend(minor);
    }
    if let Some(m) = critical.first() {
        return Err(TestCaseError::fail(format!(
            "{ctx}: {} {} ({}) is not in the archive ({} critical misses)",
            m.method,
            m.url,
            m.resource_type,
            critical.len()
        )));
    }
    if normalize_url(&obs.url) != expected.url {
        return Err(TestCaseError::fail(format!(
            "{ctx}: landed on {} instead of {}",
            obs.url, expected.url
        )));
    }
    if obs.fingerprint != expected.fingerprint {
        return Err(TestCaseError::fail(format!(
            "{ctx}: page content differs from recorded state {} ({:?})",
            expected.id, expected.title
        )));
    }
    if let Ok(mut c) = covered.lock() {
        c.states.insert(expected.id);
    }
    Ok(())
}

fn max_out_degree(graph: &Graph) -> usize {
    (0..graph.states.len())
        .map(|s| graph.outgoing(s).len())
        .max()
        .unwrap_or(0)
        .max(1)
}

fn fail(ctx: &str) -> impl Fn(anyhow::Error) -> TestCaseError + '_ {
    move |e| TestCaseError::fail(format!("{ctx}: {e:#}"))
}
