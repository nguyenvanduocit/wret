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
   state (same URL, same page content) with every document, script, stylesheet
   and API call answered. A failure shrinks to the shortest walk that reproduces it.
4. **apis**: lists the API endpoints the site called. `--openapi spec.json` also
   writes an OpenAPI 3.1 spec inferred from that traffic: id-like path segments
   become path params, and JSON bodies become merged schemas with one example.
5. **serve**: runs the replica as an HTTP(S) proxy, so any browser, on this
   machine or another one, can open it.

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

# What did the site call?
wret apis archive
wret apis archive --openapi spec.json   # also as an OpenAPI 3.1 spec

# Offline replica in a browser window
wret browse archive

# Prove the replica behaves like the recording
wret verify archive --cases 32
```

`verify` output:

```
coverage: 11/11 transitions, 4/4 states
PASS: 32 walks replayed identically
```

or, for a broken replica:

```
FAIL: step 1 Click { selector: "#more", label: "Load more" }: page content differs from recorded state 2
minimal failing walk from the root:
  1. Click { selector: "#more", label: "Load more" }
```

Exit codes: `0` pass, `1` verification failed, `2` error.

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
| `--click-everything` | off | also click delete/logout/pay/submit/... labels |
| `--quiet-ms` / `--settle-max-ms` | 500 / 10000 | when a page counts as settled after an action |
| `-p, --proxy`, `-a, --user-agent`, `-H, --header` | | network identity |

## How it works

- **Exploration.** Each UI state is identified by its URL plus a fingerprint of
  its title and visible text, with numbers masked so clocks and counters don't
  split states. From each state the explorer clicks interactive elements and
  follows same-origin links. Each link target is clicked once as a real user
  would (so client-side routers such as Next.js `<Link>` fetch their data) and
  is then reused through a navigation cache. After every action the page is
  scrolled to the bottom and back, so lazy images and content that loads on
  scroll are recorded. If the start page redirects to another origin
  (`www.` → apex), exploration follows it.
- **Clean state.** Every navigation opens the URL as a fresh tab would: cookies
  and storage (localStorage, IndexedDB, ...) are cleared first, in capture and in
  verify, so one walk cannot leak state into the next. With `--profile-dir` capture
  keeps the profile (your login) untouched.
- **Settling.** After an action the page counts as settled once the network is
  idle. An XHR, fetch or media request still open when the wait times out
  (long-poll, streaming) is remembered and ignored afterwards; WebSocket and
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
- **Verification.** First every recorded transition is walked once (shortest
  path from the start page), then proptest adds random walks. A failure reports
  the walk up to the step that failed.
- **Next.js App Router.** RSC payloads are told apart from the page HTML by the
  `RSC` / `Next-Router-Prefetch` headers. The `_rsc` query value stays part of
  the key because it is a hash of the router headers and names the exact payload.

## Limitations

- Replay-only: actions that were never explored, or server state that changes
  (a cart after adding an item), work only as far as the recording goes.
- WebSockets and server-sent event streams are not recorded.
- Requests from popups and new tabs are not intercepted, and forms are not filled in.
- Destructive-looking clicks are skipped unless `--click-everything` is set.
  Capture only sites you are allowed to copy.
