# wret for AI agents — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An AI agent captures a site with wret and gets back its frontend (screens, DOM, assets, original sources) and backend API (OpenAPI, flows, auth, examples) through an export folder, `--json` CLI, `serve`, an MCP server and a Claude Code plugin.

**Architecture:** Capture records which action triggered which requests (`Graph.calls`) and a DOM/screenshot/text per state. A pure export core turns archive + graph into files; `inspect` and `mcp` call the same functions and return the same `serde` structs as the CLI. `serve` injects the determinism script shared with the browser session.

**Tech Stack:** Rust 2024, tokio, chromiumoxide 0.9, clap 4, serde_json, hyper 1, `rmcp` (new, MCP SDK).

**Spec:** `docs/superpowers/specs/2026-12-05-ai-surface-design.md`

## Global Constraints

- Clippy denies `unwrap_used`, `expect_used`, `panic`; `#![forbid(unsafe_code)]` stays (`Cargo.toml` `[lints]`).
- Functional core / imperative shell: every new pure function gets unit tests in its module; I/O only at the edge.
- New archive fields: `#[serde(default)]`. `archive::FORMAT = 2`; archives without `format` load as 1.
- No network access during `export`, `inspect`, `serve`, `mcp` (except `mcp capture`).
- No redaction anywhere: headers, cookies, tokens exported exactly as recorded.
- Large content returns as paths; `read_body` default `max_bytes` 32 KB; export example bodies `--max-example-bytes` default 64 KB (65536).
- Exit codes: 0 ok · 1 verify difference · 2 usage/unexpected · 3 browser launch · 4 archive missing/unreadable/newer format · 5 root unreachable or out of scope.
- `--json`: exactly one JSON document on stdout; everything else to stderr. Without `--json` output is unchanged.
- Before each commit: `make lint && make test` (prefix with `CARGO_BUILD_BUILD_DIR=$PWD/target/build CARGO_BUILD_RUSTC_WRAPPER= RUSTC_WRAPPER=` if `/Volumes/Data` is not mounted). e2e: `cargo build --release && tests/e2e/run.sh`.
- Never `pkill -x wret`.

## Review Focus

1. **Archive written before this change** (no `format`, `clock_ms`, `calls`, `dom`, `request_headers`): every command loads it; `export` writes what it can and lists the missing sections in `INDEX.md` gaps. → test `loads_pre_format_archive` (Task 1), `export_old_archive_lists_missing_sections` (Task 5).
2. **URLs that map to hostile or colliding paths** (`..`, `%2e%2e`, 300-char names, `/A` vs `/a`, `/x` and `/x/y`): stay inside `OUT`, never overwrite each other. → tests in Task 4.
3. **`OUT` is a non-empty folder that is not an export** (user's home, the repo): refuse, touch nothing. → test `export_refuses_foreign_dir` (Task 5).
4. **HTML without `<head>`, with uppercase `<HEAD>`, with a BOM, or non-UTF-8 bytes** in serve injection: script still goes first, bytes outside the insertion unchanged. → tests in Task 9.
5. **Huge or binary body asked through `inspect body` / `read_body`**: truncated at `max_bytes` with `truncated: true`; binary returns the export path, not bytes. → test `read_body_truncates_and_skips_binary` (Task 6).

---

### Task 1: Archive format v2

**Files:**
- Modify: `src/archive.rs:18-43` (types), `src/archive.rs:380` (`load`)
- Modify: `src/graph.rs:20-40` (State, Graph, new `Calls`)
- Modify: `src/browser.rs` (`launch` takes `Option<i64>`; `page_determinism_js(None)` pins no clock), `src/capture.rs`, `src/verify.rs`, `src/main.rs` call sites

**Interfaces:**
- Produces (archive.rs):
  - `pub const FORMAT: u32 = 2;`
  - `Archive { format: u32 /* default 1 */, root_url, clock_ms: Option<i64>, exchanges, report: Option<CaptureReport> }`
  - `Exchange.request_headers: Vec<(String, String)>` (default empty)
  - `#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)] pub struct RequestRef { method: String, url: String, variant: Option<String>, resource_type: String, status: i64 }` + `RequestRef::of(&Exchange) -> RequestRef`
  - `#[derive(Serialize, Deserialize, Clone, Debug, Default)] pub struct CaptureReport { skipped_dangerous: usize, unreachable: usize, hit_state_limit: bool, slow: Vec<String>, failed: Vec<String>, excluded: Vec<String>, sourcemaps_missing: Vec<String> }`
  - `ArchiveDir::load` returns `Err` with context `Failure::Archive` (Task 7 defines `Failure`; until then a plain error) when `format > FORMAT`.
- Produces (graph.rs):
  - `State.dom / screenshot / text: Option<String>` (body hashes, default `None`)
  - `pub struct Calls { from: Option<StateId>, action: Action, to: StateId, requests: Vec<RequestRef> }`; `Graph.calls: Vec<Calls>` (default empty)
  - `Graph::record_calls(&mut self, from: Option<StateId>, action: &Action, to: StateId, requests: Vec<RequestRef>)`: no-op when a `Calls` with the same `(from, action)` exists.
  - `Graph::calls_for(&self, from: Option<StateId>, action: &Action) -> Option<&Calls>`

- [ ] **Step 1: Write failing tests**
  - `archive::tests::loads_pre_format_archive`: JSON `{"root_url":"https://a/","clock_ms":5,"exchanges":[]}` and one without `clock_ms` parse; `format == 1`, `clock_ms == Some(5)` / `None`; an exchange without `request_headers` parses with `vec![]`.
  - `archive::tests::rejects_newer_format`: archive.json with `"format": 3` in a temp dir → `load()` is `Err`, message contains `"format 3"`.
  - `graph::tests::record_calls_first_traversal_wins`: two `record_calls` for `(Some(0), click)` with different requests → `calls.len() == 1`, first list kept; `(None, navigate)` stored separately.
  - `graph::tests::old_graph_loads`: graph JSON without `calls`, states without `dom` parse.
- [ ] **Step 2:** `make test` → the four tests FAIL (missing fields / methods).
- [ ] **Step 3:** Implement the types above. `Session::launch(opts, clock_ms: Option<i64>)`; `page_determinism_js(clock_ms: Option<i64>)` leaves `Date` untouched when `None`. Capture writes `format: FORMAT, clock_ms: Some(now_ms())`.
- [ ] **Step 4:** `make lint && make test` → PASS.
- [ ] **Step 5:** Commit `feat(archive): format v2 with optional clock, request headers, calls and screen fields`.

### Task 2: Capture records UI → API calls and request headers

**Files:**
- Modify: `src/browser.rs:418-470` (`Recording`), `record_one` (~`:510-550`), `settle` (`:311`)
- Modify: `src/capture.rs` (`step`, `transition`, `reach`, `run`, `Summary`)
- Modify: `tests/e2e/run.sh`

**Interfaces:**
- Consumes: `RequestRef`, `Graph::record_calls`, `CaptureReport` (Task 1).
- Produces:
  - `Recording::take_log(&self) -> Vec<RequestRef>`: drains refs of every exchange pushed since the last call, in `seq` order, **including** ones `push` deduplicated.
  - `Session::settle(&self, quiet, max) -> Vec<String>`: URLs of finite requests still loading at timeout (what it now only prints).
  - `Session::take_failed(&self) -> Vec<String>`: URLs from `EventLoadingFailed` (the inflight listener already receives them, `browser.rs:197-220`), drained.
  - `Exchange.request_headers` filled from `request_headers(req)`.
  - `capture::Summary` gains `report: CaptureReport` (replaces `skipped_dangerous`, `unreachable`, `hit_state_limit` fields; `main.rs` prints from it).

- [ ] **Step 1: Write failing test** `browser::tests::take_log_keeps_duplicates_in_seq_order`: push `(2, a)`, `(1, b)`, `(3, a)` → `snapshot()` is `[b, a]`, `take_log()` is refs of `[b, a, a]`, second `take_log()` is empty.
- [ ] **Step 2:** `make test` → FAIL.
- [ ] **Step 3:** Implement `take_log` (log stores `(seq, RequestRef)`, sorted on drain).
- [ ] **Step 4:** In `Explorer`: `reach` ends with `self.recording.take_log()` discarded; `step` calls `take_log()` before `perform` (discard) and after `observe` (keep); `transition` calls `graph.record_calls(Some(from), action, to, refs)`; the root `explore` start uses `from: None`. A `Navigate` answered by `nav_cache` calls `record_calls(Some(from), action, to, first.requests.clone())` where `first = graph.calls_for(<the from that first loaded url>, action)`: keep `nav_cache: HashMap<String, (StateId, Vec<RequestRef>)>`. Collect `settle` slow URLs, `take_failed()` URLs and filter-rejected link URLs into `CaptureReport`; store it in `Archive.report`.
- [ ] **Step 5:** e2e: after capture, assert in the python block that `graph.json` has a `calls` entry with `from: null` whose `requests` include `/app.js`, and one entry whose requests include `/more.json`.
- [ ] **Step 6:** `make lint && make test && cargo build --release && tests/e2e/run.sh` → `PASS: e2e`.
- [ ] **Step 7:** Commit `feat(capture): record which action triggered which requests`.

### Task 3: Capture saves DOM, screenshot and text per state

**Files:**
- Modify: `src/probe.rs` (`Observation`), `src/capture.rs` (`step`), `src/browser.rs` (screenshot), `src/main.rs` (`--no-screenshots`), `tests/e2e/run.sh`

**Interfaces:**
- Produces:
  - `probe::Observation` gains `pub dom: String` (from `document.documentElement.outerHTML` in `OBSERVE_JS`) and makes `text` `pub`.
  - `Session::screenshot(&self) -> Result<Vec<u8>>`: full-page PNG via chromiumoxide `ScreenshotParams::builder().full_page(true)`.
  - `capture::Limits.screenshots: bool` (CLI `--no-screenshots` sets false).
  - On a new state, `step` stores dom/text/screenshot with `dir.put_body` and sets `State.dom/text/screenshot`. A screenshot error is printed and leaves `screenshot: None` (it must not abort capture).
- [ ] **Step 1:** e2e assertion: every state in `graph.json` has `dom`, `text` and `screenshot`, and `bodies/<screenshot>` starts with the PNG magic `\x89PNG`.
- [ ] **Step 2:** Run e2e → FAIL on the new assertion.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `make lint && make test && cargo build --release && tests/e2e/run.sh` → PASS.
- [ ] **Step 5:** Commit `feat(capture): save DOM, text and screenshot of every state`.

### Task 4: Export core — asset paths

**Files:**
- Create: `src/export.rs` (core section)
- Modify: `src/main.rs` (`mod export;`)

**Interfaces:**
- Produces: `pub fn asset_path(url: &str) -> Option<PathBuf>` — relative `assets/<host>[_<port>]/<path>`:
  - directory URL (`/`, `/docs/`) → `.../index.html`; no extension and the URL is also a prefix of another URL is resolved by the caller (see Task 5), not here.
  - query present → `name~<first 8 hex of sha256(query)>.ext`.
  - every segment percent-decoded, then `.`/`..`/empty segments dropped, `/ \ : * ? " < > |` and control chars → `_`; segment longer than 100 bytes → first 80 bytes + `~<8 hex>`.
  - `None` for non-http(s) URLs.
  - `pub fn dedupe_case(paths: &mut [PathBuf])`: when two paths differ only by ASCII case, the later gets `~<8 hex of its original url>` before the extension (caller passes url-sorted order).
- [ ] **Step 1: Failing tests** `export::tests::asset_path_*`:
  - `https://a.com/` → `assets/a.com/index.html`; `https://a.com:8080/x/` → `assets/a.com_8080/x/index.html`
  - `https://a.com/app.js?v=1` → `assets/a.com/app~<hex8 of "v=1">.js`
  - `https://a.com/../../etc/passwd` and `https://a.com/%2e%2e/%2e%2e/x` → path stays under `assets/a.com/`, no `..` component
  - 300-char segment → component ≤ 89 bytes
  - `data:text/plain,x` → `None`
  - `dedupe_case`: `[assets/a.com/A.js, assets/a.com/a.js]` → second ends in `a~<hex8>.js`
- [ ] **Step 2:** `make test` → FAIL. **Step 3:** implement. **Step 4:** `make test` → PASS.
- [ ] **Step 5:** Commit `feat(export): map recorded URLs to safe file paths`.

### Task 5: `wret export`

**Files:**
- Modify: `src/export.rs` (rest of core + shell), `src/openapi.rs:90` (`template_path` → `pub(crate)`), `src/main.rs` (subcommand), `tests/e2e/run.sh`

**Interfaces:**
- Consumes: `asset_path`, `dedupe_case` (Task 4); `Graph.calls`, `State.dom/...` (Tasks 1-3); `openapi::build_spec`.
- Produces (all pure unless noted):
  - `#[derive(Serialize)] pub struct Index { root_url: String, format: u32, screens: Vec<ScreenEntry>, apis: Vec<ApiEntry>, assets: Vec<AssetEntry>, gaps: Vec<Gap> }`
    - `ScreenEntry { id: StateId, dir: String, url: String, title: String, has_screenshot: bool }`
    - `ApiEntry { method: String, path: String /* templated */, statuses: Vec<i64>, calls: usize, screens: Vec<StateId> }`
    - `AssetEntry { url: String, file: String, resource_type: String, alternates: usize /* other bodies for this URL */ }`
    - `Gap { kind: String, detail: String, fix: String }` — kinds and fixes: `skipped_dangerous`→`--click-everything`, `unreachable`→`reduce non-determinism or --depth`, `state_limit`→`--max-states`, `slow`→`--settle-max-ms`, `failed`→`check --proxy / site availability`, `excluded`→`--include / --no-default-excludes`, `sourcemap_missing`→`--sourcemaps-all or none available`, `missing_section`→`recapture with this wret` (old archives: no calls / no screens).
  - `pub fn index(archive: &Archive, graph: &Graph) -> Index`
  - `pub fn index_md(index: &Index) -> String` — sections in order: title + root URL, "How to read this folder" (fixed text naming each top-level dir), Screens table, APIs table, Gaps.
  - `pub fn screen_dir(state: &State) -> String` — `<id>-<slug>`; slug = lowercase ASCII alnum of title joined by `-`, max 40 chars, `screen` when empty.
  - `pub fn flows_md(graph: &Graph) -> String` — one line per `Calls`: `screen <from|start> → <click 'label' | open url> → screen <to>: METHOD path (status), ...`, listing only Xhr/Fetch/Document requests.
  - `pub fn auth_md(exchanges: &[Exchange]) -> String` — request headers named `authorization`, `cookie`, `x-*-token`, `x-api-key`, `x-csrf-*` with their values; `set-cookie` names; per header, the API paths that sent it.
  - `pub fn annotate_screens(spec: &mut serde_json::Value, graph: &Graph)` — adds `x-wret-screens: [ids]` to each operation reached by a `Calls` request (match via `template_path`).
  - Shell: `pub struct ExportOptions { pub max_example_bytes: usize }`; `pub fn write(dir: &ArchiveDir, out: &Path, opts: &ExportOptions) -> Result<Index>`: refuses unless `out` is missing, empty, or contains `.wret-export`; then removes and rewrites it. Writes the layout from the spec §2 (`INDEX.md`, `index.json`, `screens/`, `api/openapi.json|flows.md|auth.md|examples/<operationId>/{request,response}.json`, `assets/`). For a URL recorded with several bodies the first in archive order is the asset.
  - CLI: `wret export ARCHIVE OUT [--max-example-bytes 65536]`.
- [ ] **Step 1: Failing tests** in `export::tests`:
  - `index_lists_screens_apis_and_gaps` (archive with 2 states, 1 XHR, report `skipped_dangerous: 2`) → 2 screens, 1 api with `screens: [1]`, a gap `skipped_dangerous` with fix `--click-everything`.
  - `export_old_archive_lists_missing_sections` (graph without calls/dom) → gaps contain `missing_section` twice.
  - `flows_md_names_action_and_calls` → contains `click 'Load more'` and `GET /more.json (200)`.
  - `auth_md_lists_header_with_value_and_paths` → contains `authorization: Bearer abc` and `/api/me`.
  - `annotate_screens_marks_operation` → `paths./api/items/{id}.get.x-wret-screens == [1]`.
  - `export_refuses_foreign_dir` (temp dir with a file `keep.txt`) → `Err`, `keep.txt` still there.
  - `export_rewrites_previous_export` (run `write` twice into the same dir) → `Ok`, no stale file from a first run whose archive had an extra asset.
- [ ] **Step 2:** `make test` → FAIL. **Step 3:** implement. **Step 4:** `make test` → PASS.
- [ ] **Step 5:** e2e: `wret export "$work/archive" "$work/out"`; assert `out/INDEX.md` exists, `out/screens/0-*/screen.png` exists, `out/api/flows.md` contains `/more.json`, `out/assets/127.0.0.1_$port/app.js` equals the served `site/app.js`.
- [ ] **Step 6:** `make lint && make test && cargo build --release && tests/e2e/run.sh` → PASS.
- [ ] **Step 7:** Commit `feat: wret export writes an AI-readable folder of screens, APIs and assets`.

### Task 6: `wret inspect`

**Files:**
- Create: `src/inspect.rs`
- Modify: `src/main.rs`

**Interfaces:**
- Consumes: `export::index`, `export::asset_path`.
- Produces:
  - `pub fn screens(dir: &ArchiveDir) -> Result<Vec<ScreenEntry>>`, `pub fn apis(..) -> Result<Vec<ApiEntry>>`, `pub fn gaps(..) -> Result<Vec<Gap>>` (from `export::index`).
  - `#[derive(Serialize)] pub struct Body { url: String, status: i64, content_type: Option<String>, text: Option<String>, truncated: bool, binary_path: Option<String> }`
  - `pub fn read_body(dir: &ArchiveDir, url: &str, max_bytes: usize) -> Result<Body>`: first exchange whose `normalize_url` matches; binary (not valid UTF-8 in the first `max_bytes`) → `text: None`, `binary_path: Some(asset_path)`; error when no exchange has that URL.
  - CLI: `wret inspect {screens|apis|gaps} ARCHIVE`, `wret inspect body ARCHIVE URL [--max-bytes 32768]`; without `--json` a plain table / the text.
- [ ] **Step 1: Failing test** `inspect::tests::read_body_truncates_and_skips_binary`: 100 KB text body with `max_bytes = 32768` → `text.len() == 32768`, `truncated`; PNG bytes → `text: None`, `binary_path` ends with `.png`; unknown URL → `Err`.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat: wret inspect answers screen, API, gap and body questions`.

### Task 7: `--json` and exit codes

**Files:**
- Create: `src/failure.rs`
- Modify: `src/main.rs`, `src/capture.rs` (`Summary: Serialize`), `src/verify.rs` (`Report: Serialize`, `Miss: Serialize`), `src/browser.rs` (`launch` errors), `src/archive.rs` (`open`/`load` errors), `src/capture.rs` (root out of scope / unreachable)

**Interfaces:**
- Produces:
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum Failure { BrowserLaunch, Archive, RootUnreachable }` with `Display` (`"browser could not launch"`, `"archive missing, unreadable or newer"`, `"root URL unreachable or outside scope"`); attached with `anyhow::Context::context(Failure::X)`.
  - `pub fn exit_code(err: &anyhow::Error) -> u8` — walks `err.chain()` for a `Failure` (`downcast_ref::<Failure>()`): `BrowserLaunch`→3, `Archive`→4, `RootUnreachable`→5, none→2.
  - `Cli.json: bool` (`#[arg(long, global = true)]`). With `--json` each command prints one `serde_json::to_string(&result)`; errors print `{"error": "<msg>", "code": <n>}` on stdout.
  - `verify::Report.failure` serializes as `{"actions": [...Action], "reason": "..."}`.
  - `apis --json` prints `Vec<ApiEntry>` (reuse Task 5) — `archive::Endpoint` stays for the text output.
- [ ] **Step 1: Failing tests** `failure::tests::exit_code_maps_classes`: `anyhow!("x").context(Failure::Archive).context("outer")` → 4; `BrowserLaunch` → 3; `RootUnreachable` → 5; plain → 2.
- [ ] **Step 2:** FAIL. **Step 3:** implement and wire. **Step 4:** PASS.
- [ ] **Step 5:** e2e: `wret verify --json` on the good archive → stdout parses, `.failure == null`, exit 0; on the tampered one exit 1 and `.failure.reason` non-empty; `wret inspect screens /nonexistent --json` → exit 4.
- [ ] **Step 6:** `make lint && make test && cargo build --release && tests/e2e/run.sh` → PASS.
- [ ] **Step 7:** Commit `feat: --json output and exit codes that name the failure`.

### Task 8: Source maps

**Files:**
- Create: `src/sourcemap.rs` (pure)
- Modify: `src/capture.rs` (after exploration, before the final settle), `src/export.rs` (`sources/`), `src/main.rs` (`--no-sourcemaps`, `--sourcemaps-all`), `tests/e2e/site/app.js`, create `tests/e2e/site/app.js.map`, `tests/e2e/run.sh`

**Interfaces:**
- Produces:
  - `pub fn map_url(asset_url: &str, headers: &[(String, String)], body: &[u8]) -> Option<String>` — `SourceMap` / `X-SourceMap` header first, else the last `//# sourceMappingURL=` or `/*# sourceMappingURL= */` in the body; resolved against `asset_url`; `data:` URLs returned as-is.
  - `pub fn unpack(map: &[u8]) -> Vec<(PathBuf, String)>` — `sources[i]` paired with `sourcesContent[i]` (skip `null`); path: strip scheme (`webpack://`, `file://`), apply `sourceRoot`, drop `.`/`..`/empty segments; base64 `data:application/json` maps decoded first by the caller via `pub fn decode_data_url(url: &str) -> Option<Vec<u8>>`.
  - Capture: `Limits.sourcemaps: SourceMaps { Off, InScope, All }`; for each recorded Script/Stylesheet (filtered by `UrlFilter` unless `All`) whose map URL is not already recorded, evaluate `fetch(url, {mode: 'no-cors'})` in the page, settle, then check the recording has it; not recorded → `CaptureReport.sourcemaps_missing`.
  - Export: `sources/<host>/<unpacked path>`.
- [ ] **Step 1: Spike the LOW claim first.** Add `app.js.map` (with `sourcesContent: ["// original app source\n…"]`, `sources: ["webpack://app/src/app.ts"]`) and the `//# sourceMappingURL=app.js.map` line to `app.js`; implement only the in-page fetch; run e2e and check `archive.json` has an exchange for `app.js.map` with a body. If it is absent, switch the fetch to CDP `Network.loadNetworkResource` and store the body as an `Exchange` with `resource_type: "Other"` via `ArchiveDir::put_body` + `Recording::push`. Record which path worked in the commit message.
- [ ] **Step 2: Failing tests** `sourcemap::tests`: header beats comment; last comment wins; relative URL resolved; `unpack` maps `webpack://app/src/app.ts` → `app/src/app.ts`, `../../x.ts` stays inside, `null` content skipped; `decode_data_url` on a base64 map.
- [ ] **Step 3:** FAIL → implement → PASS.
- [ ] **Step 4:** e2e: `out/sources/127.0.0.1_$port/app/src/app.ts` exists and contains `original app source`.
- [ ] **Step 5:** `make lint && make test && cargo build --release && tests/e2e/run.sh` → PASS.
- [ ] **Step 6:** Commit `feat: record source maps at capture and unpack original sources at export`.

### Task 9: `serve` injects seed and clock

**Files:**
- Create: `src/determinism.rs` (move `page_determinism_js` + `PAGE_DETERMINISM_JS` from `src/browser.rs:48-96`)
- Modify: `src/browser.rs`, `src/serve.rs:442-510` (`answer`), `README.md:139-143`, `tests/e2e/site/` + `run.sh`

**Interfaces:**
- Produces:
  - `pub fn page_determinism_js(clock_ms: Option<i64>) -> String` (moved).
  - `pub fn inject_script(html: &[u8], script: &str) -> Vec<u8>` — inserts `<script>{script}</script>` right after the opening `<head …>` tag (ASCII case-insensitive); without `<head>`, after `<html …>`; without either, at the start (after a UTF-8 BOM if present). Bytes are scanned, not decoded.
  - `pub fn strip_csp_meta(html: &[u8]) -> Vec<u8>` — removes `<meta http-equiv="Content-Security-Policy" …>` (case-insensitive, either quote style).
  - In `answer` → `Answer::Hit`: when the recorded `content-type` starts with `text/html`, apply both and drop `content-security-policy` and `content-security-policy-report-only` response headers. `Proxy` holds `clock_ms: Option<i64>`.
- [ ] **Step 1: Failing tests** `determinism::tests`: `<HEAD lang=x>` → script follows it; no head with `<html>` → after `<html>`; bare fragment with BOM → after BOM; non-UTF-8 bytes outside the insertion unchanged; `strip_csp_meta` removes both quote styles and keeps other metas.
- [ ] **Step 2:** FAIL → implement → PASS.
- [ ] **Step 3:** e2e: add `site/rand.html` that fetches `/r/' + crypto.randomUUID() + '.json'` (server answers any `/r/*.json`), linked from `index.html`; after capture, start `wret serve "$work/archive" --port $((port+2))` in background, `curl -x` the root with `-H 'Accept: text/html'` and assert the body contains `CLOCK_MS`; kill serve.
- [ ] **Step 4:** Update README line "`wret serve` does not inject this" to say serve injects it.
- [ ] **Step 5:** `make lint && make test && cargo build --release && tests/e2e/run.sh` → PASS.
- [ ] **Step 6:** Commit `feat(serve): inject the determinism script into replayed HTML`.

### Task 10: `wret mcp`

**Files:**
- Create: `src/mcp.rs`
- Modify: `Cargo.toml` (`rmcp` with the stdio server feature — check crates.io for the current version and feature names before adding), `src/main.rs`

**Interfaces:**
- Consumes: `capture::run`, `verify::run`, `export::write`, `inspect::{screens, apis, gaps, read_body}`, `serve::run` (needs a variant that binds and returns `(SocketAddr, spki, JoinHandle)` instead of blocking: `pub async fn start(archive: &Path, addr: SocketAddr) -> Result<Running>`; `run` becomes `start` + wait for Ctrl-C).
- Produces: `wret mcp` (stdio). Tools and parameters exactly as spec §5 table: `capture(url, out, max_states?, depth?, click_everything?, profile_dir?)`, `verify(archive, cases?)`, `export(archive, out)`, `inspect_screens(archive)`, `inspect_apis(archive)`, `inspect_gaps(archive)`, `read_body(archive, url, max_bytes? = 32768)`, `serve_start(archive, port?)`, `serve_stop()`. Each returns the same struct as the CLI `--json` output. Errors return an MCP tool error whose text includes the exit-code class name. Capture progress: per new state if the SDK supports progress notifications; otherwise none (note in the skill).
- [ ] **Step 1:** Failing test `mcp::tests::tool_list_matches_spec`: the server's tool list names are exactly the nine above.
- [ ] **Step 2:** FAIL → implement → PASS.
- [ ] **Step 3:** Real surface: `printf '<initialize>\n<tools/call inspect_screens on the e2e archive>\n' | wret mcp` (JSON-RPC lines) returns the screens list. Add this as an e2e step.
- [ ] **Step 4:** `make lint && make test && cargo build --release && tests/e2e/run.sh` → PASS.
- [ ] **Step 5:** Commit `feat: wret mcp exposes capture, verify, export, inspect and serve as MCP tools`.

### Task 11: Plugin, skill, docs

**Files:**
- Create: `.claude-plugin/plugin.json`, `.mcp.json` (`{"mcpServers": {"wret": {"command": "wret", "args": ["mcp"]}}}`), `skills/wret/SKILL.md`, `skills/wret/reference.md`
- Modify: `README.md` (export, inspect, `--json`, exit codes, mcp, plugin install), `CLAUDE.md` (architecture table: `export.rs`, `inspect.rs`, `sourcemap.rs`, `determinism.rs`, `failure.rs`, `mcp.rs`; decisions: calls beside edges, format version), `CHANGELOG.md`

**Interfaces:**
- `SKILL.md` frontmatter `name: wret`, `description` triggering on: capture/clone/reverse-engineer a website, get a site's frontend or API, OpenAPI from a site, offline copy of a site. Body follows spec §6 items 1–7 plus the prerequisite check (`wret --version`; on failure tell the user `cargo install --path <repo>` and the CloakBrowser install). Exit-code table and gap→flag table copied from Global Constraints / Task 5.
- `reference.md`: export layout (spec §2 tree), JSON shapes of `Summary`, `Report`, `Index`, `Body` (copied from the built structs), recipes for rebuild / recover code / document API.
- [ ] **Step 1:** Write the files against the built commands (run each command once with `--json` and paste real shapes).
- [ ] **Step 2: Acceptance on the real surface.** In a temp dir, start the e2e fixture site, then run a fresh session with only the plugin: `claude -p --plugin-dir <repo> "Capture http://127.0.0.1:18450/ and write me docs for its API"` (check the current flag for loading a local plugin with `claude --help`). Pass = it finishes, uses `wret` commands or MCP tools, and its output names `/more.json` and `/data.txt`, without reading files under `src/`.
- [ ] **Step 3:** `make lint && make test`.
- [ ] **Step 4:** Commit `feat: Claude Code plugin with the wret skill and MCP server; docs`.
