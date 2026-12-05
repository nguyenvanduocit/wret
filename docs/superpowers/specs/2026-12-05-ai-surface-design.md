# wret for AI agents: capture a site, hand back its frontend and backend API

Status: draft for review · 2026-12-05

## Intent

An AI agent points wret at a website and gets back everything it needs to
work on the site's frontend and backend API, without scraping human-readable
output or reading opaque archive internals. The agent then does one or more of:

1. **Rebuild** the site in its own stack: needs each screen (DOM after JS,
   screenshot, text) and the API calls each screen and action makes.
2. **Recover the original code**: needs the asset tree (HTML/JS/CSS/media) and,
   where the site ships source maps, the original sources.
3. **Document and integrate the API**: needs the OpenAPI spec, the auth scheme,
   and the order of calls per user action.

The owner wants all three, served through a skill, the CLI and an MCP server.

## Goals

- One loop an agent can drive alone: capture → read gaps → recapture → verify → export.
- Every command an agent runs has a machine-readable result (`--json`) and an
  exit code that names the failure class.
- An export folder an agent explores with its own tools (Read, rg, image view),
  loading only what it needs.
- The link between UI and API: which action, on which screen, called which
  requests, in which order.
- `wret serve` gives an agent's own browser the same replay `verify` sees.
- A Claude skill that teaches the loop, and an MCP server for agents without a shell.

## Non-goals

- Generating the rebuilt frontend or an SDK. wret delivers the material; the
  agent writes the code.
- An HTTP API or a daemon. `serve` already covers live access.
- Filling forms, popups and new tabs, WebSockets/SSE (existing limits, `README.md`).
- Deobfuscating minified code when no source map exists.

## Anti-goals (a failure even if it works)

- Large bodies (a 5 MB bundle) pushed through a tool response or stdout into the
  agent's context.
- The MCP server growing its own logic, so CLI and MCP disagree.
- Breaking archives captured before this change.
- Fetching from the network during export or serve: wret stays replay-only after capture.

## Constraints

- Functional core / imperative shell (`CLAUDE.md`): new logic (attribution,
  export layout, source-map unpacking, HTML injection, gap report) is pure and
  unit-tested; I/O stays at the edge.
- Clippy denies `unwrap_used`, `expect_used`, `panic`; `unsafe_code` forbidden.
- `tests/e2e/run.sh` stays the real-surface check and gains assertions for the new parts.
- Archive format: new fields are optional with `#[serde(default)]`.

## Approaches considered

| | Approach | Trade-off |
|---|---|---|
| A | Export folder + `--json` on commands + skill | Agent uses its own file tools, no context blow-up; export is a snapshot, re-run after recapture (cheap, deterministic) |
| B | MCP server with query tools only | Fits agents without a shell; large bodies flow through context, second surface to keep in sync |
| C | A + B, MCP as a thin layer over the same core | **Chosen by the owner.** Both agent kinds served; cost is keeping MCP thin |

An HTTP API was dropped: `serve` covers live access and a daemon adds nothing.

## Design

### 1. Capture records the UI ↔ API link, the DOM and a screenshot

**Request log.** `Recording` keeps, next to the deduplicated exchanges, a log of
every response that arrived, in arrival order (`seq`), as a `RequestRef`
`{method, url, variant, resource_type, status}`. The log is appended before
deduplication, so a request that repeats a recorded one still shows up.
`Recording::take_log()` drains it.

**Attribution.** `Explorer::step` drains the log right before `perform` (dropping
what `reach` replayed) and right after the settle that follows it. The drained
refs are stored **beside** the edges, not on them, so edge identity and verify's
walks stay unchanged (`Graph::add_edge` dedups by full equality, `src/graph.rs:68`):
`Graph.calls: Vec<Calls { from: Option<StateId>, action: Action, to: StateId, requests: Vec<RequestRef> }>`
(`#[serde(default)]`; `from: None` is the root navigation). The first traversal
of an `(from, action)` pair wins; later traversals add nothing. A `Navigate`
answered by `nav_cache` (`src/capture.rs:220`) reuses the requests recorded the
first time that URL was loaded. Requests that arrive outside any step
(background polling during `reach`) are dropped, not guessed. *(Builder-check
answer, my call.)*

**Screens.** When `step` interns a new state, capture saves into `bodies/`:
- `document.documentElement.outerHTML` after settle → `State.dom: Option<String>` (hash)
- a full-page PNG screenshot → `State.screenshot: Option<String>` (hash)
- the visible text `probe::observe` already reads → `State.text: Option<String>` (hash)

Flag `--no-screenshots` turns screenshots off (size and time on large captures).

**Request headers.** `Exchange.request_headers: Vec<(String, String)>`
(`#[serde(default)]`). They are already read (`request_headers(req)`,
`browser.rs` `record_one`) and needed to describe auth.

**Source maps.** After exploration, capture reads each recorded Script and
Stylesheet body for `//# sourceMappingURL=` / `/*# sourceMappingURL=*/` and the
`SourceMap` / `X-SourceMap` response header, resolves the URL, and fetches
missing maps **inside the page** (`fetch()` from the tab, so the recording
interception stores them like any other exchange, with resource type `Other`).
Inline `data:` maps are unpacked at export, not fetched. Chrome under CDP does
not request maps by itself, so without this step none are recorded.
`--no-sourcemaps` skips it.

Scope and fetch mode *(my call)*: only maps of scripts and stylesheets whose URL
passes the capture's `UrlFilter`; `--sourcemaps-all` includes third-party ones.
The in-page fetch uses `mode: 'no-cors'`: response-stage interception sees the
body before CORS applies. That is **unverified (LOW)**; build step 4 starts with
an e2e check of it, and if it fails the fallback is CDP
`Network.loadNetworkResource` with the body stored as an exchange directly.
A map that is referenced, in scope, and not obtained is a gap; an out-of-scope
map is not.

**Format version.** `Archive.format: u32` (`#[serde(default)]` = 1 for archives
without it); this change writes 2. Any change old code would misread bumps it.
A wret that loads an archive with a higher `format` exits 4. Builds from before
this change cannot detect it; accepted. *(My call.)*

**Clock compatibility.** `Archive.clock_ms` becomes `Option<i64>` with
`#[serde(default)]`. `None` (archives from before `d921516`) means "do not pin
the clock" in `Session::launch`; the random seed is still fixed.

### 2. `wret export ARCHIVE OUT`

Writes a folder an agent explores with file tools. Idempotent: it removes and
rewrites `OUT` only when `OUT` is empty or holds a previous export
(`OUT/.wret-export` marker); otherwise it refuses.

```
OUT/
  INDEX.md                 entry point: site, counts, screen table, API table, gaps, how to read this folder
  index.json               same content as INDEX.md, machine-readable
  screens/
    <id>-<slug>/           one per state, slug from title
      screen.png           screenshot (if captured)
      dom.html             DOM after JS
      text.md              visible text
      screen.json          {id, url, title, reached_by: [actions from the root], actions: [{action, to, requests: [...]}]}
  api/
    openapi.json           existing `build_spec`, plus `x-wret-screens` on each operation (which screens call it)
    flows.md               per action: "screen 3 → click 'Add to cart' → POST /api/cart (200) → GET /api/cart (200)"
    auth.md                auth scheme seen: header names, cookie names, token values and shape, which endpoints need it
    examples/<op>/         request.json + response.json for each operation (bodies truncated to `--max-example-bytes`, default 64 KB)
  assets/
    <host>/<path>          every recorded body by URL; query strings → `name~<8-hex>.ext`; directory URLs → `index.html`
  sources/
    <map-source-path>      original files from `sourcesContent` of every recorded or inline source map
```

Rules (pure, in a new `src/export.rs` core):
- **Path mapping** of URL → file is a pure function with unit tests for query,
  trailing slash, `..`, very long names, case collisions on case-insensitive disks.
- **Same URL, several bodies** (variants, POSTs, changed responses): the first in
  archive order is the asset; the others are listed in `index.json`, never
  silently dropped.
- **Exact values, no redaction** *(owner's decision)*: headers, cookies, tokens
  in bodies and URLs are exported, inspected and returned by MCP exactly as
  recorded. The archive and the agent are the owner's; fidelity wins.
- **Gaps** section, from capture's summary stored in the archive
  (`Archive.report`, new, optional): skipped dangerous clicks, unreachable states,
  state limit hit, slow resources at settle timeout, requests that failed,
  login/signup pages excluded by default, source maps referenced but not found.
  Each gap names the flag that would close it (`--click-everything`,
  `--max-states`, `--settle-max-ms`, `--profile-dir`, `--no-default-excludes`).

### 3. Machine-readable CLI

- Global `--json`: the command prints exactly one JSON document on stdout at
  the end; progress and logs go to stderr. Without `--json` output is unchanged.
- Each command's JSON is a `serde` struct in the module that produces it
  (`capture::Summary`, `verify::Report`, ...), so CLI, MCP and tests share one shape.
  `verify --json` includes the minimal failing walk as structured actions.
- Exit codes (documented in `--help` and the skill):

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | `verify` found a difference |
| 2 | usage or unexpected error |
| 3 | browser could not launch |
| 4 | archive missing, unreadable, or `format` newer than this wret |
| 5 | root URL unreachable or outside scope |

  Errors carry the class as a typed error at the boundary (`main.rs`), not by
  matching message text.

- New `wret inspect ARCHIVE` for quick questions without a full export:
  `inspect screens`, `inspect apis`, `inspect body <url> [--max-bytes N]`,
  `inspect gaps`. Same core as export, prints JSON (or a table without `--json`).

### 4. `wret serve` injects the seed and clock

For `text/html` responses, `serve` inserts
`<script>{page_determinism_js(clock_ms)}</script>` as the first child of
`<head>` (or before the first tag when there is no `<head>`). The insertion is a
pure function `inject_script(html, script) -> Vec<u8>` with unit tests.
Content-Length is recomputed; `Content-Security-Policy` headers and
`<meta http-equiv="Content-Security-Policy">` that would block an inline script
are removed from replayed HTML (the replica is local; this is documented).
`page_determinism_js` moves from `browser.rs` to a shared place both use.
README's "`wret serve` does not inject this" line goes away.

### 5. `wret mcp`: MCP server over stdio

Uses the official Rust MCP SDK (`rmcp`; verify the current crate and version
before adding). Every tool calls the same function the CLI command calls and
returns the same JSON struct. No logic of its own.

| Tool | Returns |
|---|---|
| `capture(url, out, options)` | capture summary; long-running, sends MCP progress notifications per new state |
| `verify(archive, cases)` | verify report |
| `export(archive, out)` | export path + `index.json` content |
| `inspect_screens(archive)` / `inspect_apis(archive)` / `inspect_gaps(archive)` | JSON lists |
| `read_body(archive, url, max_bytes)` | body text up to `max_bytes` (default 32 KB) with `truncated: bool`; binaries return the path in the export instead |
| `serve_start(archive, port)` / `serve_stop()` | proxy address and the browser flags (CA SPKI) |

Large content is returned as file paths, never inlined beyond `max_bytes`.

### 6. Distribution: one Claude Code plugin in this repo

```
.claude-plugin/plugin.json
skills/wret/SKILL.md          the loop, decision points, exit codes, gaps → flags
skills/wret/reference.md      export layout, JSON shapes, recipes for routes 1/2/3
.mcp.json                     runs `wret mcp`
```

Prerequisites *(my call)*: the plugin ships no binary. `wret` (from
`make install`) and CloakBrowser must be installed; `SKILL.md` starts by running
`wret --version` and, if it fails, tells the user the two install commands
instead of trying to build anything. The acceptance test installs both first.

`SKILL.md` teaches:
1. Capture with `--json`; on exit 3/5 what to check.
2. Read `gaps`; recapture with the flag each gap names; ask the user to log in
   (`--headed --profile-dir`) when the site needs it, instead of guessing credentials.
3. `verify --json` until PASS, or report why not.
4. `export`, then start from `INDEX.md`.
5. Recipes: rebuild (screens + flows), recover code (`sources/` first, `assets/`
   second), document API (`openapi.json` + `auth.md` + `examples/`).
6. `serve` for driving the replica in its own browser.
7. Rules: only capture sites the user may copy. Exports hold live tokens and
   cookies exactly as recorded: keep them local and out of commits.

## Build order

Each part ships and is usable on its own:

1. Capture: request log + attribution, DOM/screenshot/text, request headers,
   `clock_ms: Option`, `Archive.report`.
2. `export` + `inspect` (needs 1 for screens and flows; works on old archives with fewer sections).
3. `--json` + exit codes.
4. Source maps at capture + `sources/` in export.
5. `serve` injection.
6. `mcp`.
7. Plugin + skill (written last, against the real commands).

## Verification

- Unit tests for each pure core function listed above.
- `tests/e2e/run.sh` gains: export of the e2e site has `INDEX.md`, a screen per
  state with a PNG, a flow line for the long-poll page, an `openapi.json`
  operation with `x-wret-screens`; a source-mapped script in `tests/e2e/site`
  unpacks into `sources/`; `serve` replay of a random-id page hits.
- Real surface: a fresh Claude Code session with only the plugin installed gets
  the prompt "capture <e2e site> and write me its API docs" and finishes
  without reading wret's source.

## Left to the builder

- Root-request attribution shape (`Edge.from: Option` vs `Graph.root_requests`).
- Slug rules for screen folders; screenshot size cap.
- `inspect` subcommand table format without `--json`.
- Exact MCP crate version and progress-notification API.
