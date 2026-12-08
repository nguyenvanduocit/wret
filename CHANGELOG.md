# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

Added:

* `wret capture --export <DIR>`: also writes the plain-file export folder once the archive is saved

Fixed:

* a navigation clears the recorded origins' sessionStorage too: a site that remembers a dismissed banner there no longer leaves every later state unreachable

## [v0.6.0] - 2026-12-05 — wret

The project becomes wret, a Website Reverse Engineering Toolkit written in Rust.
The goscrape Go code is removed; its last version is commit 42546e9.

Added:

* `wret capture`: explores a site in CloakBrowser (links, buttons, tabs, client-side routes), records every request/response and a UI state graph
* `wret browse`: offline replica in a browser window, every request answered from the archive
* `wret verify`: property-based check (proptest) that random walks through the recorded graph replay identically offline, shrinking failures to the minimal walk
* `wret apis`: XHR/fetch endpoints seen during capture
* `wret apis --openapi <FILE>`: OpenAPI 3.1 spec inferred from recorded API traffic (path templating, query params, request/response JSON schemas with examples)
* Next.js App Router replay: RSC payloads told apart from HTML by request headers, `_rsc` kept as part of the key
* `wret serve`: the replica as an HTTP(S) proxy for any browser (per-archive CA), with Range and HEAD support
* capture scrolls each state (lazy content), follows a start-page redirect to another origin, records cross-site iframes, saves after every state and on Ctrl+C, and ignores long-poll requests when waiting for the page to settle
* replay serves HTTP Range requests from recorded bodies and never leaves a request hanging
* verify walks every recorded transition once before the random walks, clears cookies and storage on every navigation, and reports a failure up to the failing step
* end-to-end test (`tests/e2e/run.sh`) and CI job
* capture records which UI action made which requests, the DOM, visible text and a screenshot of every state, request headers, and a report of what it could not do (skipped clicks, state limit, slow, failed and excluded URLs, missing source maps)
* capture fetches the source maps that scripts and stylesheets reference (`--no-sourcemaps`, `--sourcemaps-all`), also when the page's CSP blocks them
* `wret export <ARCHIVE> <OUT>`: a folder for AI agents: `INDEX.md`/`index.json`, one folder per screen (`screen.png`, `dom.html`, `text.md`, `screen.json`), `api/openapi.json` with `x-wret-screens`, `api/flows.md`, `api/auth.md`, `api/examples/`, every body under `assets/`, original files from source maps under `sources/`, and gaps with the flag that closes each
* `wret inspect screens|apis|gaps|body`: quick answers about an archive without a full export
* global `--json` (one JSON document on stdout, logs on stderr) and exit codes that name the failure: 1 verify difference, 2 usage or unexpected, 3 browser launch, 4 archive missing/unreadable/newer format, 5 root URL unreachable or out of scope
* archive `format` version (2); a newer archive is refused with exit 4, archives without it still load
* `wret serve` injects the fixed random seed and capture clock into replayed HTML and removes its Content-Security-Policy, so random-id and cache-buster URLs hit offline
* `wret mcp`: capture, verify, export, inspect_screens, inspect_apis, inspect_gaps, read_body, serve_start and serve_stop as MCP tools over stdio, with progress notifications during capture
* Claude Code plugin in the repo (`claude --plugin-dir <repo>`): the `wret` skill teaches an agent to capture, close gaps, verify, export and answer from the export; `.mcp.json` runs `wret mcp`

Fixed:

* `wret capture --headed --profile-dir` explored before the user could log in: when stdin is a terminal it now opens the start page and waits for Enter (never in scripts, CI or MCP)
* verify failed on sites with a long-poll request the server never answers during capture: such requests are now stored in the capture report (`never_finished`, gap `never_finished`) and held open in replay like the live site, listed in verify's `held_open`; a request recorded after the settle timeout gets no gap
* pages that build URLs from random ids or the clock (`/builder/<id>`, `?2026-11-5-7-24`) missed in replay: every document now gets a fixed random seed and the capture's clock
* on media-heavy sites, slow images and scripts were taken for never-ending requests and later skipped, and one large video held up recording of everything behind it, so resources were lost
* browser flags were passed with a doubled `--` and ignored by Chromium (`--proxy`, `--user-agent`, CloakBrowser `--fingerprint`)

## goscrape (Go) — last changes before wret

Added:

* Next.js apps are detected automatically and mirrored so they hydrate and navigate offline: original URLs kept, RSC payloads saved per page, lazily loaded chunks and `/_next/image` sources downloaded
* `--serve` maps clean page URLs to their `.html` file and answers Next.js RSC, segment-prefetch and `/_next/image` requests

## [v0.5.0] - 2026-05-25

Added:

* `--url-file` to read URLs to scrape from a file (one URL per line; blank lines and `#` comments ignored), merged and de-duplicated with positional URLs
* `--no-follow` for allowlist scraping: download only the given URLs (and their page assets) without following `<a>` links
* in `--no-follow` mode a URL list is best-effort — a failing URL is logged and skipped instead of aborting the whole batch

Fixed:

* write output directly under the `--output` directory instead of nesting it under the host directory

## [v0.3.0] - 2025-01-01

Added:

* body background attribute support
* fragments at the end of the URL are now filtered
* support srcset attribute for image downloading

Fixed:

* inline css gets processed correctly
* --include / --exclude parameter list handling

## [v0.2.0] - 2024-06-21

Added:

* add cookie loading and storing support
* add docker image build
* add header parameter support
* add user agent parameter support
* support serving directory in local webserver

Changed:

* improved error messages
* reduced dependencies and binary size

Fixed:

* fix asset downloading
* fix downloading of binary files
* fix logger output
* fix logger verbose flag usage
* fix stopping of program using ctrl+c

## [v0.1.1] - 2023-02-11

Added:

* binaries for releases
* http request timeout configuration support
* proxy configuration support

Fixed:

* do not abort scraping on error


## [v0.1.0] - 2022-06-26

First version of goscrape released.
