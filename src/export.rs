//! `wret export`: a folder an AI agent reads to rebuild a site (screens, APIs,
//! assets). Pure core (paths, index, markdown) plus the `write` shell at the end.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use percent_encoding::percent_decode_str;
use serde::Serialize;
use serde_json::{Value, json};
use url::Url;

use crate::archive::{Archive, ArchiveDir, Exchange, sha256_hex, strip_query};
use crate::graph::{Action, Graph, State, StateId};
use crate::openapi::{build_spec, template_path};
use crate::sourcemap;

/// Marker file that makes a directory a previous export `write` may replace.
const MARKER: &str = ".wret-export";

const MAX_SEGMENT_BYTES: usize = 100;
const KEPT_SEGMENT_BYTES: usize = 80;

fn hex8(text: &str) -> String {
    sha256_hex(text.as_bytes()).chars().take(8).collect()
}

fn sanitize_char(c: char) -> char {
    if c.is_control() || "/\\:*?\"<>|".contains(c) {
        '_'
    } else {
        c
    }
}

/// Percent-decode and sanitize one path segment; `None` when nothing is left.
fn clean_segment(raw: &str) -> Option<String> {
    let decoded = percent_decode_str(raw).decode_utf8_lossy();
    if matches!(decoded.as_ref(), "" | "." | "..") {
        return None;
    }
    let segment: String = decoded.chars().map(sanitize_char).collect();
    if segment.len() <= MAX_SEGMENT_BYTES {
        return Some(segment);
    }
    let (stem, ext) = split_extension(&segment);
    let mut end = KEPT_SEGMENT_BYTES.min(stem.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{}~{}{ext}", &stem[..end], hex8(&decoded)))
}

/// `("name", ".ext")` when the name ends in a short alphanumeric extension.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot)
            if dot > 0
                && (2..=11).contains(&(name.len() - dot))
                && name[dot + 1..].chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            name.split_at(dot)
        }
        _ => (name, ""),
    }
}

/// `name~<8 hex of url>` with the tag before the extension.
fn tagged(path: &mut PathBuf, url: &str) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let renamed = match name.rfind('.') {
        Some(dot) => format!("{}~{}{}", &name[..dot], hex8(url), &name[dot..]),
        None => format!("{name}~{}", hex8(url)),
    };
    path.set_file_name(renamed);
}

/// `<host>[_<port>]`, sanitized: the folder of a URL's files.
fn host_dir(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let dir = match url.port() {
        Some(port) => format!("{host}_{port}"),
        None => host.to_string(),
    };
    Some(dir.chars().map(sanitize_char).collect())
}

/// Relative file path `assets/<host>[_<port>]/<path>` for a recorded URL.
/// `None` for anything that is not http(s).
pub fn asset_path(url: &str) -> Option<PathBuf> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host_dir = host_dir(&parsed)?;
    let raw_path = parsed.path();
    let mut segments: Vec<String> = raw_path.split('/').filter_map(clean_segment).collect();
    if raw_path.ends_with('/') || segments.is_empty() {
        segments.push("index.html".to_string());
    }
    if let (Some(query), Some(last)) = (parsed.query(), segments.last_mut()) {
        let tag = hex8(query);
        *last = match last.rfind('.') {
            Some(dot) => format!("{}~{tag}{}", &last[..dot], &last[dot..]),
            None => format!("{last}~{tag}"),
        };
    }

    let mut path = PathBuf::from("assets");
    path.push(host_dir);
    path.extend(segments);
    Some(path)
}

/// Make paths that are equal or differ only by ASCII case distinct, for
/// case-insensitive file systems. `paths[i]` belongs to `urls[i]`; the caller
/// passes url-sorted order, so the later path of a clash (exact duplicates
/// included) gets `~<8 hex of its url>`.
pub fn dedupe_case(paths: &mut [PathBuf], urls: &[String]) {
    debug_assert_eq!(paths.len(), urls.len());
    let mut seen = HashSet::new();
    for (path, url) in paths.iter_mut().zip(urls) {
        if seen.insert(path.to_string_lossy().to_ascii_lowercase()) {
            continue;
        }
        tagged(path, url);
        seen.insert(path.to_string_lossy().to_ascii_lowercase());
    }
}

/// A file cannot share its path with a directory (`/api/items` next to
/// `/api/items/1`): such files get `~<8 hex of their url>`. Case-insensitive.
fn separate_dirs(paths: &mut [PathBuf], urls: &[String]) {
    debug_assert_eq!(paths.len(), urls.len());
    let dirs: HashSet<String> = paths
        .iter()
        .flat_map(|p| p.ancestors().skip(1))
        .map(|d| d.to_string_lossy().to_ascii_lowercase())
        .collect();
    for (path, url) in paths.iter_mut().zip(urls) {
        if dirs.contains(&path.to_string_lossy().to_ascii_lowercase()) {
            tagged(path, url);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Index {
    pub root_url: String,
    pub format: u32,
    pub screens: Vec<ScreenEntry>,
    pub apis: Vec<ApiEntry>,
    pub assets: Vec<AssetEntry>,
    /// Original source files unpacked from source maps. Filled by `write`
    /// (it needs the map bodies); empty from `index` alone.
    pub sources: Vec<SourceEntry>,
    pub gaps: Vec<Gap>,
}

/// One original source file in a source map. When several maps hold the same
/// path, the first entry's content is the file written; later ones are listed only.
#[derive(Debug, Serialize)]
pub struct SourceEntry {
    /// `sources/<host>/<path>`, relative to the export folder.
    pub path: String,
    /// The map's URL, or `inline in <asset url>` for a `data:` map.
    pub map_url: String,
}

#[derive(Debug, Serialize)]
pub struct ScreenEntry {
    pub id: StateId,
    pub dir: String,
    pub url: String,
    pub title: String,
    pub has_screenshot: bool,
}

#[derive(Debug, Serialize)]
pub struct ApiEntry {
    pub method: String,
    /// Templated (`/api/items/{id}`), as in `api/openapi.json`.
    pub path: String,
    pub statuses: Vec<i64>,
    /// Times the endpoint was requested across all recorded actions (`Graph.calls`);
    /// for an archive without calls, the number of recorded exchanges.
    pub calls: usize,
    /// Screens shown after the actions that made this call.
    pub screens: Vec<StateId>,
}

#[derive(Debug, Serialize)]
pub struct AssetEntry {
    pub url: String,
    pub file: String,
    pub resource_type: String,
    pub status: i64,
    /// Body hash of the written file (in the archive's `bodies/`).
    pub body: String,
    /// Every other body recorded for this URL (not written).
    pub alternates: Vec<Alternate>,
}

/// Another recorded body of an asset's URL.
#[derive(Debug, Serialize)]
pub struct Alternate {
    pub method: String,
    pub status: i64,
    pub resource_type: String,
    pub variant: Option<String>,
    pub body: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Gap {
    pub kind: String,
    pub detail: String,
    pub fix: String,
}

fn is_api(resource_type: &str) -> bool {
    matches!(resource_type, "Xhr" | "Fetch")
}

/// `(METHOD, templated path)` of an API request.
fn api_key(method: &str, url: &str) -> Option<(String, String)> {
    let url = Url::parse(url).ok()?;
    Some((method.to_ascii_uppercase(), template_path(url.path()).0))
}

/// How many times each API operation was requested across all recorded actions.
fn api_requests(graph: &Graph) -> BTreeMap<(String, String), usize> {
    let mut counts: BTreeMap<_, usize> = BTreeMap::new();
    for calls in &graph.calls {
        for r in calls.requests.iter().filter(|r| is_api(&r.resource_type)) {
            if let Some(key) = api_key(&r.method, &r.url) {
                *counts.entry(key).or_default() += 1;
            }
        }
    }
    counts
}

/// Which screens each API operation was called for: the `to` of every `Calls`.
fn api_screens(graph: &Graph) -> BTreeMap<(String, String), BTreeSet<StateId>> {
    let mut screens: BTreeMap<_, BTreeSet<StateId>> = BTreeMap::new();
    for calls in &graph.calls {
        for r in calls.requests.iter().filter(|r| is_api(&r.resource_type)) {
            if let Some(key) = api_key(&r.method, &r.url) {
                screens.entry(key).or_default().insert(calls.to);
            }
        }
    }
    screens
}

pub fn index(archive: &Archive, graph: &Graph) -> Index {
    let screens = graph
        .states
        .iter()
        .map(|s| ScreenEntry {
            id: s.id,
            dir: screen_dir(s),
            url: s.url.clone(),
            title: s.title.clone(),
            has_screenshot: s.screenshot.is_some(),
        })
        .collect();

    let called = api_screens(graph);
    let mut apis: BTreeMap<(String, String), ApiEntry> = BTreeMap::new();
    for ex in archive
        .exchanges
        .iter()
        .filter(|e| is_api(&e.resource_type))
    {
        let Some(key) = api_key(&ex.method, &ex.url) else {
            continue;
        };
        let api = apis.entry(key.clone()).or_insert_with(|| ApiEntry {
            method: key.0.clone(),
            path: key.1.clone(),
            statuses: vec![],
            calls: 0,
            screens: called.get(&key).into_iter().flatten().copied().collect(),
        });
        api.calls += 1;
        if !api.statuses.contains(&ex.status) {
            api.statuses.push(ex.status);
        }
    }
    if !graph.calls.is_empty() {
        let requested = api_requests(graph);
        for (key, api) in &mut apis {
            api.calls = requested.get(key).copied().unwrap_or(0);
        }
    }
    let mut apis: Vec<ApiEntry> = apis.into_values().collect();
    apis.sort_by(|a, b| (&a.path, &a.method).cmp(&(&b.path, &b.method)));

    Index {
        root_url: archive.root_url.clone(),
        format: archive.format,
        screens,
        apis,
        assets: assets(&archive.exchanges),
        sources: Vec::new(),
        gaps: gaps(archive, graph),
    }
}

/// One file per recorded URL, at a unique path, sorted by URL. The asset is
/// the first whole success (2xx but not 206) in archive order, else the first
/// body; every other body of that URL is an alternate.
fn assets(exchanges: &[Exchange]) -> Vec<AssetEntry> {
    let mut recorded: BTreeMap<&str, Vec<&Exchange>> = BTreeMap::new();
    for ex in exchanges.iter().filter(|e| e.body.is_some()) {
        recorded.entry(&ex.url).or_default().push(ex);
    }
    let whole = |ex: &&Exchange| (200..300).contains(&ex.status) && ex.status != 206;
    let by_url: BTreeMap<&str, (&Exchange, Vec<Alternate>)> = recorded
        .into_iter()
        .filter_map(|(url, all)| {
            let chosen = all.iter().position(whole).unwrap_or(0);
            let ex = *all.get(chosen)?;
            let alternates = all
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != chosen)
                .map(|(_, a)| Alternate {
                    method: a.method.clone(),
                    status: a.status,
                    resource_type: a.resource_type.clone(),
                    variant: a.variant.clone(),
                    body: a.body.clone(),
                })
                .collect();
            Some((url, (ex, alternates)))
        })
        .collect();
    let (urls, mut paths): (Vec<String>, Vec<PathBuf>) = by_url
        .keys()
        .filter_map(|url| Some((url.to_string(), asset_path(url)?)))
        .unzip();
    dedupe_case(&mut paths, &urls);
    separate_dirs(&mut paths, &urls);
    let mut by_url = by_url;
    urls.into_iter()
        .zip(paths)
        .filter_map(|(url, path)| {
            let (ex, alternates) = by_url.remove(url.as_str())?;
            Some(AssetEntry {
                resource_type: ex.resource_type.clone(),
                status: ex.status,
                body: ex.body.clone()?,
                file: path.to_string_lossy().into_owned(),
                alternates,
                url,
            })
        })
        .collect()
}

/// Original sources of every source map that a recorded script or stylesheet
/// references and the archive holds (recorded 2xx body or `data:` URL), at
/// `sources/<host of the asset>/<unpacked path>`. Content is `Some` for the
/// file to write: the first of each path (case-insensitive), unless another
/// written path needs that path as a directory.
pub fn sources(
    exchanges: &[Exchange],
    body: impl Fn(&str) -> Option<Vec<u8>>,
) -> Vec<(SourceEntry, Option<String>)> {
    let recorded = |url: &str| {
        exchanges
            .iter()
            .find(|e| e.url == url && (200..300).contains(&e.status))
            .and_then(|e| body(e.body.as_deref()?))
    };
    let mut maps_seen = HashSet::new();
    let mut paths_seen = HashSet::new();
    let mut out = Vec::new();
    for ex in exchanges
        .iter()
        .filter(|e| matches!(e.resource_type.as_str(), "Script" | "Stylesheet"))
    {
        let Some(asset) = ex.body.as_deref().and_then(&body) else {
            continue;
        };
        let Some(map_url) = sourcemap::map_url(&ex.url, &ex.headers, &asset) else {
            continue;
        };
        let Some(host) = Url::parse(&ex.url).ok().as_ref().and_then(host_dir) else {
            continue;
        };
        if !maps_seen.insert(map_url.clone()) {
            continue;
        }
        let (map, label) = match sourcemap::decode_data_url(&map_url) {
            Some(bytes) => (Some(bytes), format!("inline in {}", ex.url)),
            None => (recorded(&map_url), map_url),
        };
        for (unpacked, content) in sourcemap::unpack(&map.unwrap_or_default()) {
            let mut path = PathBuf::from("sources");
            path.push(&host);
            path.extend(
                unpacked
                    .iter()
                    .filter_map(|seg| clean_segment(&seg.to_string_lossy())),
            );
            let path = path.to_string_lossy().into_owned();
            let first = paths_seen.insert(path.to_ascii_lowercase());
            let entry = SourceEntry {
                path,
                map_url: label.clone(),
            };
            out.push((entry, first.then_some(content)));
        }
    }
    let dirs: HashSet<String> = out
        .iter()
        .filter(|(_, c)| c.is_some())
        .flat_map(|(e, _)| Path::new(&e.path).ancestors().skip(1))
        .map(|d| d.to_string_lossy().to_ascii_lowercase())
        .collect();
    for (entry, content) in &mut out {
        if dirs.contains(&entry.path.to_ascii_lowercase()) {
            *content = None;
        }
    }
    out
}

fn gap(kind: &str, detail: String, fix: &str) -> Gap {
    Gap {
        kind: kind.into(),
        detail,
        fix: fix.into(),
    }
}

fn listed(what: &str, urls: &[String]) -> String {
    format!("{} {what}: {}", urls.len(), urls.join(", "))
}

fn gaps(archive: &Archive, graph: &Graph) -> Vec<Gap> {
    let mut gaps = Vec::new();
    if let Some(r) = &archive.report {
        if r.skipped_dangerous > 0 {
            let detail = format!(
                "{} clicks on data-changing labels or POST forms skipped",
                r.skipped_dangerous
            );
            gaps.push(gap("skipped_dangerous", detail, "--click-everything"));
        }
        if r.unreachable > 0 {
            let detail = format!(
                "{} times a recorded state could not be reached again",
                r.unreachable
            );
            gaps.push(gap(
                "unreachable",
                detail,
                "reduce non-determinism or --depth",
            ));
        }
        if r.hit_state_limit {
            let detail = "exploration stopped at the state limit; more states exist".into();
            gaps.push(gap("state_limit", detail, "--max-states"));
        }
        let lists = [
            (
                "slow",
                &r.slow,
                "resources still loading at the settle timeout",
                "--settle-max-ms",
            ),
            (
                "failed",
                &r.failed,
                "requests failed",
                "check --proxy / site availability",
            ),
            (
                "excluded",
                &r.excluded,
                "pages excluded from exploration",
                "--include / --no-default-excludes",
            ),
            (
                "sourcemap_missing",
                &r.sourcemaps_missing,
                "source maps referenced but not found",
                "map not served (or needs login: --profile-dir)",
            ),
        ];
        for (kind, urls, what, fix) in lists {
            if !urls.is_empty() {
                gaps.push(gap(kind, listed(what, urls), fix));
            }
        }
        // Recording runs per response, so a request still open at the settle
        // timeout may have finished and been recorded later: no gap for it.
        let recorded: HashSet<String> = archive
            .exchanges
            .iter()
            .map(|e| strip_query(&e.url))
            .collect();
        for url in r.never_finished.iter().filter(|u| !recorded.contains(*u)) {
            gaps.push(gap(
                "never_finished",
                url.clone(),
                "expected: replay holds it open like the live site",
            ));
        }
    }
    let fix = "recapture with this wret";
    if graph.calls.is_empty() && !graph.edges.is_empty() {
        gaps.push(gap(
            "missing_section",
            "no UI→API calls recorded".into(),
            fix,
        ));
    }
    if !graph.states.is_empty() && graph.states.iter().all(|s| s.dom.is_none()) {
        gaps.push(gap("missing_section", "no screen snapshots".into(), fix));
    }
    gaps
}

/// A markdown table cell: no pipes or line breaks.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\n', '\r'], " ")
}

pub fn index_md(index: &Index) -> String {
    let mut md = format!(
        "# wret export of {}\n\nRoot URL: {} (archive format {}). {} screens, {} API operations, {} assets, {} gaps.\n\n",
        index.root_url,
        index.root_url,
        index.format,
        index.screens.len(),
        index.apis.len(),
        index.assets.len(),
        index.gaps.len()
    );
    md.push_str(
        "## How to read this folder\n\n\
         - `INDEX.md`: this file. `index.json`: the same content, machine-readable (plus every asset, its status and the other bodies recorded for its URL).\n\
         - `screens/<id>-<slug>/`: one folder per UI state: `screen.png` (screenshot), `dom.html` (DOM after JS), `text.md` (visible text), `screen.json` (how to reach it, its actions and the requests each made).\n\
         - `api/openapi.json`: OpenAPI 3.1 of the recorded XHR/fetch traffic; `x-wret-screens` names the screens that call each operation.\n\
         - `api/flows.md`: per user action, the requests it made. `api/auth.md`: auth headers and cookies, values exactly as recorded.\n\
         - `api/examples/<operationId>/`: one recorded `request.json` and `response.json` per operation.\n\
         - `assets/<host>/<path>`: per URL the first whole success body recorded (else the first body); a query string becomes `~<8 hex>` before the extension, a directory URL `index.html`.\n\
         - `sources/<host>/<path>`: original source files unpacked from the site's source maps (`sourcesContent`); `index.json` `sources` names each file's map. When two maps hold the same path, the first is written and the later ones are only listed.\n\n",
    );
    md.push_str(
        "## Screens\n\n| id | folder | title | url | screenshot |\n|---|---|---|---|---|\n",
    );
    for s in &index.screens {
        let shot = if s.has_screenshot { "yes" } else { "no" };
        let _ = writeln!(
            md,
            "| {} | `screens/{}` | {} | {} | {shot} |",
            s.id,
            s.dir,
            cell(&s.title),
            cell(&s.url)
        );
    }
    md.push_str(
        "\n## APIs\n\n| method | path | statuses | calls | screens |\n|---|---|---|---|---|\n",
    );
    for a in &index.apis {
        let join = |v: Vec<String>| v.join(", ");
        let statuses = join(a.statuses.iter().map(i64::to_string).collect());
        let screens = join(a.screens.iter().map(usize::to_string).collect());
        let _ = writeln!(
            md,
            "| {} | {} | {statuses} | {} | {screens} |",
            a.method,
            cell(&a.path),
            a.calls
        );
    }
    md.push_str("\n## Gaps\n\n");
    if index.gaps.is_empty() {
        md.push_str("None recorded.\n");
    }
    for g in &index.gaps {
        let _ = writeln!(md, "- **{}**: {}. Fix: {}", g.kind, g.detail, g.fix);
    }
    md
}

/// `<id>-<slug>`: the title's lowercase ASCII words joined by `-`, at most 40 chars.
pub fn screen_dir(state: &State) -> String {
    let words: Vec<String> = state
        .title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let mut slug = words.join("-");
    slug.truncate(40);
    let slug = slug.trim_end_matches('-');
    let slug = if slug.is_empty() { "screen" } else { slug };
    format!("{}-{slug}", state.id)
}

fn action_text(action: &Action) -> String {
    match action {
        Action::Click { label, .. } => format!("click '{label}'"),
        Action::Navigate { url } => format!("open {url}"),
        Action::Fill { label, fields, .. } => {
            let values: Vec<String> = fields
                .iter()
                .map(|f| format!("{}={}", f.name, f.value))
                .collect();
            format!("fill '{label}' ({})", values.join(", "))
        }
    }
}

pub fn flows_md(graph: &Graph) -> String {
    let mut md = String::from(
        "# Flows\n\nPer user action: the screen it starts from, the screen it shows, and the document and API requests it made.\n\n",
    );
    if graph.calls.is_empty() {
        md.push_str("No UI→API calls recorded (archive from an older wret).\n");
    }
    for c in &graph.calls {
        let from = c.from.map_or("start".to_string(), |id| id.to_string());
        let requests: Vec<String> = c
            .requests
            .iter()
            .filter(|r| is_api(&r.resource_type) || r.resource_type == "Document")
            .map(|r| {
                let path = Url::parse(&r.url).map_or(r.url.clone(), |u| u.path().to_string());
                format!("{} {path} ({})", r.method, r.status)
            })
            .collect();
        let _ = writeln!(
            md,
            "- screen {from} → {} → screen {}: {}",
            action_text(&c.action),
            c.to,
            if requests.is_empty() {
                "no requests".to_string()
            } else {
                requests.join(", ")
            }
        );
    }
    md
}

fn is_auth_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "authorization" | "cookie" | "x-api-key")
        || name.starts_with("x-csrf-")
        || (name.starts_with("x-") && name.ends_with("-token"))
}

fn url_path(url: &str) -> String {
    Url::parse(url).map_or(url.to_string(), |u| u.path().to_string())
}

pub fn auth_md(exchanges: &[Exchange]) -> String {
    // (header, value) → API paths that sent it, and how many other requests did.
    let mut sent: BTreeMap<(String, &str), (BTreeSet<String>, usize)> = BTreeMap::new();
    // Cookie name → paths of the requests that sent it.
    let mut cookies: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for ex in exchanges {
        for (name, value) in ex.request_headers.iter().filter(|(n, _)| is_auth_header(n)) {
            let entry = sent.entry((name.to_ascii_lowercase(), value)).or_default();
            match api_key(&ex.method, &ex.url).filter(|_| is_api(&ex.resource_type)) {
                Some((_, path)) => {
                    entry.0.insert(path);
                }
                None => entry.1 += 1,
            }
        }
        for (_, value) in ex
            .request_headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("cookie"))
        {
            for pair in value.split(';') {
                let name = pair.split('=').next().unwrap_or_default().trim();
                if !name.is_empty() {
                    cookies.entry(name).or_default().insert(url_path(&ex.url));
                }
            }
        }
    }
    let mut md = String::from("# Auth\n\nValues exactly as recorded.\n\n## Request headers\n\n");
    if sent.is_empty() {
        md.push_str(
            "None of `authorization`, `cookie`, `x-api-key`, `x-csrf-*`, `x-*-token` was sent.\n",
        );
    }
    for ((name, value), (paths, others)) in &sent {
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let _ = writeln!(
            md,
            "- `{name}: {value}`\n  - API paths: {}\n  - other requests: {others}",
            if paths.is_empty() {
                "none".to_string()
            } else {
                paths.join(", ")
            }
        );
    }
    md.push_str("\n## Cookies the browser sent\n\n");
    md.push_str("Set-Cookie headers are not visible at capture.\n\n");
    if cookies.is_empty() {
        md.push_str("No recorded request carried a `cookie` header.\n");
    }
    for (name, paths) in &cookies {
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let _ = writeln!(md, "- `{name}` sent to: {}", paths.join(", "));
    }
    md
}

/// Adds `x-wret-screens: [ids]` to each operation some recorded action called.
pub fn annotate_screens(spec: &mut Value, graph: &Graph) {
    for ((method, path), screens) in api_screens(graph) {
        let op = spec
            .get_mut("paths")
            .and_then(|p| p.get_mut(&path))
            .and_then(|item| item.get_mut(method.to_ascii_lowercase()));
        if let Some(Value::Object(op)) = op {
            op.insert("x-wret-screens".into(), json!(screens));
        }
    }
}

/// The actions of a shortest path from the root (state 0) to `to`; empty for
/// the root and for states no recorded edge leads to.
fn reached_by(graph: &Graph, to: StateId) -> Vec<Action> {
    let mut prev: HashMap<StateId, usize> = HashMap::new();
    let mut queue = VecDeque::from([0]);
    while let Some(at) = queue.pop_front() {
        if at == to {
            break;
        }
        for i in graph.outgoing(at) {
            let next = graph.edges[i].to;
            if next != 0 && !prev.contains_key(&next) {
                prev.insert(next, i);
                queue.push_back(next);
            }
        }
    }
    let mut actions = Vec::new();
    let mut at = to;
    while let Some(&i) = prev.get(&at) {
        actions.push(graph.edges[i].action.clone());
        at = graph.edges[i].from;
    }
    actions.reverse();
    actions
}

fn screen_json(graph: &Graph, state: &State) -> Value {
    let actions: Vec<Value> = graph
        .outgoing(state.id)
        .into_iter()
        .map(|i| {
            let edge = &graph.edges[i];
            let requests = graph
                .calls_for(Some(state.id), &edge.action)
                .map(|c| c.requests.clone())
                .unwrap_or_default();
            json!({"action": edge.action, "to": edge.to, "requests": requests})
        })
        .collect();
    json!({
        "id": state.id,
        "url": state.url,
        "title": state.title,
        "reached_by": reached_by(graph, state.id),
        "actions": actions,
    })
}

/// A body for an example file: JSON as JSON when whole, else text cut at `max` bytes.
fn example_body(bytes: Option<&[u8]>, max: usize) -> Value {
    let Some(bytes) = bytes else {
        return Value::Null;
    };
    if bytes.len() <= max
        && let Ok(value) = serde_json::from_slice(bytes)
    {
        return value;
    }
    let cut = &bytes[..bytes.len().min(max)];
    Value::String(String::from_utf8_lossy(cut).into_owned())
}

fn example(
    ex: &Exchange,
    body: impl Fn(&Option<String>) -> Option<Vec<u8>>,
    max: usize,
) -> (Value, Value) {
    let size = |b: &Option<Vec<u8>>| b.as_ref().map(Vec::len);
    let (req, resp) = (body(&ex.request_body), body(&ex.body));
    (
        json!({
            "method": ex.method, "url": ex.url, "headers": ex.request_headers,
            "body_bytes": size(&req), "body": example_body(req.as_deref(), max),
        }),
        json!({
            "status": ex.status, "headers": ex.headers,
            "body_bytes": size(&resp), "body": example_body(resp.as_deref(), max),
        }),
    )
}

pub struct ExportOptions {
    /// Example bodies longer than this are cut (JSON then becomes text).
    pub max_example_bytes: usize,
}

impl Default for ExportOptions {
    fn default() -> Self {
        ExportOptions {
            max_example_bytes: 65536,
        }
    }
}

fn put(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(path, bytes).with_context(|| format!("write {}", path.display()))
}

fn put_json(path: &Path, value: &impl Serialize) -> Result<()> {
    put(path, &serde_json::to_vec_pretty(value)?)
}

/// Fails unless `out` is missing, empty, or a previous export.
fn check_out(out: &Path) -> Result<()> {
    if !out.exists() {
        return Ok(());
    }
    anyhow::ensure!(
        out.is_dir(),
        "{} exists and is not a directory",
        out.display()
    );
    let empty = std::fs::read_dir(out)
        .with_context(|| format!("read {}", out.display()))?
        .next()
        .is_none();
    anyhow::ensure!(
        empty || out.join(MARKER).is_file(),
        "refusing to overwrite {}: not empty and not a previous wret export (no {MARKER})",
        out.display()
    );
    Ok(())
}

/// The real path `out` names, with symlinks and `..` resolved, creating
/// nothing: `out` itself if it exists, else its existing parent plus its name.
fn resolve_out(out: &Path) -> Result<PathBuf> {
    if out.exists() {
        return out
            .canonicalize()
            .with_context(|| format!("resolve {}", out.display()));
    }
    let name = out
        .file_name()
        .with_context(|| format!("{} does not name a directory", out.display()))?;
    let parent = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let parent = parent
        .canonicalize()
        .with_context(|| format!("parent of {} must exist", out.display()))?;
    Ok(parent.join(name))
}

/// Fails when emptying `out` would touch the archive (or the export would land
/// in it). `out` is already resolved by [`resolve_out`].
fn check_apart(archive: &Path, out: &Path) -> Result<()> {
    let archive = archive
        .canonicalize()
        .with_context(|| format!("resolve {}", archive.display()))?;
    anyhow::ensure!(
        !archive.starts_with(out) && !out.starts_with(&archive),
        "refusing to export: {} and the archive {} contain one another",
        out.display(),
        archive.display()
    );
    Ok(())
}

/// Creates `out` or removes everything in it, without following symlinks:
/// a symlinked `out` stays a link, and a link inside it is removed, not its target.
fn empty_out(out: &Path) -> Result<()> {
    std::fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))?;
    for entry in std::fs::read_dir(out).with_context(|| format!("read {}", out.display()))? {
        let path = entry?.path();
        let removed = if std::fs::symlink_metadata(&path)?.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        removed.with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(())
}

/// Writes the export folder (see the module doc and `INDEX.md`), replacing a
/// previous export. `.wret-export` is written first (the folder is wret's from
/// then on, so a failed export can be re-run); `index.json` last (complete).
pub fn write(dir: &ArchiveDir, out: &Path, opts: &ExportOptions) -> Result<Index> {
    let out = resolve_out(out)?;
    let out = out.as_path();
    check_out(out)?;
    check_apart(dir.root(), out)?;
    let (archive, graph) = dir.load()?;
    let mut index = index(&archive, &graph);
    let sources = sources(&archive.exchanges, |hash| dir.body(hash).ok());
    empty_out(out)?;
    put(
        &out.join(MARKER),
        b"written by wret export; this folder is replaced on the next export\n",
    )?;

    for (state, entry) in graph.states.iter().zip(&index.screens) {
        let screen = out.join("screens").join(&entry.dir);
        let files = [
            (&state.screenshot, "screen.png"),
            (&state.dom, "dom.html"),
            (&state.text, "text.md"),
        ];
        for (hash, name) in files {
            if let Some(hash) = hash {
                put(&screen.join(name), &dir.body(hash)?)?;
            }
        }
        put_json(&screen.join("screen.json"), &screen_json(&graph, state))?;
    }

    let api = out.join("api");
    let mut spec = build_spec(&archive.exchanges, |hash| dir.body(hash).ok());
    annotate_screens(&mut spec, &graph);
    let mut done = HashSet::new();
    for ex in archive
        .exchanges
        .iter()
        .filter(|e| is_api(&e.resource_type))
    {
        let Some((method, path)) = api_key(&ex.method, &ex.url) else {
            continue;
        };
        let id = spec["paths"][&path][method.to_ascii_lowercase()]["operationId"].as_str();
        let Some(id) = id.filter(|id| done.insert(id.to_string())) else {
            continue;
        };
        let body = |hash: &Option<String>| hash.as_ref().and_then(|h| dir.body(h).ok());
        let (request, response) = example(ex, body, opts.max_example_bytes);
        put_json(
            &api.join("examples").join(id).join("request.json"),
            &request,
        )?;
        put_json(
            &api.join("examples").join(id).join("response.json"),
            &response,
        )?;
    }
    put_json(&api.join("openapi.json"), &spec)?;
    put(&api.join("flows.md"), flows_md(&graph).as_bytes())?;
    put(&api.join("auth.md"), auth_md(&archive.exchanges).as_bytes())?;

    for asset in &index.assets {
        put(&out.join(&asset.file), &dir.body(&asset.body)?)?;
    }
    for (entry, content) in &sources {
        if let Some(content) = content {
            put(&out.join(&entry.path), content.as_bytes())?;
        }
    }
    index.sources = sources.into_iter().map(|(entry, _)| entry).collect();

    put(&out.join("INDEX.md"), index_md(&index).as_bytes())?;
    put_json(&out.join("index.json"), &index)?;
    Ok(index)
}

#[cfg(test)]
mod tests {
    use std::path::{Component, Path};

    use super::*;
    use crate::archive::{Archive, CaptureReport, Exchange, RequestRef};
    use crate::graph::{Action, Calls, Graph, State, StateId};

    fn p(url: &str) -> Option<String> {
        asset_path(url).map(|p| p.to_string_lossy().into_owned())
    }

    #[test]
    fn asset_path_directories_become_index() -> anyhow::Result<()> {
        assert_eq!(
            p("https://a.com/").as_deref(),
            Some("assets/a.com/index.html")
        );
        assert_eq!(
            p("https://a.com:8080/x/").as_deref(),
            Some("assets/a.com_8080/x/index.html")
        );
        Ok(())
    }

    #[test]
    fn asset_path_query_goes_before_extension() -> anyhow::Result<()> {
        let tag = hex8("v=1");
        assert_eq!(
            p("https://a.com/app.js?v=1"),
            Some(format!("assets/a.com/app~{tag}.js"))
        );
        assert_eq!(
            p("https://a.com/api?v=1"),
            Some(format!("assets/a.com/api~{tag}"))
        );
        Ok(())
    }

    #[test]
    fn asset_path_cannot_escape_host_dir() -> anyhow::Result<()> {
        for url in [
            "https://a.com/../../etc/passwd",
            "https://a.com/%2e%2e/%2e%2e/x",
            "https://a.com/a%2f..%2f..%2fb",
        ] {
            let path = asset_path(url).ok_or_else(|| anyhow::anyhow!("none for {url}"))?;
            assert!(path.starts_with("assets/a.com"), "{url} -> {path:?}");
            assert!(
                path.components().all(|c| matches!(c, Component::Normal(_))),
                "{url} -> {path:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn asset_path_shortens_long_segments() -> anyhow::Result<()> {
        let path = asset_path(&format!("https://a.com/{}", "x".repeat(300)))
            .ok_or_else(|| anyhow::anyhow!("none"))?;
        let name = path.file_name().map(|n| n.len()).unwrap_or(0);
        assert!(name <= 89 && name > 0, "{name}");
        Ok(())
    }

    #[test]
    fn asset_path_rejects_non_http() -> anyhow::Result<()> {
        assert_eq!(asset_path("data:text/plain,x"), None);
        Ok(())
    }

    #[test]
    fn asset_path_replaces_reserved_characters() -> anyhow::Result<()> {
        assert_eq!(
            p("https://a.com/a%3Ab%22c").as_deref(),
            Some("assets/a.com/a_b_c")
        );
        Ok(())
    }

    #[test]
    fn dedupe_case_renames_the_later_path() -> anyhow::Result<()> {
        let urls = vec![
            "https://a.com/A.js".to_string(),
            "https://a.com/a.js".to_string(),
        ];
        let mut paths = vec![
            PathBuf::from("assets/a.com/A.js"),
            PathBuf::from("assets/a.com/a.js"),
        ];
        dedupe_case(&mut paths, &urls);
        assert_eq!(paths[0], Path::new("assets/a.com/A.js"));
        assert_eq!(
            paths[1],
            PathBuf::from(format!("assets/a.com/a~{}.js", hex8(&urls[1])))
        );
        Ok(())
    }

    #[test]
    fn asset_path_long_segment_keeps_extension() -> anyhow::Result<()> {
        let path = asset_path(&format!("https://a.com/{}.js", "x".repeat(300)))
            .ok_or_else(|| anyhow::anyhow!("none"))?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let name = name.unwrap_or_default();
        assert!(name.ends_with(".js") && name.len() <= 100, "{name}");
        assert!(name.starts_with(&"x".repeat(80)), "{name}");
        Ok(())
    }

    #[test]
    fn asset_path_truncates_multibyte_segment() -> anyhow::Result<()> {
        let path = asset_path(&format!("https://a.com/x{}", "é".repeat(100)))
            .ok_or_else(|| anyhow::anyhow!("none"))?;
        let name = path.file_name().map(|n| n.len()).unwrap_or(0);
        assert!(name > 0 && name <= 100, "{name}");
        Ok(())
    }

    #[test]
    fn asset_path_odd_separators_stay_inside_host_dir() -> anyhow::Result<()> {
        for url in [
            "https://a.com/a\\..\\..\\b",
            "https://a.com/a%00b",
            "https://a.com/x%5c..%5c..%5cy",
        ] {
            let path = asset_path(url).ok_or_else(|| anyhow::anyhow!("none for {url}"))?;
            assert!(path.starts_with("assets/a.com"), "{url} -> {path:?}");
            assert!(
                path.components().all(|c| matches!(c, Component::Normal(_))),
                "{url} -> {path:?}"
            );
            let name = path.to_string_lossy().into_owned();
            assert!(!name.contains('\0') && !name.contains('\\'), "{name}");
        }
        Ok(())
    }

    #[test]
    fn separate_dirs_renames_file_that_is_also_a_dir() -> anyhow::Result<()> {
        let urls = vec![
            "https://a.com/api/items".to_string(),
            "https://a.com/api/items/1".to_string(),
        ];
        let mut paths = vec![
            PathBuf::from("assets/a.com/api/items"),
            PathBuf::from("assets/a.com/api/items/1"),
        ];
        separate_dirs(&mut paths, &urls);
        assert_eq!(
            paths[0],
            PathBuf::from(format!("assets/a.com/api/items~{}", hex8(&urls[0])))
        );
        assert_eq!(paths[1], Path::new("assets/a.com/api/items/1"));
        Ok(())
    }

    #[test]
    fn screen_dir_slugs_title() -> anyhow::Result<()> {
        let mut s = state(3, "https://a.com/", "Hello, World! Ünï 42");
        assert_eq!(screen_dir(&s), "3-hello-world-n-42");
        s.title = "?!".into();
        assert_eq!(screen_dir(&s), "3-screen");
        s.title = "a".repeat(60);
        assert_eq!(screen_dir(&s), format!("3-{}", "a".repeat(40)));
        Ok(())
    }

    fn state(id: StateId, url: &str, title: &str) -> State {
        State {
            id,
            url: url.into(),
            title: title.into(),
            fingerprint: format!("f{id}"),
            dom: Some(format!("dom{id}")),
            screenshot: Some(format!("png{id}")),
            text: Some(format!("text{id}")),
        }
    }

    fn ex(method: &str, url: &str, kind: &str, body: &str) -> Exchange {
        Exchange {
            method: method.into(),
            url: url.into(),
            resource_type: kind.into(),
            variant: None,
            request_body: None,
            request_headers: vec![],
            status: 200,
            headers: vec![],
            body: Some(sha256_hex(body.as_bytes())),
        }
    }

    fn click(label: &str) -> Action {
        Action::Click {
            selector: "#more".into(),
            label: label.into(),
        }
    }

    /// Root page loads app.js; clicking "Load more" on screen 0 fetches /more.json and shows screen 1.
    fn sample() -> (Archive, Graph, Vec<(String, Vec<u8>)>) {
        let files = vec![
            ("https://a.com/".to_string(), b"<html>root</html>".to_vec()),
            (
                "https://a.com/app.js".to_string(),
                b"console.log(1)".to_vec(),
            ),
            (
                "https://a.com/more.json".to_string(),
                br#"{"items":[1]}"#.to_vec(),
            ),
        ];
        let kinds = ["Document", "Script", "Fetch"];
        let exchanges: Vec<Exchange> = files
            .iter()
            .zip(kinds)
            .map(|((url, body), kind)| {
                let mut e = ex("GET", url, kind, "");
                e.body = Some(sha256_hex(body));
                e
            })
            .collect();
        let archive = Archive {
            format: crate::archive::FORMAT,
            root_url: "https://a.com/".into(),
            clock_ms: None,
            exchanges: exchanges.clone(),
            streams: Vec::new(),
            report: Some(CaptureReport {
                skipped_dangerous: 2,
                ..CaptureReport::default()
            }),
        };
        let mut graph = Graph {
            states: vec![
                state(0, "https://a.com/", "Home"),
                state(1, "https://a.com/", "More"),
            ],
            ..Graph::default()
        };
        graph.add_edge(0, click("Load more"), 1);
        let root = Action::Navigate {
            url: "https://a.com/".into(),
        };
        graph.record_calls(
            None,
            &root,
            0,
            exchanges[..2].iter().map(RequestRef::of).collect(),
        );
        graph.record_calls(
            Some(0),
            &click("Load more"),
            1,
            vec![RequestRef::of(&exchanges[2])],
        );
        (archive, graph, files)
    }

    #[test]
    fn sources_unpack_maps_first_path_wins() -> anyhow::Result<()> {
        let map = |content: &str| {
            format!(
                r#"{{"sources":["webpack://app/src/a:b.ts","../../x.ts"],"sourcesContent":["{content}",null]}}"#
            )
        };
        let first = map("first");
        let second = map("second");
        let inline = "data:application/json;base64,eyJzb3VyY2VzIjpbImEudHMiXSwic291cmNlc0NvbnRlbnQiOlsiQSJdfQ==";
        let bodies: HashMap<String, Vec<u8>> = [
            ("one", "x()\n//# sourceMappingURL=one.js.map".to_string()),
            ("two", "y()\n//# sourceMappingURL=/two.js.map".to_string()),
            ("css", format!("a{{}}/*# sourceMappingURL={inline} */")),
            ("first", first),
            ("second", second),
        ]
        .into_iter()
        .map(|(k, v)| (sha256_hex(k.as_bytes()), v.into_bytes()))
        .collect();
        let exchanges = vec![
            ex("GET", "http://h.test:8080/js/one.js", "Script", "one"),
            ex("GET", "http://h.test:8080/two.js", "Script", "two"),
            ex("GET", "http://h.test:8080/s.css", "Stylesheet", "css"),
            ex("GET", "http://h.test:8080/js/one.js.map", "Other", "first"),
            ex("GET", "http://h.test:8080/two.js.map", "Other", "second"),
        ];
        let got = sources(&exchanges, |h| bodies.get(h).cloned());
        let got: Vec<(&str, &str, Option<&str>)> = got
            .iter()
            .map(|(e, c)| (e.path.as_str(), e.map_url.as_str(), c.as_deref()))
            .collect();
        let want = vec![
            (
                "sources/h.test_8080/app/src/a_b.ts",
                "http://h.test:8080/js/one.js.map",
                Some("first"),
            ),
            (
                "sources/h.test_8080/app/src/a_b.ts",
                "http://h.test:8080/two.js.map",
                None,
            ),
            (
                "sources/h.test_8080/a.ts",
                "inline in http://h.test:8080/s.css",
                Some("A"),
            ),
        ];
        anyhow::ensure!(got == want, "{got:#?}");
        Ok(())
    }

    #[test]
    fn sources_skip_file_needed_as_directory() -> anyhow::Result<()> {
        let map = br#"{"sources":["src/x","src/x/y.ts"],"sourcesContent":["X","Y"]}"#;
        let script = b"//# sourceMappingURL=m.map";
        let bodies: HashMap<String, Vec<u8>> = [
            (sha256_hex(b"s"), script.to_vec()),
            (sha256_hex(b"m"), map.to_vec()),
        ]
        .into_iter()
        .collect();
        let exchanges = vec![
            ex("GET", "https://a.test/s.js", "Script", "s"),
            ex("GET", "https://a.test/m.map", "Other", "m"),
        ];
        let got = sources(&exchanges, |h| bodies.get(h).cloned());
        let written: Vec<&str> = got
            .iter()
            .filter(|(_, c)| c.is_some())
            .map(|(e, _)| e.path.as_str())
            .collect();
        anyhow::ensure!(written == ["sources/a.test/src/x/y.ts"], "{got:?}");
        anyhow::ensure!(got.len() == 2);
        Ok(())
    }

    #[test]
    fn never_finished_requests_are_one_gap_each() {
        let archive = Archive {
            format: crate::archive::FORMAT,
            root_url: "https://a.com/".into(),
            clock_ms: None,
            exchanges: vec![],
            streams: Vec::new(),
            report: Some(CaptureReport {
                never_finished: vec!["https://a.com/poll".into(), "https://a.com/sse".into()],
                ..CaptureReport::default()
            }),
        };
        let got: Vec<(String, String, String)> = gaps(&archive, &Graph::default())
            .into_iter()
            .map(|g| (g.kind, g.detail, g.fix))
            .collect();
        let fix = "expected: replay holds it open like the live site".to_string();
        assert_eq!(
            got,
            [
                (
                    "never_finished".into(),
                    "https://a.com/poll".into(),
                    fix.clone()
                ),
                ("never_finished".into(), "https://a.com/sse".into(), fix),
            ]
        );
    }

    #[test]
    fn never_finished_url_recorded_late_is_no_gap() {
        let archive = Archive {
            format: crate::archive::FORMAT,
            root_url: "https://a.com/".into(),
            clock_ms: None,
            exchanges: vec![ex("GET", "https://a.com/slow?n=1", "Fetch", "s")],
            streams: Vec::new(),
            report: Some(CaptureReport {
                never_finished: vec!["https://a.com/poll".into(), "https://a.com/slow".into()],
                ..CaptureReport::default()
            }),
        };
        let got: Vec<String> = gaps(&archive, &Graph::default())
            .into_iter()
            .filter(|g| g.kind == "never_finished")
            .map(|g| g.detail)
            .collect();
        assert_eq!(got, ["https://a.com/poll"]);
    }

    #[test]
    fn index_lists_screens_apis_and_gaps() -> anyhow::Result<()> {
        let (archive, graph, _) = sample();
        let idx = index(&archive, &graph);
        assert_eq!(idx.screens.len(), 2);
        assert_eq!(idx.apis.len(), 1);
        assert_eq!(idx.apis[0].path, "/more.json");
        assert_eq!(idx.apis[0].screens, vec![1]);
        let gap = idx
            .gaps
            .iter()
            .find(|g| g.kind == "skipped_dangerous")
            .ok_or_else(|| anyhow::anyhow!("no gap: {:?}", idx.gaps))?;
        assert_eq!(gap.fix, "--click-everything");
        assert_eq!(idx.assets.len(), 3);
        let md = index_md(&idx);
        assert!(
            md.contains("How to read this folder") && md.contains("/more.json"),
            "{md}"
        );
        Ok(())
    }

    #[test]
    fn api_calls_count_requests_across_recorded_actions() -> anyhow::Result<()> {
        let (archive, mut graph, _) = sample();
        // A second action requests /more.json again; the archive keeps one exchange.
        let again = RequestRef::of(&archive.exchanges[2]);
        graph.record_calls(Some(1), &click("Again"), 1, vec![again.clone(), again]);
        let idx = index(&archive, &graph);
        anyhow::ensure!(
            idx.apis.len() == 1 && idx.apis[0].calls == 3,
            "{:?}",
            idx.apis
        );
        graph.calls.clear();
        let idx = index(&archive, &graph);
        anyhow::ensure!(idx.apis[0].calls == 1, "old archive: {:?}", idx.apis);
        Ok(())
    }

    #[test]
    fn export_old_archive_lists_missing_sections() -> anyhow::Result<()> {
        let (mut archive, mut graph, _) = sample();
        archive.format = 1;
        archive.report = None;
        graph.calls.clear();
        for s in &mut graph.states {
            s.dom = None;
            s.screenshot = None;
            s.text = None;
        }
        let idx = index(&archive, &graph);
        let missing = idx
            .gaps
            .iter()
            .filter(|g| g.kind == "missing_section")
            .count();
        assert_eq!(missing, 2, "{:?}", idx.gaps);
        Ok(())
    }

    #[test]
    fn flows_md_names_action_and_calls() -> anyhow::Result<()> {
        let (_, graph, _) = sample();
        let md = flows_md(&graph);
        assert!(md.contains("click 'Load more'"), "{md}");
        assert!(md.contains("GET /more.json (200)"), "{md}");
        assert!(!md.contains("app.js"), "scripts are not flows: {md}");
        Ok(())
    }

    #[test]
    fn auth_md_lists_header_with_value_and_paths() -> anyhow::Result<()> {
        let mut me = ex("GET", "https://a.com/api/me", "Xhr", "{}");
        me.request_headers = vec![
            ("Authorization".into(), "Bearer abc".into()),
            ("Accept".into(), "*/*".into()),
        ];
        let md = auth_md(&[me]);
        assert!(md.contains("authorization: Bearer abc"), "{md}");
        assert!(md.contains("/api/me"), "{md}");
        assert!(!md.contains("Accept"), "{md}");
        Ok(())
    }

    #[test]
    fn auth_md_lists_cookies_the_browser_sent() -> anyhow::Result<()> {
        let mut me = ex("GET", "https://a.com/api/me", "Xhr", "{}");
        me.request_headers = vec![("Cookie".into(), "sid=abc; theme=dark".into())];
        let mut page = ex("GET", "https://a.com/home", "Document", "");
        page.request_headers = vec![("cookie".into(), "sid=abc".into())];
        let md = auth_md(&[me, page]);
        assert!(md.contains("## Cookies the browser sent"), "{md}");
        assert!(md.contains("- `sid` sent to: /api/me, /home"), "{md}");
        assert!(md.contains("- `theme` sent to: /api/me"), "{md}");
        assert!(
            md.contains("Set-Cookie headers are not visible at capture."),
            "{md}"
        );
        assert!(!md.contains("None."), "{md}");
        Ok(())
    }

    #[test]
    fn annotate_screens_marks_operation() -> anyhow::Result<()> {
        let item = ex("GET", "https://a.com/api/items/42", "Xhr", "{}");
        let spec_src = [item.clone()];
        let mut spec = crate::openapi::build_spec(&spec_src, |_| None);
        let graph = Graph {
            calls: vec![Calls {
                from: Some(0),
                action: click("Open"),
                to: 1,
                requests: vec![RequestRef::of(&item)],
            }],
            ..Graph::default()
        };
        annotate_screens(&mut spec, &graph);
        assert_eq!(
            spec["paths"]["/api/items/{id}"]["get"]["x-wret-screens"],
            serde_json::json!([1])
        );
        Ok(())
    }

    fn write_archive(
        root: &Path,
        archive: &Archive,
        graph: &Graph,
        files: &[(String, Vec<u8>)],
    ) -> anyhow::Result<ArchiveDir> {
        let dir = ArchiveDir::create(root)?;
        for (_, body) in files {
            dir.put_body(body)?;
        }
        for s in &graph.states {
            for body in [&s.dom, &s.screenshot, &s.text].into_iter().flatten() {
                std::fs::write(root.join("bodies").join(body), body)?;
            }
        }
        dir.save(archive, graph)?;
        Ok(dir)
    }

    fn temp(name: &str) -> anyhow::Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("wret-export-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    const OPTS: ExportOptions = ExportOptions {
        max_example_bytes: 65536,
    };

    #[test]
    fn export_refuses_foreign_dir() -> anyhow::Result<()> {
        let tmp = temp("foreign")?;
        let (archive, graph, files) = sample();
        let dir = write_archive(&tmp.join("archive"), &archive, &graph, &files)?;
        let out = tmp.join("out");
        std::fs::create_dir_all(&out)?;
        std::fs::write(out.join("keep.txt"), "mine")?;
        assert!(write(&dir, &out, &OPTS).is_err());
        assert!(out.join("keep.txt").is_file());
        std::fs::remove_dir_all(&tmp)?;
        Ok(())
    }

    #[test]
    fn export_rewrites_previous_export() -> anyhow::Result<()> {
        let tmp = temp("rewrite")?;
        let (archive, graph, files) = sample();
        let out = tmp.join("out");
        let mut extra = archive.clone();
        extra
            .exchanges
            .push(ex("GET", "https://a.com/old.css", "Stylesheet", "x"));
        let mut extra_files = files.clone();
        extra_files.push(("https://a.com/old.css".into(), b"x".to_vec()));
        let first = write_archive(&tmp.join("first"), &extra, &graph, &extra_files)?;
        write(&first, &out, &OPTS)?;
        assert!(out.join("assets/a.com/old.css").is_file());

        let second = write_archive(&tmp.join("second"), &archive, &graph, &files)?;
        let idx = write(&second, &out, &OPTS)?;
        assert_eq!(idx.screens.len(), 2);
        assert!(!out.join("assets/a.com/old.css").exists());
        assert_eq!(
            std::fs::read(out.join("assets/a.com/app.js"))?,
            b"console.log(1)"
        );
        assert!(out.join("INDEX.md").is_file() && out.join(".wret-export").is_file());
        assert!(out.join("screens/0-home/screen.png").is_file());
        assert!(out.join("api/examples/getMoreJson/response.json").is_file());
        std::fs::remove_dir_all(&tmp)?;
        Ok(())
    }

    #[test]
    fn export_refuses_out_holding_the_archive() -> anyhow::Result<()> {
        let tmp = temp("holding")?;
        let (archive, graph, files) = sample();
        let out = tmp.join("out");
        let dir = write_archive(&out.join("archive"), &archive, &graph, &files)?;
        std::fs::write(out.join("foreign.txt"), "mine")?;
        // `..` through a missing directory, and through existing ones.
        assert!(write(&dir, &tmp.join("nonexist/../out"), &OPTS).is_err());
        assert!(!tmp.join("nonexist").exists());
        assert!(write(&dir, &out.join("archive/../../out"), &OPTS).is_err());
        assert!(out.join("foreign.txt").is_file());
        std::fs::remove_file(out.join("foreign.txt"))?;
        std::fs::write(out.join(MARKER), "")?;
        assert!(write(&dir, &out, &OPTS).is_err());
        assert!(write(&dir, &tmp.join("nonexist/../out"), &OPTS).is_err());
        assert!(write(&dir, &out.join("archive/inner"), &OPTS).is_err());
        assert!(write(&dir, &out.join("archive/.."), &OPTS).is_err());
        assert!(out.join("archive/archive.json").is_file());
        assert!(dir.load().is_ok());
        std::fs::remove_dir_all(&tmp)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn export_into_symlinked_out_keeps_the_link() -> anyhow::Result<()> {
        let tmp = temp("symlink")?;
        let (archive, graph, files) = sample();
        let dir = write_archive(&tmp.join("archive"), &archive, &graph, &files)?;
        let target = tmp.join("target");
        std::fs::create_dir_all(&target)?;
        let foreign = tmp.join("foreign");
        std::fs::create_dir_all(&foreign)?;
        std::fs::write(foreign.join("keep.txt"), "mine")?;
        let link = tmp.join("link");
        std::os::unix::fs::symlink(&target, &link)?;
        write(&dir, &link, &OPTS)?;
        std::os::unix::fs::symlink(&foreign, link.join("foreign-link"))?;
        write(&dir, &link, &OPTS)?;
        assert!(std::fs::symlink_metadata(&link)?.file_type().is_symlink());
        assert!(target.join("INDEX.md").is_file());
        assert!(foreign.join("keep.txt").is_file());
        assert!(!target.join("foreign-link").exists());
        std::fs::remove_dir_all(&tmp)?;
        Ok(())
    }

    #[test]
    fn failed_export_stays_marked() -> anyhow::Result<()> {
        let tmp = temp("failed")?;
        let (archive, graph, files) = sample();
        let dir = write_archive(&tmp.join("archive"), &archive, &graph, &files)?;
        std::fs::remove_file(tmp.join("archive/bodies/dom0"))?;
        let out = tmp.join("out");
        assert!(write(&dir, &out, &OPTS).is_err());
        assert!(out.join(MARKER).is_file());
        assert!(!out.join("index.json").exists());
        std::fs::write(tmp.join("archive/bodies/dom0"), "dom0")?;
        write(&dir, &out, &OPTS)?;
        assert!(out.join("index.json").is_file());
        std::fs::remove_dir_all(&tmp)?;
        Ok(())
    }

    #[test]
    fn asset_prefers_whole_success_body() -> anyhow::Result<()> {
        let mut part = ex("GET", "https://a.com/v.mp4", "Media", "part");
        part.status = 206;
        let whole = ex("GET", "https://a.com/v.mp4", "Media", "whole");
        let assets = assets(&[part.clone(), whole.clone()]);
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].status, 200);
        assert_eq!(Some(&assets[0].body), whole.body.as_ref());
        assert_eq!(assets[0].alternates.len(), 1);
        assert_eq!(assets[0].alternates[0].status, 206);
        assert_eq!(assets[0].alternates[0].body, part.body);

        let tmp = temp("prefer")?;
        let (mut archive, graph, mut files) = sample();
        archive.exchanges.extend([part, whole]);
        files.extend([
            ("".into(), b"part".to_vec()),
            ("".into(), b"whole".to_vec()),
        ]);
        let dir = write_archive(&tmp.join("archive"), &archive, &graph, &files)?;
        write(&dir, &tmp.join("out"), &OPTS)?;
        assert_eq!(std::fs::read(tmp.join("out/assets/a.com/v.mp4"))?, b"whole");
        std::fs::remove_dir_all(&tmp)?;
        Ok(())
    }
}
