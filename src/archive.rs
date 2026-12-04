//! The capture archive: every recorded HTTP exchange plus the explored state graph.
//!
//! Disk layout of an archive directory:
//! - `archive.json` — [`Archive`] (metadata + exchanges)
//! - `graph.json`   — [`crate::graph::Graph`]
//! - `bodies/<sha256>` — response and request bodies, content-addressed

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::graph::Graph;

/// One recorded request/response pair.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Exchange {
    pub method: String,
    pub url: String,
    /// CDP resource type: Document, Script, XHR, Fetch, Image, ...
    pub resource_type: String,
    /// Which representation was asked for when one URL serves several (see [`request_variant`]).
    pub variant: Option<String>,
    /// sha256 of the request body, if the request had one.
    pub request_body: Option<String>,
    pub status: i64,
    pub headers: Vec<(String, String)>,
    /// sha256 of the response body; `None` for bodiless responses (redirects, 204).
    pub body: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Archive {
    pub root_url: String,
    pub exchanges: Vec<Exchange>,
}

/// Content hash used to name body files.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// URL identity for matching: fragment dropped, query pairs sorted.
pub fn normalize_url(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else {
        return raw.to_string();
    };
    url.set_fragment(None);
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if pairs.is_empty() {
        url.set_query(None);
    } else {
        pairs.sort();
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url.to_string()
}

/// Names the representation a request asks for when the same URL serves more
/// than one. Next.js App Router fetches a page URL with an `RSC: 1` header to get
/// its React Server Component payload instead of its HTML (and adds
/// `Next-Router-Prefetch: 1` for prefetches, which return a partial payload).
/// Its `_rsc` query param stays part of the URL key: it is a hash of the router
/// headers (prefetch, segment, state tree, next-url), so it names the exact payload.
pub fn request_variant(headers: &[(String, String)]) -> Option<String> {
    let has = |name: &str| {
        headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case(name) && v == "1")
    };
    match (has("rsc"), has("next-router-prefetch")) {
        (true, true) => Some("rsc-prefetch".into()),
        (true, false) => Some("rsc".into()),
        _ => None,
    }
}

/// What identifies a request for replay.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RequestKey {
    pub method: String,
    pub url: String,
    pub variant: Option<String>,
    pub body: Option<String>,
}

impl RequestKey {
    pub fn new(method: &str, url: &str, variant: Option<String>, body: Option<String>) -> Self {
        Self {
            method: method.to_string(),
            url: normalize_url(url),
            variant,
            body,
        }
    }

    fn of(ex: &Exchange) -> Self {
        Self::new(
            &ex.method,
            &ex.url,
            ex.variant.clone(),
            ex.request_body.clone(),
        )
    }

    fn without_body(&self) -> Self {
        Self {
            body: None,
            ..self.clone()
        }
    }
}

/// How a replayed request was matched to the recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    /// Same method, URL and request body.
    Exact(usize),
    /// Same method and URL, different body (nonces, timestamps in POST bodies).
    BodyDiffers(usize),
}

impl Match {
    pub fn index(self) -> usize {
        match self {
            Match::Exact(i) | Match::BodyDiffers(i) => i,
        }
    }
}

/// Lookup table from requests to recorded exchanges. The first recording of a
/// request wins: replay is stateless, it serves what was seen first.
#[derive(Debug, Default)]
pub struct ReplayIndex {
    exact: HashMap<RequestKey, usize>,
    /// Keyed without the request body.
    loose: HashMap<RequestKey, usize>,
}

impl ReplayIndex {
    pub fn new(exchanges: &[Exchange]) -> Self {
        let mut index = Self::default();
        for (i, ex) in exchanges.iter().enumerate() {
            let key = RequestKey::of(ex);
            index.loose.entry(key.without_body()).or_insert(i);
            index.exact.entry(key).or_insert(i);
        }
        index
    }

    pub fn lookup(&self, key: &RequestKey) -> Option<Match> {
        if let Some(&i) = self.exact.get(key) {
            return Some(Match::Exact(i));
        }
        self.loose
            .get(&key.without_body())
            .map(|&i| Match::BodyDiffers(i))
    }
}

/// An API endpoint seen during capture (XHR/fetch traffic).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub method: String,
    /// URL without query string.
    pub url: String,
    pub statuses: Vec<i64>,
    pub calls: usize,
}

/// Groups XHR/fetch exchanges by method and URL path, sorted by URL.
pub fn api_endpoints(exchanges: &[Exchange]) -> Vec<Endpoint> {
    let mut by_key: std::collections::BTreeMap<(String, String), Endpoint> = Default::default();
    for ex in exchanges
        .iter()
        .filter(|e| matches!(e.resource_type.as_str(), "Xhr" | "Fetch"))
    {
        let url = ex
            .url
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_string();
        let ep = by_key
            .entry((url.clone(), ex.method.clone()))
            .or_insert_with(|| Endpoint {
                method: ex.method.clone(),
                url,
                statuses: vec![],
                calls: 0,
            });
        ep.calls += 1;
        if !ep.statuses.contains(&ex.status) {
            ep.statuses.push(ex.status);
        }
    }
    by_key.into_values().collect()
}

/// Filesystem side of an archive directory.
#[derive(Debug, Clone)]
pub struct ArchiveDir {
    root: PathBuf,
}

impl ArchiveDir {
    pub fn create(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root.join("bodies"))
            .with_context(|| format!("create archive dir {}", root.display()))?;
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    pub fn open(root: &Path) -> Result<Self> {
        let dir = Self {
            root: root.to_path_buf(),
        };
        anyhow::ensure!(
            dir.root.join("archive.json").is_file(),
            "{} is not a wret archive (no archive.json)",
            root.display()
        );
        Ok(dir)
    }

    /// Stores a body and returns its hash. Writing the same content twice is a no-op.
    pub fn put_body(&self, bytes: &[u8]) -> Result<String> {
        let hash = sha256_hex(bytes);
        let path = self.root.join("bodies").join(&hash);
        if !path.exists() {
            std::fs::write(&path, bytes).with_context(|| format!("write {}", path.display()))?;
        }
        Ok(hash)
    }

    pub fn body(&self, hash: &str) -> Result<Vec<u8>> {
        let path = self.root.join("bodies").join(hash);
        std::fs::read(&path).with_context(|| format!("read {}", path.display()))
    }

    pub fn save(&self, archive: &Archive, graph: &Graph) -> Result<()> {
        write_json(&self.root.join("archive.json"), archive)?;
        write_json(&self.root.join("graph.json"), graph)
    }

    pub fn load(&self) -> Result<(Archive, Graph)> {
        Ok((
            read_json(&self.root.join("archive.json"))?,
            read_json(&self.root.join("graph.json"))?,
        ))
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let json = serde_json::to_vec_pretty(value)?;
    std::fs::write(path, json).with_context(|| format!("write {}", path.display()))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(method: &str, url: &str, body: Option<&str>, resp: &str) -> Exchange {
        Exchange {
            method: method.into(),
            url: url.into(),
            resource_type: "Fetch".into(),
            variant: None,
            request_body: body.map(Into::into),
            status: 200,
            headers: vec![],
            body: Some(resp.into()),
        }
    }

    #[test]
    fn api_endpoints_group_by_method_and_path() {
        let mut doc = exchange("GET", "https://a.com/", None, "r");
        doc.resource_type = "Document".into();
        let ex = vec![
            doc,
            exchange("GET", "https://a.com/api/items?page=1", None, "r"),
            exchange("GET", "https://a.com/api/items?page=2", None, "r"),
            exchange("POST", "https://a.com/api/items", Some("b"), "r"),
        ];
        let eps = api_endpoints(&ex);
        assert_eq!(eps.len(), 2);
        assert_eq!((eps[0].method.as_str(), eps[0].calls), ("GET", 2));
        assert_eq!(eps[0].url, "https://a.com/api/items");
        assert_eq!((eps[1].method.as_str(), eps[1].calls), ("POST", 1));
    }

    #[test]
    fn normalize_ignores_fragment_and_query_order() {
        assert_eq!(
            normalize_url("https://a.com/x?b=2&a=1#top"),
            normalize_url("https://a.com/x?a=1&b=2")
        );
        assert_eq!(normalize_url("https://a.com/x?"), "https://a.com/x");
    }

    #[test]
    fn lookup_prefers_exact_then_first_recording() {
        let ex = vec![
            exchange("POST", "https://a.com/api", Some("h1"), "r1"),
            exchange("POST", "https://a.com/api", Some("h2"), "r2"),
            exchange("GET", "https://a.com/api", None, "r3"),
            exchange("GET", "https://a.com/api", None, "r4"),
        ];
        let idx = ReplayIndex::new(&ex);
        let key =
            |m: &str, u: &str, b: Option<&str>| RequestKey::new(m, u, None, b.map(Into::into));
        assert_eq!(
            idx.lookup(&key("POST", "https://a.com/api", Some("h2"))),
            Some(Match::Exact(1))
        );
        assert_eq!(
            idx.lookup(&key("POST", "https://a.com/api", Some("zz"))),
            Some(Match::BodyDiffers(0))
        );
        assert_eq!(
            idx.lookup(&key("GET", "https://a.com/api#f", None)),
            Some(Match::Exact(2))
        );
        assert_eq!(idx.lookup(&key("DELETE", "https://a.com/api", None)), None);
    }

    #[test]
    fn next_rsc_payload_and_html_are_distinct_recordings() {
        let html = exchange("GET", "https://a.com/leads", None, "html");
        let mut tree = exchange("GET", "https://a.com/leads?_rsc=tree1", None, "tree");
        tree.variant = request_variant(&[("RSC".into(), "1".into())]);
        let mut page = exchange("GET", "https://a.com/leads?_rsc=page2", None, "page");
        page.variant = tree.variant.clone();
        let idx = ReplayIndex::new(&[html, tree, page]);
        let rsc = |u: &str| RequestKey::new("GET", u, Some("rsc".into()), None);
        assert_eq!(
            idx.lookup(&rsc("https://a.com/leads?_rsc=page2")),
            Some(Match::Exact(2)),
            "_rsc names the payload"
        );
        assert_eq!(idx.lookup(&rsc("https://a.com/leads?_rsc=other")), None);
        assert_eq!(
            idx.lookup(&RequestKey::new("GET", "https://a.com/leads", None, None)),
            Some(Match::Exact(0))
        );
        let prefetch = [
            ("rsc".into(), "1".into()),
            ("Next-Router-Prefetch".into(), "1".into()),
        ];
        assert_eq!(request_variant(&prefetch).as_deref(), Some("rsc-prefetch"));
    }
}
