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

If the global cargo `build-dir` (`/Volumes/Data/rust-build`) is not mounted, prefix
commands with `CARGO_BUILD_BUILD_DIR=$PWD/target/build`.

End-to-end check (the real surface): capture a site, stop its server, then
`wret verify <archive>` must PASS. Also corrupt one body in `bodies/` and confirm
verify FAILS with a shrunk walk.

## Architecture

Functional core (pure, unit-tested) vs imperative shell (browser I/O):

| File | Role |
|---|---|
| `src/archive.rs` | core + disk: `Exchange`, `RequestKey`, `ReplayIndex` (request → recording), `request_variant` (Next.js RSC), `api_endpoints`, `ArchiveDir` (archive.json, graph.json, content-addressed `bodies/`) |
| `src/graph.rs` | core: UI states, actions (`Navigate`, `Click`), edges, `walk(picks)`, page `fingerprint` |
| `src/filter.rs` | core: exploration scope (same origin, include/exclude, default deny list) |
| `src/browser.rs` | shell: launch CloakBrowser, `record` (Fetch at response stage), `replay` (Fetch at request stage), `settle` (network idle) |
| `src/probe.rs` | shell: JS run in the page (list candidates, click, observe) |
| `src/capture.rs` | breadth-first exploration that builds the state graph |
| `src/verify.rs` | proptest property over random walks; coverage report |
| `src/serve.rs` | `wret serve`: HTTP forward proxy with TLS interception (per-archive CA, per-host leaf certs); pure core `Replica::answer`, `response_headers`, `target_url` |
| `src/main.rs` | clap CLI: `capture`, `browse`, `verify`, `apis`, `serve` |

Decisions to keep:

- chromiumoxide's default args include `--enable-automation` (sets `navigator.webdriver`)
  → `disable_default_args()` and pass our own. Each session gets its own temp profile.
- verify uses `proptest` directly, not `proptest-state-machine`: that crate's model
  constructors take no arguments, so a graph loaded at runtime would need a global.
- Next.js `_rsc` is a SHA-256 of the router headers, not a random cache-buster. Keep
  it in the replay key.
- Clippy denies `unwrap_used`, `expect_used`, `panic`; `unsafe_code` is forbidden.
