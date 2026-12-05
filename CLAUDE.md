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
| `src/filter.rs` | core: exploration scope (same origin, include/exclude, default deny list) |
| `src/browser.rs` | shell: launch CloakBrowser, `record` (Fetch at response stage), `replay` (Fetch at request stage), `settle` (network idle) |
| `src/probe.rs` | shell: JS run in the page (list candidates, click, observe) |
| `src/capture.rs` | breadth-first exploration that builds the state graph |
| `src/verify.rs` | proptest property over random walks; coverage report |
| `src/serve.rs` | `wret serve`: HTTP forward proxy with TLS interception (per-archive CA, per-host leaf certs); pure core `Replica::answer`, `response_headers`, `target_url` |
| `src/mcp.rs` | `wret mcp`: rmcp stdio server; each tool calls the CLI command's function and returns its `--json` document; errors start with the failure class |
| `src/main.rs` | clap CLI: `capture`, `browse`, `verify`, `apis [--openapi FILE]`, `serve` |

Decisions to keep:

- chromiumoxide's default args include `--enable-automation` (sets `navigator.webdriver`)
  → `disable_default_args()` and pass our own. Each session gets its own temp profile.
- verify uses `proptest` directly, not `proptest-state-machine`: that crate's model
  constructors take no arguments, so a graph loaded at runtime would need a global.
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
  `clock_ms` (`browser::page_determinism_js`), in capture and verify alike: pages
  build URLs from `crypto.getRandomValues` ids and `Date` cache busters.
- Settle learns a request as "never finishes" only when its kind can stay open
  (XHR, fetch, media). Documents, scripts, styles, images and fonts always finish;
  one still loading at the timeout is a slow server, reported and waited for again.
- Clippy denies `unwrap_used`, `expect_used`, `panic`; `unsafe_code` is forbidden.
