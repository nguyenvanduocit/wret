# wret — Website Reverse Engineering Toolkit

Turn any website, including JavaScript-heavy web apps, into an offline replica
that behaves like the original, and prove that it does.

wret drives a real browser (CloakBrowser, a stealth Chromium build from the
`cloakbrowser` npm package) through the Chrome DevTools Protocol:

1. **capture**: explores the site the way a user would (following links,
   clicking buttons, tabs and menus), records every request and response
   (HTML, JS, CSS, fonts, images, XHR/fetch API calls), and builds a graph
   of the UI states it reached and the actions between them.
2. **browse**: opens the replica in a browser window. Every request is answered
   from the archive and nothing reaches the network. URLs stay the originals,
   so single-page apps, client-side routing and absolute API URLs work unchanged.
3. **verify**: property-based testing with [proptest](https://proptest-rs.github.io/proptest/).
   It generates random walks through the recorded state graph, replays each
   walk against the archive, and checks that every step lands on the recorded
   state (same URL, same page content) with every document, script, stylesheet,
   API call and WebSocket or event stream answered. A failure shrinks to the shortest walk that reproduces it.
4. **apis**: lists the API endpoints the site called. `--openapi spec.json` also
   writes an OpenAPI 3.1 spec inferred from that traffic: id-like path segments
   become path params, and JSON bodies become merged schemas with one example.
5. **serve**: runs the replica as an HTTP(S) proxy, so any browser, on this
   machine or another one, can open it.
6. **export** and **inspect**: hand the capture to an AI agent (or a person) as a
   folder of screens, frontend sources and API docs, or answer one question
   about it. **mcp** serves every command as an MCP tool, and the repo is a
   Claude Code plugin whose skill teaches an agent the whole loop.

The replica is **replay-only**: it serves what was recorded. A request that was
never seen during capture is reported as missing, not invented.

## Install

```
npx cloakbrowser install      # the browser, into ~/.cloakbrowser
cargo install --path .        # the wret binary
```

Any Chromium works with `--browser /path/to/chrome`, but sites with bot
detection need CloakBrowser.

## Usage

```
# Explore and record (headless; add --headed to watch)
wret capture https://app.example.com/ -o archive
wret capture https://app.example.com/ -o archive --export site   # also write the plain-file folder

# What did the site call?
wret apis archive
wret apis archive --openapi spec.json   # also as an OpenAPI 3.1 spec

# Offline replica in a browser window
wret browse archive

# Prove the replica behaves like the recording
wret verify archive --cases 32

# Hand it to an agent: screens, APIs, sources
wret export archive out
```

`verify` output:

```
coverage: 11/11 transitions, 4/4 states
held open (never finished during capture): GET https://app.example.com/api/poll
PASS: 32 walks replayed identically
```

or, for a broken replica:

```
FAIL: step 1 Click { selector: "#more", label: "Load more" }: page content differs from recorded state 2
minimal failing walk from the root:
  1. Click { selector: "#more", label: "Load more" }
```

### Machine-readable output and exit codes

Every command takes `--json`: it prints exactly one JSON document on stdout and
sends logs and progress to stderr. Errors print `{"error": "...", "code": N}`.

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | `verify` found a difference |
| 2 | usage or unexpected error |
| 3 | browser could not launch |
| 4 | archive missing, unreadable, or `format` newer than this wret |
| 5 | root URL unreachable or outside scope |

clap usage errors, `--help` and `--version` exit 2 without JSON.

### For AI agents: `wret export` and `wret inspect`

```
wret export archive out          # out: missing, empty, or a previous export (replaced)
```

writes a folder to explore with file tools:

```
out/
  INDEX.md, index.json       screens, APIs, assets, sources, gaps; start here
  screens/<id>-<slug>/       screen.png, dom.html (after JS), text.md, screen.json (how to reach it, its actions and their requests)
  api/openapi.json           OpenAPI 3.1, `x-wret-screens` names the screens calling each operation
  api/flows.md               per user action: from screen → action → to screen: requests
  api/auth.md                auth headers and cookies, values as recorded
  api/examples/<op>/         request.json + response.json (bodies cut to --max-example-bytes, default 65536)
  assets/<host>_<port>/...   every recorded body by URL
  sources/<host>_<port>/...  original files from the site's source maps
```

The gaps section lists what capture could not do (skipped clicks, state limit,
slow or failed requests, excluded pages, missing source maps) and the flag that
fixes each, plus requests the site never answers (long-poll), which replay holds
open as expected. For a quick answer without exporting:

```
wret inspect screens archive
wret inspect apis archive
wret inspect gaps archive
wret inspect body archive https://app.example.com/api/items --max-bytes 32768
```

Capture also stores which action made which requests, and fetches the source
maps that scripts and stylesheets reference (`--no-sourcemaps` to skip,
`--sourcemaps-all` to include third-party ones).

Archives and exports hold headers, cookies and tokens exactly as recorded, with
no redaction. Keep them local and out of commits.

### MCP server and Claude Code plugin

`wret mcp` serves `capture`, `verify`, `export`, `inspect_screens`,
`inspect_apis`, `inspect_gaps`, `read_body`, `serve_start` and `serve_stop` over
stdio. Each tool returns the same JSON as the CLI's `--json`; an error's text
starts with its class (`BrowserLaunch`, `Archive`, `RootUnreachable`, `Error`).
`capture` sends a progress notification per new state when the call carries a
progress token. MCP `capture` and `verify` use CloakBrowser (no `--browser`).

This repository is also a Claude Code plugin: `.claude-plugin/plugin.json`, the
`wret` skill (`skills/wret/`) and `.mcp.json` (runs `wret mcp`). The plugin ships
no binary; install wret and CloakBrowser first (see Install), then load it:

```
claude --plugin-dir /path/to/wret
```

Ask the agent to capture a site, document its API or rebuild its frontend.

### Any browser: `wret serve`

```
wret serve archive --port 8899 [--bind 0.0.0.0]
```

`serve` is an HTTP forward proxy that answers every request from the archive,
with the same matching rules as `browse`. HTTPS is intercepted with certificates
signed by a CA that is created on the first run and stored in the archive
(`ca.pem`, `ca.key.pem`). At startup it prints a ready-to-paste Chromium command line:

```
chromium --user-data-dir=$(mktemp -d) --proxy-server=http://127.0.0.1:8899 \
  --proxy-bypass-list='<-loopback>' --ignore-certificate-errors-spki-list=<CA SPKI hash> https://app.example.com/
```

For other browsers, set the HTTP and HTTPS proxy to the printed address and trust
`ca.pem` as a certificate authority. Each request is logged. A request that was not
recorded gets `404` with header `x-wret: not-recorded` and a `MISS` line in the log.
Keep `ca.key.pem` private: a browser that trusts `ca.pem` accepts any certificate it signs.

### Logged-in sites

```
wret capture https://app.example.com/ --headed --profile-dir ./profile   # log in, then let it explore
```

Capture opens the start page and waits: log in in the browser window, then press Enter in the
terminal to start exploring. The wait happens only when `--headed` and `--profile-dir` are both
set and stdin is a terminal; scripts, CI and agents start exploring at once.

The profile keeps cookies between runs. Pass the same `--profile-dir` to later runs.

### Capture options

| Flag | Default | Meaning |
|---|---|---|
| `-n, --include <regex>` | | only explore pages matching |
| `-x, --exclude <regex>` | | never explore pages matching |
| `--no-default-excludes` | | also explore login/logout/signup/wp-admin/MediaWiki `Special:` pages |
| `--max-states` | 50 | stop after this many distinct UI states |
| `-d, --depth` | 5 | maximum actions from the start page |
| `--max-actions` | 30 | actions tried per state |
| `--delay` | 250 | ms between actions |
| `--click-everything` | off | also click delete/logout/pay/submit/... labels and submit POST forms |
| `--fill NAME=VALUE` | | type VALUE into form fields named NAME (repeatable); other fields get a sample value |
| `--quiet-ms` / `--settle-max-ms` | 500 / 10000 | when a page counts as settled after an action |
| `-p, --proxy`, `-a, --user-agent`, `-H, --header` | | network identity |

## How it works

- **Exploration.** Each UI state is identified by its URL plus a fingerprint of
  its title and visible text, with numbers masked so clocks and counters don't
  split states. From each state the explorer clicks interactive elements and
  follows same-origin links. Each link target is clicked once as a real user
  would (so client-side routers such as Next.js `<Link>` fetch their data) and
  is then reused through a navigation cache. Forms (search, filters) are filled
  and submitted: each visible text field gets a fixed sample for its type
  (`test`, `user@example.com`, `1`, `2024-01-01`, ...) or the `--fill` value for
  its name, a `<select>` its first other option, then the form is submitted
  (`requestSubmit`); a field outside any form gets an Enter key press. Verify
  types the same values. Forms with a password field are never filled, and
  POST forms or forms whose button reads submit/send/pay/... only with
  `--click-everything`. After every action the page is
  scrolled to the bottom and back, so lazy images and content that loads on
  scroll are recorded. If the start page redirects to another origin
  (`www.` → apex), exploration follows it.
- **Clean state.** Every navigation opens the URL as a fresh tab would: cookies
  and storage (localStorage, sessionStorage, IndexedDB, ...) are cleared first, in capture and in
  verify, so one walk cannot leak state into the next. With `--profile-dir` capture
  keeps the profile (your login) untouched.
- **Settling.** After an action the page counts as settled once the network is
  idle. An XHR, fetch or media request still open when the wait times out
  (long-poll, streaming) is remembered and ignored afterwards, stored in the
  capture report, and held open in replay like the live site; WebSocket and
  EventSource never count. Pages, scripts, styles, images and fonts still loading
  at the timeout come from a slow server: capture names them and moves on, so
  raise `--settle-max-ms` for heavy sites.
- **Same randomness, same clock.** Each page starts with a fixed random seed
  (`Math.random`, `crypto.getRandomValues`, `crypto.randomUUID`) and a clock set
  to when the capture started, in capture and in verify. Ids and cache busters a
  page builds in the browser then match what was recorded. `wret serve` injects the
  same script into replayed HTML (and removes its Content-Security-Policy, header
  and meta tag, which only affects the local replica), so such URLs hit there too.
- **Recording.** Responses are captured at the browser's network layer
  (`Fetch` domain, response stage), so content that JavaScript requests at runtime
  is captured too. The cache and service workers are disabled, and cross-site
  iframes run in the page's process so their requests are captured as well.
  The archive is saved after every new state and on Ctrl+C.
- **Replay.** Requests match on method, URL (fragment dropped, query sorted),
  representation variant and request body. When only the body differs
  (timestamps, nonces) the first recording is served and counted. `Range`
  requests (video, audio, resumable downloads) are cut out of any recording that
  holds the requested bytes. A reply that cannot be built fails the request
  instead of leaving the page waiting.
- **WebSockets and server-sent events.** Capture records every WebSocket message
  (both directions) and every EventSource event from the browser's `Network`
  events into the archive's `streams`. In verify and `wret serve` the page's
  `WebSocket` and `EventSource` are replaced, before any page script, by stand-ins
  that play the recording back: a server message arrives once the page has sent
  as many messages as it had before that message live, then the connection stays
  open. The n-th connection a page opens to a URL gets the n-th recording of it.
  In verify a connection to an unrecorded URL fails and counts as a missing
  request; in `serve` it goes to the proxy, which logs it as `MISS`.
- **Verification.** First every recorded transition is walked once (shortest
  path from the start page), then proptest adds random walks. A failure reports
  the walk up to the step that failed.
- **Next.js App Router.** RSC payloads are told apart from the page HTML by the
  `RSC` / `Next-Router-Prefetch` headers. The `_rsc` query value stays part of
  the key because it is a hash of the router headers and names the exact payload.

## Limitations

- Replay-only: actions that were never explored, or server state that changes
  (a cart after adding an item), work only as far as the recording goes.
- WebSocket replay matches the page's messages by count, not content: a server
  message comes after the page has sent as many messages as it had live, whatever
  they say. Messages arrive at once, not at their recorded pace.
- WebSocket and server-sent event recording is limited to the main tab.
- Capture skips checkboxes, radio buttons, and file inputs.
- Destructive-looking clicks and POST forms are skipped unless `--click-everything` is set;
  forms with a password field are never filled (log in with `--headed --profile-dir`).
  Capture only sites you are allowed to copy.
