---
name: wret
description: Capture, clone or reverse-engineer a website with wret: record it in a real browser, check the offline replica, then export its screens, frontend code (assets and source-mapped sources) and backend API (OpenAPI spec, flows, auth, examples). Use when the user wants to capture/clone/reverse-engineer a site, get a site's frontend or API, generate OpenAPI from a site, document a site's API, or make an offline copy of a site.
---

# wret: capture a site, hand back its frontend and API

wret drives a real browser (CloakBrowser) through a site, records every request
and response plus a graph of UI states, replays it offline, and exports a folder
you read with file tools. Everything you need is in its output; do not read
wret's source code.

JSON shapes, the export layout and the recipes are in [reference.md](reference.md).

## 0. Prerequisites

Run `wret --version`. If it fails, stop and tell the user to install both:

```
npx cloakbrowser install           # the browser, into ~/.cloakbrowser
cargo install --path <wret repo>   # the wret binary (or `make install` in the repo)
```

Do not try to build or download anything yourself.

## Two ways to call it

- **CLI** (full surface): `wret <command> ... --json` prints exactly one JSON
  document on stdout; logs and progress go to stderr. Errors print
  `{"error": "...", "code": N}` and exit with code N.
- **MCP tools** from this plugin's `wret` server: `capture`, `verify`, `export`,
  `inspect_screens`, `inspect_apis`, `inspect_gaps`, `read_body`, `serve_start`,
  `serve_stop`. They return the same JSON as `--json`; an error's text starts with
  its class (`BrowserLaunch`, `Archive`, `RootUnreachable`, `Error`).
  MCP `capture` takes only `url`, `out`, `max_states`, `depth`, `click_everything`,
  `fill` (`{"NAME": "VALUE"}`), `profile_dir`; MCP `capture`/`verify` always use CloakBrowser. For any other
  flag (`--settle-max-ms`, `--include`, `--no-default-excludes`, `--sourcemaps-all`,
  `--browser`, `--headed`, ...) use the CLI.

Capture and verify take minutes on a real site. Run them in the background or
with a long timeout, never in a short-timeout call.

## Exit codes

| Code | Meaning | What to do |
|---|---|---|
| 0 | success | continue |
| 1 | `verify` found a difference | read `failure` in the report (step 3) |
| 2 | usage or unexpected error | read the error; check the command line with `wret <command> --help` |
| 3 | browser could not launch | CloakBrowser missing: `npx cloakbrowser install` (or `--browser /path/to/chrome`); in a container add `--no-sandbox` |
| 4 | archive missing, unreadable, or `format` newer than this wret | check the archive path; a newer format needs a newer wret |
| 5 | root URL unreachable or outside scope | check the URL loads (`curl -I`), the proxy (`-p`), and that `--include`/`--exclude` do not exclude the start page |

clap usage errors, `--help` and `--version` exit 2 without JSON.

## The loop

### 1. Capture

```
wret capture <URL> -o <archive> --json
```

Prints a summary: `states`, `edges`, `exchanges`, and `report` (what capture
could not do). Exploration stays on the start URL's origin. Keep `--max-states`
(default 50) small for a first look on a big site, then raise it.
`--export <DIR>` also writes the export folder (step 4) once the archive is
saved; the summary then carries `"export": "<DIR>"`.

Forms are filled with sample values (`test` in text fields); when a search or
filter needs a meaningful value, pass it by field name: `--fill q=shoes`.

### 2. Read the gaps, recapture to close them

```
wret inspect gaps <archive> --json      # or MCP inspect_gaps
```

Each gap has `kind`, `detail` and `fix`. Recapture into the same `-o` with the
flag the fix names:

| `kind` | `fix` |
|---|---|
| `skipped_dangerous` | `--click-everything` |
| `unreachable` | `reduce non-determinism or --depth` |
| `state_limit` | `--max-states` |
| `slow` | `--settle-max-ms` |
| `failed` | `check --proxy / site availability` |
| `excluded` | `--include / --no-default-excludes` |
| `sourcemap_missing` | `map not served (or needs login: --profile-dir)` |
| `missing_section` | `recapture with this wret` |
| `never_finished` | `expected: replay holds it open like the live site` |

Judgement calls:
- `--click-everything` clicks delete/logout/pay/submit labels, submits POST forms,
  and changes server data. Ask the user before using it on a real account.
- `excluded` login/signup pages, or a site that shows a login wall: ask the user
  to log in. They run `wret capture <URL> --headed --profile-dir <profile>` in
  their own terminal, log in in the browser window, and press Enter in that
  terminal (capture waits for it only when stdin is a terminal). You cannot
  press Enter: ask the user to run that one command, then continue with the
  resulting archive and the same `--profile-dir` for later captures.
  Never guess or type credentials yourself.
- `never_finished` (one per URL, `detail` is the URL) is no defect: the live
  site never answers that request (long-poll, stream). Nothing to recapture.
- A gap you cannot close is fine: report it to the user with its `detail`.

### 3. Verify until PASS

```
wret verify <archive> --json            # exit 0 PASS, 1 difference
```

The report has `edges_covered`/`edges_total`, `states_covered`/`states_total`,
`failure` (`null` on PASS, else `{actions, reason}`: the minimal failing walk),
`minor_misses` (images, fonts, media not in the archive) and `held_open` (long-poll
requests the live site never answered during capture, gap `never_finished`; replay
holds them open the same way, which is expected and never fails verify).
WebSocket messages and server-sent events are recorded in `archive.json` `streams`
and played back in verify and `serve`; a connection to an unrecorded stream URL
fails verify like a missing XHR. On FAIL,
recapture with the flag the reason points to (a slow resource → `--settle-max-ms`)
and verify again. Stop after two attempts that fail the same way and tell the user why.

### 4. Export, then start from INDEX.md

```
wret export <archive> <out> --json
```

`<out>` must be missing, empty, or a previous export (it is replaced). Read
`<out>/INDEX.md` first: it has the screen table, the API table, the gaps and how
the folder is laid out. For one quick answer without exporting, use
`wret inspect screens|apis|gaps <archive> --json` or
`wret inspect body <archive> <url> --json` (MCP `read_body`).

### 5. Answer from the export

- **Rebuild the site**: `screens/*/screen.png` + `dom.html` + `text.md` per
  screen, `api/flows.md` for what each action does, `screen.json` for how
  screens connect.
- **Recover the frontend code**: `sources/` first (original files from source
  maps), `assets/` second (the shipped bundles, HTML, CSS).
- **Document the API**: `api/openapi.json` (each operation's `x-wret-screens`
  names the screens that call it), `api/auth.md`, `api/examples/<operationId>/`
  for real request/response pairs, `api/flows.md` for the order of calls.

Details for each recipe are in reference.md.

### 6. Drive the replica in a browser

```
wret serve <archive> --port 8899 --json   # or MCP serve_start / serve_stop
```

Prints `listen`, `ca_cert`, `ca_spki_sha256` and `chromium_args`. Launch any
Chromium (your browser tool included) with `chromium_args` and a fresh
`--user-data-dir`, then open the site's original URLs. Every response comes from
the archive; an unrecorded request gets 404 with header `x-wret: not-recorded`.
serve injects the capture's random seed and clock into replayed HTML and strips
its Content-Security-Policy so that script runs; this only affects the local
replica. `wret browse <archive>` opens the replica in a window for the user.

## Rules

- Only capture sites the user owns or is allowed to copy.
- Archives and exports hold live tokens and cookies exactly as recorded (no
  redaction). Keep them local, out of commits and out of anything you publish;
  when you quote `auth.md` or examples to the user, say they contain live values.
- The replica is replay-only: anything not explored during capture is missing,
  not invented. Say so when a screen or call the user asks about is not in the export.
