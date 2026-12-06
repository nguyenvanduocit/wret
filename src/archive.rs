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

use crate::failure::Failure;
use crate::graph::Graph;
use crate::stream::Stream;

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
    #[serde(default)]
    pub request_headers: Vec<(String, String)>,
    pub status: i64,
    pub headers: Vec<(String, String)>,
    /// sha256 of the response body; `None` for bodiless responses (redirects, 204).
    pub body: Option<String>,
}

/// Archive format written by this wret. Archives without a `format` field are format 1.
pub const FORMAT: u32 = 3;

/// First format that records WebSocket and EventSource streams.
const STREAMS_FORMAT: u32 = 3;

fn format_1() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Archive {
    #[serde(default = "format_1")]
    pub format: u32,
    pub root_url: String,
    /// When the capture started (ms since the Unix epoch). Every document's
    /// clock starts here, in capture and replay alike, so URLs a page builds
    /// from the time (cache busters, date paths) are the ones recorded.
    /// `None` leaves the page clock alone.
    #[serde(default)]
    pub clock_ms: Option<i64>,
    pub exchanges: Vec<Exchange>,
    /// WebSocket and EventSource connections, in opening order.
    #[serde(default)]
    pub streams: Vec<Stream>,
    #[serde(default)]
    pub report: Option<CaptureReport>,
}

impl Archive {
    /// The recorded streams, or `None` when the archive predates stream
    /// recording: replay then leaves the page's `WebSocket` and `EventSource` alone
    /// instead of reporting every connection as missing.
    pub fn recorded_streams(&self) -> Option<&[Stream]> {
        (self.format >= STREAMS_FORMAT).then_some(self.streams.as_slice())
    }
}

/// Identifies one recorded exchange without carrying its bodies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestRef {
    pub method: String,
    pub url: String,
    pub variant: Option<String>,
    pub resource_type: String,
    pub status: i64,
}

impl RequestRef {
    pub fn of(exchange: &Exchange) -> RequestRef {
        RequestRef {
            method: exchange.method.clone(),
            url: exchange.url.clone(),
            variant: exchange.variant.clone(),
            resource_type: exchange.resource_type.clone(),
            status: exchange.status,
        }
    }
}

/// What a capture left out or struggled with.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CaptureReport {
    pub skipped_dangerous: usize,
    pub unreachable: usize,
    pub hit_state_limit: bool,
    pub slow: Vec<String>,
    pub failed: Vec<String>,
    /// Same-origin links left out by `--include`/`--exclude` or the default
    /// deny list. Links to other origins are not listed.
    pub excluded: Vec<String>,
    pub sourcemaps_missing: Vec<String>,
    /// Requests that were still open when a settle timed out and may stay open
    /// by design (long-poll, streams): URLs without query, sorted. Replay holds
    /// them open instead of reporting them missing.
    #[serde(default)]
    pub never_finished: Vec<String>,
}

/// Content hash used to name body files.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// URL without query and fragment: how settle names a request that never finishes.
pub fn strip_query(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or_default().to_string()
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

/// Distinct `scheme://host:port` origins of the given URLs, sorted.
pub fn origins_of<'a>(urls: impl Iterator<Item = &'a str>) -> Vec<String> {
    let set: std::collections::BTreeSet<String> = urls
        .filter_map(|u| Url::parse(u).ok())
        .map(|u| u.origin().ascii_serialization())
        .filter(|o| o != "null")
        .collect();
    set.into_iter().collect()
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
    /// Every recording per key without body, in recording order (byte-range candidates).
    all: HashMap<RequestKey, Vec<usize>>,
}

impl ReplayIndex {
    pub fn new(exchanges: &[Exchange]) -> Self {
        let mut index = Self::default();
        for (i, ex) in exchanges.iter().enumerate() {
            let key = RequestKey::of(ex);
            index.loose.entry(key.without_body()).or_insert(i);
            index.all.entry(key.without_body()).or_default().push(i);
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

    /// All recordings of this request regardless of body, in recording order.
    pub fn candidates(&self, key: &RequestKey) -> &[usize] {
        self.all
            .get(&key.without_body())
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

/// One byte range from a `Range: bytes=...` request header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRange {
    /// `bytes=start-` or `bytes=start-end` (end inclusive).
    From { start: u64, end: Option<u64> },
    /// `bytes=-n`: the last n bytes.
    Suffix(u64),
}

/// Parses a single-range `Range` header; multi-range requests are not supported.
pub fn parse_range(header: &str) -> Option<ByteRange> {
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        return b.parse().ok().map(ByteRange::Suffix);
    }
    let start = a.parse().ok()?;
    let end = if b.is_empty() {
        None
    } else {
        Some(b.parse().ok()?)
    };
    Some(ByteRange::From { start, end })
}

/// Where a recorded body sits in the full resource: `(offset, total)`.
/// A 200 body is the whole resource; a 206 body is described by `Content-Range`.
pub fn recorded_span(
    status: i64,
    headers: &[(String, String)],
    body_len: u64,
) -> Option<(u64, u64)> {
    match status {
        200 => Some((0, body_len)),
        206 => {
            let value = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-range"))?
                .1
                .trim();
            let (span, total) = value.strip_prefix("bytes ")?.split_once('/')?;
            let (start, _) = span.split_once('-')?;
            let offset: u64 = start.trim().parse().ok()?;
            let total = total.trim().parse().unwrap_or(offset + body_len);
            Some((offset, total))
        }
        _ => None,
    }
}

/// The absolute inclusive byte span to answer `range` with, if the recorded
/// body (starting at `offset`, `len` bytes, resource `total` bytes) holds all of it.
pub fn plan_range(range: ByteRange, offset: u64, len: u64, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let (start, end) = match range {
        ByteRange::From { start, end } => (start, end.unwrap_or(total - 1).min(total - 1)),
        ByteRange::Suffix(n) => (total.saturating_sub(n), total - 1),
    };
    let covered = start <= end && start >= offset && end < offset + len;
    covered.then_some((start, end))
}

/// A `206 Partial Content` answer cut out of a recorded body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialReply {
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Answers `range` from the recorded exchange `ex` (whose body is `body`), if
/// that recording holds every requested byte.
pub fn range_reply(range: ByteRange, ex: &Exchange, body: &[u8]) -> Option<PartialReply> {
    let len = body.len() as u64;
    let (offset, total) = recorded_span(ex.status, &ex.headers, len)?;
    let (start, end) = plan_range(range, offset, len, total)?;
    let from = usize::try_from(start - offset).ok()?;
    let to = usize::try_from(end - offset).ok()?;
    let mut headers: Vec<(String, String)> = ex
        .headers
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("content-range"))
        .cloned()
        .collect();
    headers.push((
        "Content-Range".into(),
        format!("bytes {start}-{end}/{total}"),
    ));
    Some(PartialReply {
        headers,
        body: body.get(from..=to)?.to_vec(),
    })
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

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn open_unclassified(root: &Path) -> Result<Self> {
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

    pub fn open(root: &Path) -> Result<Self> {
        Self::open_unclassified(root).context(Failure::Archive)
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
        self.load_unclassified().context(Failure::Archive)
    }

    fn load_unclassified(&self) -> Result<(Archive, Graph)> {
        let archive: Archive = read_json(&self.root.join("archive.json"))?;
        if archive.format > FORMAT {
            anyhow::bail!(
                "archive format {} is newer than this wret supports ({FORMAT})",
                archive.format
            );
        }
        Ok((archive, read_json(&self.root.join("graph.json"))?))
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
            request_headers: vec![],
            status: 200,
            headers: vec![],
            body: Some(resp.into()),
        }
    }

    #[test]
    fn loads_pre_format_archive() -> anyhow::Result<()> {
        let a: Archive =
            serde_json::from_str(r#"{"root_url":"https://a/","clock_ms":5,"exchanges":[]}"#)?;
        assert_eq!((a.format, a.clock_ms), (1, Some(5)));
        let a: Archive = serde_json::from_str(r#"{"root_url":"https://a/","exchanges":[]}"#)?;
        assert_eq!((a.format, a.clock_ms), (1, None));
        let e: Exchange = serde_json::from_str(
            r#"{"method":"GET","url":"u","resource_type":"Fetch","variant":null,
                "request_body":null,"status":200,"headers":[],"body":null}"#,
        )?;
        assert_eq!(e.request_headers, vec![]);
        Ok(())
    }

    #[test]
    fn rejects_newer_format() -> anyhow::Result<()> {
        let tmp = std::env::temp_dir().join(format!("wret-fmt-{}", std::process::id()));
        std::fs::create_dir_all(&tmp)?;
        std::fs::write(
            tmp.join("archive.json"),
            r#"{"format":4,"root_url":"https://a/","exchanges":[]}"#,
        )?;
        std::fs::write(tmp.join("graph.json"), r#"{"states":[],"edges":[]}"#)?;
        let err = ArchiveDir::open(&tmp)?.load().err();
        std::fs::remove_dir_all(&tmp)?;
        let msg = format!(
            "{:#}",
            err.ok_or_else(|| anyhow::anyhow!("load succeeded"))?
        );
        assert!(msg.contains("format 4"), "{msg}");
        Ok(())
    }

    #[test]
    fn byte_ranges_are_cut_from_any_recording_that_covers_them() {
        assert_eq!(
            parse_range("bytes=6-10"),
            Some(ByteRange::From {
                start: 6,
                end: Some(10)
            })
        );
        assert_eq!(
            parse_range("bytes=0-"),
            Some(ByteRange::From {
                start: 0,
                end: None
            })
        );
        assert_eq!(parse_range("bytes=-4"), Some(ByteRange::Suffix(4)));
        assert_eq!(parse_range("bytes=0-1,4-5"), None);
        // full 200 body of 12 bytes
        assert_eq!(recorded_span(200, &[], 12), Some((0, 12)));
        let from = |s, e| ByteRange::From { start: s, end: e };
        assert_eq!(plan_range(from(6, Some(10)), 0, 12, 12), Some((6, 10)));
        assert_eq!(plan_range(from(6, None), 0, 12, 12), Some((6, 11)));
        assert_eq!(plan_range(ByteRange::Suffix(4), 0, 12, 12), Some((8, 11)));
        // 206 chunk holding bytes 0-4 of 12 cannot answer 6-10
        let chunk = [("Content-Range".to_string(), "bytes 0-4/12".to_string())];
        assert_eq!(recorded_span(206, &chunk, 5), Some((0, 12)));
        assert_eq!(plan_range(from(6, Some(10)), 0, 5, 12), None);
        assert_eq!(plan_range(from(1, Some(3)), 0, 5, 12), Some((1, 3)));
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
