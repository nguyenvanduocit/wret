//! The behaviour model of a site: UI states reached during capture and the
//! user actions that move between them. Pure data and pure functions only.

use serde::{Deserialize, Serialize};

use crate::archive::{RequestRef, normalize_url, sha256_hex};

pub type StateId = usize;

/// A user action the explorer performed and the verifier repeats.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// Load a URL in the tab (a link the user would follow).
    Navigate { url: String },
    /// Click the element found by `selector` (`label` is its visible text, for humans).
    Click { selector: String, label: String },
    /// Set each field's value, then submit: `requestSubmit()` when `selector`
    /// is a `<form>`, an Enter key press when it is a lone field.
    Fill {
        selector: String,
        label: String,
        fields: Vec<Field>,
    },
}

/// One field a `Fill` action types into (`name` is for humans and `--fill`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Field {
    pub selector: String,
    pub name: String,
    pub value: String,
}

/// One observed UI state: a URL plus what the page showed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub id: StateId,
    pub url: String,
    pub title: String,
    pub fingerprint: String,
    /// Body hashes of what the page showed (filled by capture).
    #[serde(default)]
    pub dom: Option<String>,
    #[serde(default)]
    pub screenshot: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    pub from: StateId,
    pub action: Action,
    pub to: StateId,
}

/// The requests one traversal of an action made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calls {
    pub from: Option<StateId>,
    pub action: Action,
    pub to: StateId,
    pub requests: Vec<RequestRef>,
}

/// States and transitions. State 0 is the root page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Graph {
    pub states: Vec<State>,
    pub edges: Vec<Edge>,
    #[serde(default)]
    pub calls: Vec<Calls>,
}

impl Graph {
    /// Returns the id of the state with this URL and fingerprint, adding it if new.
    /// The second value is true when the state was added.
    pub fn intern(&mut self, url: &str, title: &str, fingerprint: &str) -> (StateId, bool) {
        if let Some(id) = self.find(url, fingerprint) {
            return (id, false);
        }
        let id = self.states.len();
        self.states.push(State {
            id,
            url: normalize_url(url),
            title: title.to_string(),
            fingerprint: fingerprint.to_string(),
            dom: None,
            screenshot: None,
            text: None,
        });
        (id, true)
    }

    pub fn find(&self, url: &str, fingerprint: &str) -> Option<StateId> {
        let url = normalize_url(url);
        self.states
            .iter()
            .find(|s| s.url == url && s.fingerprint == fingerprint)
            .map(|s| s.id)
    }

    /// Keeps the requests of the first traversal of `(from, action)`; later ones are ignored.
    pub fn record_calls(
        &mut self,
        from: Option<StateId>,
        action: &Action,
        to: StateId,
        requests: Vec<RequestRef>,
    ) {
        if self.calls_for(from, action).is_none() {
            self.calls.push(Calls {
                from,
                action: action.clone(),
                to,
                requests,
            });
        }
    }

    pub fn calls_for(&self, from: Option<StateId>, action: &Action) -> Option<&Calls> {
        self.calls
            .iter()
            .find(|c| c.from == from && &c.action == action)
    }

    pub fn add_edge(&mut self, from: StateId, action: Action, to: StateId) {
        let edge = Edge { from, action, to };
        if !self.edges.contains(&edge) {
            self.edges.push(edge);
        }
    }

    /// Indices into `edges` of the transitions leaving `from`, in recording order.
    pub fn outgoing(&self, from: StateId) -> Vec<usize> {
        (0..self.edges.len())
            .filter(|&i| self.edges[i].from == from)
            .collect()
    }

    /// Turns raw picks into a walk from the root: pick `p` selects outgoing edge
    /// `p % n`. The walk stops early at a state with no outgoing edges.
    pub fn walk(&self, picks: &[usize]) -> Vec<usize> {
        let mut at = 0;
        let mut path = Vec::new();
        for &p in picks {
            let out = self.outgoing(at);
            let Some(&edge) = out.get(p % out.len().max(1)) else {
                break;
            };
            path.push(edge);
            at = self.edges[edge].to;
        }
        path
    }
}

impl Graph {
    /// Walks from the root that together take every reachable transition at
    /// least once: for each transition not yet taken, the shortest path to its
    /// source followed by the transition itself.
    pub fn covering_walks(&self) -> Vec<Vec<usize>> {
        let n = self.states.len();
        if n == 0 {
            return Vec::new();
        }
        let mut via: Vec<Option<usize>> = vec![None; n];
        let mut seen = vec![false; n];
        seen[0] = true;
        let mut queue = std::collections::VecDeque::from([0]);
        while let Some(at) = queue.pop_front() {
            for e in self.outgoing(at) {
                let to = self.edges[e].to;
                if !seen[to] {
                    seen[to] = true;
                    via[to] = Some(e);
                    queue.push_back(to);
                }
            }
        }
        let path_to = |state: StateId| {
            let mut path = Vec::new();
            let mut at = state;
            while let Some(e) = via[at] {
                path.push(e);
                at = self.edges[e].from;
            }
            path.reverse();
            path
        };
        let mut taken = std::collections::HashSet::new();
        let mut walks = Vec::new();
        for (e, edge) in self.edges.iter().enumerate() {
            if taken.contains(&e) || !seen[edge.from] {
                continue;
            }
            let mut walk = path_to(edge.from);
            walk.push(e);
            taken.extend(walk.iter().copied());
            walks.push(walk);
        }
        walks
    }
}

/// Identity of what a page shows. Whitespace is collapsed and each number becomes `#`
/// so clocks, counters and relative dates do not split one state into many.
pub fn fingerprint(title: &str, text: &str) -> String {
    let normalize = |s: &str| -> String {
        let mut out = String::with_capacity(s.len());
        let mut in_number = false;
        for c in s.split_whitespace().collect::<Vec<_>>().join(" ").chars() {
            let digit = c.is_ascii_digit();
            if !digit {
                out.push(c);
            } else if !in_number {
                out.push('#');
            }
            in_number = digit;
        }
        out
    };
    let joined = format!("{}\n{}", normalize(title), normalize(text));
    sha256_hex(joined.as_bytes())[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nav(u: &str) -> Action {
        Action::Navigate { url: u.into() }
    }

    fn click(s: &str) -> Action {
        Action::Click {
            selector: s.into(),
            label: s.into(),
        }
    }

    fn req(url: &str) -> RequestRef {
        RequestRef {
            method: "GET".into(),
            url: url.into(),
            variant: None,
            resource_type: "Fetch".into(),
            status: 200,
        }
    }

    #[test]
    fn record_calls_first_traversal_wins() {
        let mut g = Graph::default();
        g.record_calls(Some(0), &click("a"), 1, vec![req("u1")]);
        g.record_calls(Some(0), &click("a"), 1, vec![req("u2")]);
        g.record_calls(None, &nav("https://a/"), 0, vec![req("u3")]);
        assert_eq!(g.calls.len(), 2);
        assert_eq!(
            g.calls_for(Some(0), &click("a"))
                .map(|c| c.requests.clone()),
            Some(vec![req("u1")])
        );
        assert!(g.calls_for(None, &nav("https://a/")).is_some());
    }

    #[test]
    fn old_graph_loads() -> anyhow::Result<()> {
        let g: Graph = serde_json::from_str(
            r#"{"states":[{"id":0,"url":"u","title":"t","fingerprint":"f"}],"edges":[]}"#,
        )?;
        assert!(g.calls.is_empty());
        assert_eq!(g.states[0].dom, None);
        Ok(())
    }

    #[test]
    fn fingerprint_ignores_whitespace_and_digits() {
        assert_eq!(
            fingerprint("Home", "Updated  3 min ago\n"),
            fingerprint("Home", "Updated 12 min ago")
        );
        assert_ne!(
            fingerprint("Home", "Cart empty"),
            fingerprint("Home", "Cart has items")
        );
    }

    #[test]
    fn intern_dedupes_by_url_and_fingerprint() {
        let mut g = Graph::default();
        assert_eq!(g.intern("https://a.com/#x", "t", "f1"), (0, true));
        assert_eq!(g.intern("https://a.com/", "t", "f1"), (0, false));
        assert_eq!(g.intern("https://a.com/", "t", "f2"), (1, true));
    }

    #[test]
    fn covering_walks_take_every_reachable_transition() {
        let mut g = Graph::default();
        for u in [
            "https://a.com/",
            "https://a.com/b",
            "https://a.com/c",
            "https://a.com/x",
        ] {
            g.intern(u, "", "");
        }
        g.add_edge(0, nav("https://a.com/b"), 1); // e0
        g.add_edge(1, nav("https://a.com/c"), 2); // e1
        g.add_edge(2, nav("https://a.com/"), 0); // e2
        g.add_edge(3, nav("https://a.com/"), 0); // e3: state 3 is unreachable from the root
        assert_eq!(g.covering_walks(), vec![vec![0], vec![0, 1], vec![0, 1, 2]]);
    }

    #[test]
    fn walk_follows_picks_and_stops_at_dead_ends() {
        let mut g = Graph::default();
        for u in ["https://a.com/", "https://a.com/b", "https://a.com/c"] {
            g.intern(u, "", "");
        }
        g.add_edge(0, nav("https://a.com/b"), 1);
        g.add_edge(0, nav("https://a.com/c"), 2);
        g.add_edge(1, nav("https://a.com/"), 0);
        assert_eq!(g.walk(&[1]), vec![1]);
        assert_eq!(
            g.walk(&[0, 0, 3]),
            vec![0, 2, 1],
            "picks wrap modulo out-degree"
        );
        assert_eq!(g.walk(&[1, 0, 0]), vec![1], "state 2 is a dead end");
    }
}
