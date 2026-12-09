# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

`wret` (Website Reverse Engineering Toolkit): capture any website with a real
browser (CloakBrowser over CDP), replay it offline, and verify with
property-based tests that the replica behaves like the recording. Replay-only by
design: the replica serves what was recorded and reports anything else as missing.

## Commands

```bash
make lint      # cargo fmt --check + cargo clippy --all-targets -D warnings
make test      # cargo test (unit tests of the pure core, no browser)
make install   # cargo install --path .
```

If `/Volumes/Data` (global cargo `build-dir` and the sccache cache) is not mounted, prefix
commands with `CARGO_BUILD_BUILD_DIR=$PWD/target/build CARGO_BUILD_RUSTC_WRAPPER= RUSTC_WRAPPER=`.

End-to-end check (the real surface): `tests/e2e/run.sh` (after `cargo build --release`).
It captures `tests/e2e/site` (browser storage, Range, long-poll, cross-site iframe,
lazy content), stops the site, requires `verify` to PASS, then tampers one body and
requires `verify` to FAIL. CI runs it with stock Chrome (`WRET_BROWSER_ARGS`).
Never stop wret processes with `pkill -x wret`: it kills every session's runs.

## Architecture

Functional core (pure, unit-tested) vs imperative shell (browser I/O):

| File | Role |
|---|---|
| `src/archive.rs` | core + disk: `Exchange`, `RequestKey`, `ReplayIndex` (request → recording), `request_variant` (Next.js RSC), `api_endpoints`, `ArchiveDir` (archive.json, graph.json, content-addressed `bodies/`) |
| `src/graph.rs` | core: UI states, actions (`Navigate`, `Click`), edges, `walk(picks)`, page `fingerprint` |
| `src/openapi.rs` | core: `build_spec`, OpenAPI 3.1 from recorded XHR/fetch exchanges (path templating, query params, JSON schema inference) |
| `src/fill.rs` | core: forms the page lists (`Form`, `Input`), `sample_value` per field type, `--fill NAME=VALUE` overrides → `Action::Fill` |
| `src/filter.rs` | core: exploration scope (same origin, include/exclude, default deny list) |
| `src/browser.rs` | shell: launch CloakBrowser, `record` (Fetch at response stage), `replay` (Fetch at request stage), `settle` (network idle) |
| `src/probe.rs` | shell: JS run in the page (list candidates, click, observe) |
| `src/capture.rs` | breadth-first exploration that builds the state graph |
| `src/verify.rs` | proptest property over random walks; coverage report |
| `src/serve.rs` | `wret serve`: HTTP forward proxy with TLS interception (per-archive CA, per-host leaf certs); pure core `Replica::answer`, `response_headers`, `target_url` |
| `src/export.rs` | core + `write` shell: `wret export` folder (`asset_path` URL → file, `index`, `index_md`, `flows_md`, `auth_md`, `annotate_screens` for `x-wret-screens`, gaps with the flag that fixes each) |
| `src/inspect.rs` | `wret inspect`: screens, apis, gaps from `export::index`; `read_body` picks the same asset and path as export |
| `src/sourcemap.rs` | core: a script's or stylesheet's map URL (header, comment, `data:`), unpack `sourcesContent` into files |
| `src/stream.rs` | core: `Stream` (WebSocket frames, EventSource events), `StreamLog` (recording from `Network` events), `replay_js` (in-page `WebSocket`/`EventSource` stand-ins) |
| `src/determinism.rs` | core: `page_determinism_js` (fixed seed, pinned clock), `inject_script` and `strip_csp_meta` for `serve` |
| `src/failure.rs` | `Failure` classes attached as error context; `exit_code` maps them to 3/4/5, anything else 2 |
| `src/mcp.rs` | `wret mcp`: rmcp stdio server; each tool calls the CLI command's function and returns its `--json` document; errors start with the failure class |
| `src/main.rs` | clap CLI: `capture`, `browse`, `verify`, `apis [--openapi FILE]`, `inspect`, `serve`, `export`, `mcp`; global `--json`; exit code from `failure::exit_code` |

The repo is also a Claude Code plugin: `.claude-plugin/plugin.json`, `.mcp.json`
(runs `wret mcp`), `skills/wret/SKILL.md` (the agent's loop, exit codes, gap → flag)
and `skills/wret/reference.md` (export layout, JSON shapes, recipes). When a command,
flag, JSON field or gap string changes, update the skill in the same commit.

Decisions to keep:

- chromiumoxide's default args include `--enable-automation` (sets `navigator.webdriver`)
  → `disable_default_args()` and pass our own. Each session gets its own temp profile.
- verify uses `proptest` directly, not `proptest-state-machine`: that crate's model
  constructors take no arguments, so a graph loaded at runtime would need a global.
- `graph::fingerprint` collapses whitespace and turns every digit run into `#`, so
  clocks, counters and relative dates do not split one page into many states. The cost:
  pages that differ only in numbers ("Cart has 1 item" vs "Cart has 3 items") are one
  state, so capture does not explore them separately and verify does not catch a
  replica that shows the wrong number.
- Next.js `_rsc` is a SHA-256 of the router headers, not a random cache-buster. Keep
  it in the replay key.
- chromiumoxide adds `--` to every arg: write switches WITHOUT dashes (`launch_args`),
  or Chromium silently ignores them (`----fingerprint=...`). A unit test guards this.
- Site isolation is turned off so cross-site iframes share the page's process and
  its `Fetch` interception.
- A `Navigate` action means "open in a fresh tab": cookies and storage of the recorded
  origins are cleared first (`probe::perform`), in capture and verify alike.
- Replay handles requests sequentially. Recording handles each paused response in
  its own task (a large video body can take longer than the 30s CDP timeout and
  must not hold up the rest), and a sequence number taken on arrival keeps the
  archive in event order: that order decides which response replay serves first.
- Every document gets a fixed random seed and a clock starting at the capture's
  `clock_ms` (`determinism::page_determinism_js`), in capture and verify alike: pages
  build URLs from `crypto.getRandomValues` ids and `Date` cache busters. `serve`
  inserts the same script into replayed HTML and strips its Content-Security-Policy.
- Settle learns a request as "never finishes" only when its kind can stay open
  (XHR, fetch, media). Documents, scripts, styles, images and fonts always finish;
  one still loading at the timeout is a slow server, reported and waited for again.
- `Action::Fill` sets every field through the native value setter plus `input`/`change`
  events, then submits in one action (`requestSubmit()`, or Enter on a lone field):
  input values are not in the fingerprint, so a fill without submit would not reach a
  new state. Values live in the action, so verify types what capture typed. Password
  forms are never filled; POST forms count as dangerous (`--click-everything`).
- Requests learned as never finishing are stored in the report (`never_finished`) and
  held open in replay (left paused, listed in verify's `held_open`, never a failure);
  verify seeds settle with them. A URL that was recorded after all gets no gap.
- The requests each UI action made are stored beside the edges in `Graph.calls`
  (keyed by from-state and action); the first traversal wins, later repeats of the
  same action are not recorded again.
- WebSocket and EventSource streams are recorded from CDP `Network` events
  (`Fetch` sees no WebSocket frames and an event stream's body never ends, so
  `record_one` skips it) into `Archive.streams`, and replayed by an in-page script
  (`stream::replay_js`) that replaces `WebSocket` and `EventSource`: verify adds it
  with `addScriptToEvaluateOnNewDocument`, `serve` inserts it with the determinism
  script. In verify an unrecorded URL fails and is reported through the
  `__wretStreamMiss` binding (a real WebSocket would reach the network); in serve
  it opens for real and the proxy logs the MISS. Archives before format 3 get no
  stand-ins (`Archive::recorded_streams` is `None`).
- `archive::FORMAT` is 3 and written into `archive.json`; an archive without
  `format` loads as 1. New archive fields are `#[serde(default)]`. An archive with
  a newer `format` fails as `Failure::Archive` (exit 4).
- Source maps are fetched from inside the page so the recording picks them up; a
  map the page cannot fetch (its CSP blocks both in-page paths) is loaded with
  `Network.loadNetworkResource` in a helper `about:blank` tab of the same browser.
- No redaction anywhere: archive, export, inspect and MCP hold headers, cookies and
  tokens exactly as recorded (owner's decision; fidelity wins).
- `--json` prints exactly one JSON document on stdout; every log line goes to
  stderr. `wret mcp` relies on this, since stdout is its transport.
- Clippy denies `unwrap_used`, `expect_used`, `panic`; `unsafe_code` is forbidden.
