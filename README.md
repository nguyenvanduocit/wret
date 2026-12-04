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
  is then reused through a navigation cache.
- **Recording.** Responses are captured at the browser's network layer
  (`Fetch` domain, response stage), so content that JavaScript requests at runtime
  is captured too. The cache and service workers are disabled during capture.
- **Replay.** Requests match on method, URL (fragment dropped, query sorted),
  representation variant and request body. When only the body differs
  (timestamps, nonces) the first recording is served and counted.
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
