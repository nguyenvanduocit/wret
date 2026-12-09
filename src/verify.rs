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
use serde::{Serialize, Serializer};

use crate::archive::{ArchiveDir, normalize_url, origins_of};
use crate::browser::{BrowserOptions, Miss, Misses, Session};
use crate::graph::{Action, Graph, State};
use crate::probe::{self, Settle};

/// Resource types the replica cannot work without.
const CRITICAL: &[&str] = &[
    "Document",
    "Script",
    "Stylesheet",
    "Xhr",
    "Fetch",
    "WebSocket",
    "EventSource",
];

#[derive(Debug, Clone, Copy)]
pub struct Params {
    pub cases: u32,
    pub max_steps: usize,
    pub settle: Settle,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            cases: 32,
            max_steps: 8,
            settle: Settle::default(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub edges_total: usize,
    pub edges_covered: usize,
    pub states_total: usize,
    pub states_covered: usize,
    /// Minimal failing walk and the reason, if the property failed.
    #[serde(serialize_with = "serialize_failure")]
    pub failure: Option<(Vec<Action>, String)>,
    pub minor_misses: Vec<Miss>,
    /// Requests held open in replay because the live site never answered them
    /// during capture. Expected; they do not fail verify.
    pub held_open: Vec<Miss>,
    pub body_differs: usize,
}

/// `{"actions": [...], "reason": "..."}` instead of serde's tuple form.
fn serialize_failure<S: Serializer>(
    failure: &Option<(Vec<Action>, String)>,
    s: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Failure<'a> {
        actions: &'a [Action],
        reason: &'a str,
    }
    match failure {
        Some((actions, reason)) => Failure { actions, reason }.serialize(s),
        None => s.serialize_none(),
    }
}

pub async fn run(archive: &Path, browser: &BrowserOptions, params: Params) -> Result<Report> {
    let dir = ArchiveDir::open(archive)?;
    let (archive, graph) = dir.load()?;
    anyhow::ensure!(!graph.states.is_empty(), "archive has no recorded states");
    // Every navigation starts from clean cookies and storage, as in capture, so
    // one test case cannot leak state into the next.
    let origins = origins_of(archive.exchanges.iter().map(|e| e.url.as_str()));
    let mut session = Session::launch(browser, archive.clock_ms).await?;
    let streams = archive.recorded_streams().map(<[_]>::to_vec);
    let never_finished = archive.report.map(|r| r.never_finished).unwrap_or_default();
    // Settle ignores them at once instead of waiting `settle-max` every time.
    session.expect_open(&never_finished);
    let misses = session
        .replay(dir, archive.exchanges, never_finished, streams.as_deref())
        .await?;
    let ctx = Arc::new(Ctx {
        session,
        misses: misses.clone(),
        covered: Mutex::default(),
        settle: params.settle,
        origins,
    });

    let graph = Arc::new(graph);
    let failure = match sweep(&ctx, &graph).await {
        Some(failure) => Some(failure),
        None => random_walks(ctx.clone(), graph.clone(), params).await?,
    };
    let actions = |walk: &[usize]| {
        walk.iter()
            .map(|&e| graph.edges[e].action.clone())
            .collect()
    };
    let failure = failure.map(|(walk, reason)| (actions(&walk), reason));

    let ctx = Arc::try_unwrap(ctx).map_err(|_| anyhow!("verification still running"))?;
    ctx.session.close().await?;
    let cov = ctx
        .covered
        .lock()
        .map_err(|_| anyhow!("coverage lock poisoned"))?;
    let mut minor_misses = cov.minor_misses.iter().cloned().collect::<Vec<_>>();
    minor_misses.sort_by(|a, b| a.url.cmp(&b.url));
    let mut held_open = misses.held_open();
    held_open.sort_by(|a, b| a.url.cmp(&b.url));
    Ok(Report {
        edges_total: graph.edges.len(),
        edges_covered: cov.edges.len(),
        states_total: graph.states.len(),
        states_covered: cov.states.len(),
        failure,
        minor_misses,
        held_open,
        body_differs: misses.body_differs(),
    })
}

/// Everything a test case needs.
struct Ctx {
    session: Session,
    misses: Misses,
    covered: Mutex<Coverage>,
    settle: Settle,
    /// Origins whose cookies and storage are wiped before each navigation.
    origins: Vec<String>,
}

/// First pass: walks that take every transition at least once.
/// Returns the first failing walk, which is already a shortest path.
async fn sweep(ctx: &Ctx, graph: &Graph) -> Option<(Vec<usize>, String)> {
    for walk in graph.covering_walks() {
        if let Err(f) = check_walk(ctx, graph, &walk).await {
            // Report only the steps up to the one that failed.
            return Some((walk[..f.steps].to_vec(), f.reason));
        }
    }
    None
}

/// Second pass: random walks (proptest), shrunk to the shortest failing walk.
async fn random_walks(
    ctx: Arc<Ctx>,
    graph: Arc<Graph>,
    params: Params,
) -> Result<Option<(Vec<usize>, String)>> {
    let handle = tokio::runtime::Handle::current();
    let g = graph.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let mut runner = TestRunner::new(Config {
            cases: params.cases,
            failure_persistence: None,
            max_shrink_iters: 64,
            ..Config::default()
        });
        // An empty walk checks the root page alone; picks never exceed the
        // widest branching, so shrinking converges in a few runs.
        let strategy = vec(0..max_out_degree(&g), 0..=params.max_steps);
        runner.run(&strategy, |picks| {
            handle
                .block_on(check_walk(&ctx, &g, &g.walk(&picks)))
                .map_err(|f| TestCaseError::fail(f.reason))
        })
    })
    .await?;
    match outcome {
        Ok(()) => Ok(None),
        Err(TestError::Fail(reason, picks)) => Ok(Some((graph.walk(&picks), reason.to_string()))),
        Err(TestError::Abort(reason)) => Err(anyhow!("verification aborted: {reason}")),
    }
}

#[derive(Debug, Default)]
struct Coverage {
    edges: HashSet<usize>,
    states: HashSet<usize>,
    minor_misses: HashSet<Miss>,
}

/// Why a walk failed, and how many of its steps ran (0 = the root page itself).
struct WalkFailure {
    steps: usize,
    reason: String,
}

/// One test case: follow `walk` (edge indices) from the root, checking every
/// state along the way.
async fn check_walk(ctx: &Ctx, graph: &Graph, walk: &[usize]) -> Result<(), WalkFailure> {
    let at = |steps: usize| move |reason: String| WalkFailure { steps, reason };
    let (session, misses, covered) = (&ctx.session, &ctx.misses, &ctx.covered);
    let root = &graph.states[0];
    misses.take();
    let start = Action::Navigate {
        url: root.url.clone(),
    };
    probe::perform(session, &start, ctx.settle, &ctx.origins)
        .await
        .map_err(|e| at(0)(format!("load root: {e:#}")))?;
    expect_state(session, root, misses, covered, "root")
        .await
        .map_err(at(0))?;
    for (step, &edge) in walk.iter().enumerate() {
        let e = &graph.edges[edge];
        let label = format!("step {} {:?}", step + 1, e.action);
        probe::perform(session, &e.action, ctx.settle, &ctx.origins)
            .await
            .map_err(|err| at(step + 1)(format!("{label}: {err:#}")))?;
        expect_state(session, &graph.states[e.to], misses, covered, &label)
            .await
            .map_err(at(step + 1))?;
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
) -> Result<(), String> {
    let obs = probe::observe(session)
        .await
        .map_err(|e| format!("{ctx}: {e:#}"))?;
    let (critical, minor): (Vec<Miss>, Vec<Miss>) = misses
        .take()
        .into_iter()
        .partition(|m| CRITICAL.contains(&m.resource_type.as_str()));
    if let Ok(mut c) = covered.lock() {
        c.minor_misses.extend(minor);
    }
    if let Some(m) = critical.first() {
        return Err(format!(
            "{ctx}: {} {} ({}) is not in the archive ({} critical misses)",
            m.method,
            m.url,
            m.resource_type,
            critical.len()
        ));
    }
    if normalize_url(&obs.url) != expected.url {
        return Err(format!(
            "{ctx}: landed on {} instead of {}",
            obs.url, expected.url
        ));
    }
    if obs.fingerprint != expected.fingerprint {
        return Err(format!(
            "{ctx}: page content differs from recorded state {} ({:?})",
            expected.id, expected.title
        ));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn report(failure: Option<(Vec<Action>, String)>) -> Report {
        Report {
            edges_total: 1,
            edges_covered: 1,
            states_total: 2,
            states_covered: 2,
            failure,
            minor_misses: Vec::new(),
            held_open: vec![Miss {
                method: "GET".into(),
                url: "http://a/poll".into(),
                resource_type: "Fetch".into(),
            }],
            body_differs: 0,
        }
    }

    #[test]
    fn failure_serializes_as_actions_and_reason() -> anyhow::Result<()> {
        let failing = report(Some((
            vec![Action::Navigate {
                url: "http://a/".into(),
            }],
            "page differs".into(),
        )));
        let v = serde_json::to_value(&failing)?;
        assert_eq!(v["failure"]["reason"], "page differs");
        assert_eq!(v["failure"]["actions"][0]["kind"], "navigate");
        assert!(serde_json::to_value(report(None))?["failure"].is_null());
        assert_eq!(v["held_open"][0]["url"], "http://a/poll");
        Ok(())
    }

    #[test]
    fn max_out_degree_is_widest_branching_and_never_zero() {
        let mut g = Graph::default();
        g.intern("https://a/", "", "root");
        // A root with no transitions still yields picks `0..1`: an empty range
        // would make the proptest strategy unusable.
        assert_eq!(max_out_degree(&g), 1);
        g.intern("https://a/b", "", "b");
        for sel in ["#x", "#y", "#z"] {
            g.add_edge(
                0,
                Action::Click {
                    selector: sel.into(),
                    label: sel.into(),
                },
                1,
            );
        }
        g.add_edge(
            1,
            Action::Navigate {
                url: "https://a/".into(),
            },
            0,
        );
        assert_eq!(max_out_degree(&g), 3);
    }
}
