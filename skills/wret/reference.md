# wret reference

Shapes below are real output of the commands on a small test site.

## Export layout (`wret export ARCHIVE OUT`)

```
OUT/
  .wret-export             marker: OUT is an export and may be replaced
  INDEX.md                 entry point: site, counts, screen table, API table, gaps, how to read this folder
  index.json               same content as INDEX.md, machine-readable (plus every asset and its alternates)
  screens/
    <id>-<slug>/           one per UI state, slug from the title
      screen.png           screenshot (if captured)
      dom.html             DOM after JS
      text.md              visible text
      screen.json          {id, url, title, reached_by: [actions from the root], actions: [{action, to, requests: [...]}]}
  api/
    openapi.json           OpenAPI 3.1 of recorded XHR/fetch traffic; `x-wret-screens` on each operation
    flows.md               per action: "screen 3 → click 'Add to cart' → screen 4: POST /api/cart (200), GET /api/cart (200)"
    auth.md                auth headers, cookies, token values exactly as recorded, which endpoints use them
    examples/<operationId>/ request.json + response.json per operation (bodies cut to --max-example-bytes, default 65536)
  assets/
    <host>_<port>/<path>   every recorded body by URL; a query string → `name~<8 hex>.ext`; a directory URL → `index.html`
  sources/
    <host>_<port>/<path>   original files from `sourcesContent` of every recorded or inline source map
```

When one URL has several bodies (POST variants, changed responses), the first
whole success body is the file in `assets/`; the others are listed under that
asset's `alternates` in `index.json`.

## JSON shapes

Errors from any command with `--json`:

```json
{"code":4,"error":"archive missing, unreadable or newer: nope is not a wret archive (no archive.json)"}
```

### capture: `Summary`

With `--export <DIR>` the document also has `"export": "<DIR>"`.

```json
{
  "states": 6,
  "edges": 14,
  "exchanges": 17,
  "report": {
    "skipped_dangerous": 0,
    "unreachable": 0,
    "hit_state_limit": false,
    "slow": [],
    "failed": [],
    "excluded": [],
    "sourcemaps_missing": [],
    "never_finished": []
  }
}
```

`slow`, `failed`, `excluded`, `sourcemaps_missing`, `never_finished` are URL lists.
`never_finished` holds requests (URL without query, sorted) still open when a settle
timed out and of a kind that may stay open (long-poll, stream); replay holds them open. `excluded` holds
same-origin links left out by `--include`/`--exclude` or the default deny list;
links to other origins are never explored and not listed.

### verify: `Report`

```json
{
  "edges_total": 14,
  "edges_covered": 14,
  "states_total": 6,
  "states_covered": 6,
  "failure": null,
  "minor_misses": [],
  "held_open": [],
  "body_differs": 0
}
```

On a difference (exit 1):

```json
"failure": {
  "actions": [{"kind": "click", "selector": "#more", "label": "Load more"}],
  "reason": "step 1 ...: page content differs from recorded state 2"
},
"minor_misses": [{"method": "GET", "url": "https://...", "resource_type": "Image"}]
```

An action is `{"kind": "click", "selector", "label"}`, `{"kind": "navigate", "url"}`, or
`{"kind": "fill", "selector", "label", "fields": [{"selector", "name", "value"}]}` (set each
field, then submit the form at `selector`, or press Enter in it when it is a lone field).
Capture types `--fill NAME=VALUE` values (MCP `fill`) into fields of that name, else a
sample per type (`test`, `user@example.com`, `1`, ...); `flows.md` shows it as
`fill 'Find' (q=test)`. `skipped_dangerous` counts skipped clicks and POST forms.
`held_open` lists requests (`{method, url, resource_type}`, each once) replay held
open because the live site never answered them during capture (`never_finished`);
they are expected and never fail verify. The text output prints each as
`held open (never finished during capture): METHOD URL`.
A WebSocket or EventSource connection to a URL that was not recorded is a miss
with `resource_type` `WebSocket` or `EventSource`; like a missing document,
script, stylesheet, XHR or fetch it fails verify.
`body_differs` counts requests answered with the first recording because only
their request body differed (timestamps, nonces).

### export: `Index` (also `index.json`)

```json
{
  "root_url": "http://127.0.0.1:18450/",
  "format": 3,
  "screens": [
    {"id": 3, "dir": "3-second", "url": "http://127.0.0.1:18450/page2.html", "title": "Second", "has_screenshot": true}
  ],
  "apis": [
    {"method": "GET", "path": "/more.json", "statuses": [200], "calls": 1, "screens": [0]}
  ],
  "assets": [
    {
      "url": "http://127.0.0.1:18450/app.js",
      "file": "assets/127.0.0.1_18450/app.js",
      "resource_type": "Script",
      "status": 200,
      "body": "41611a22a8c3...",
      "alternates": [{"method": "GET", "status": 200, "resource_type": "Fetch", "variant": null, "body": "..."}]
    }
  ],
  "sources": [
    {"path": "sources/127.0.0.1_18450/app/src/app.ts", "map_url": "http://127.0.0.1:18450/app.js.map"}
  ],
  "gaps": [
    {"kind": "state_limit", "detail": "exploration stopped at the state limit; more states exist", "fix": "--max-states"}
  ]
}
```

`apis[].path` is templated (`/api/items/{id}`) as in `openapi.json`.
`apis[].screens` are the screens shown after the actions that made the call.
`apis[].calls` is how many times the endpoint was requested across all recorded
actions (an archive from an older wret: the number of recorded exchanges).

`wret inspect screens|apis|gaps ARCHIVE --json` (MCP `inspect_screens`,
`inspect_apis`, `inspect_gaps`) print the `screens`, `apis` and `gaps` arrays alone.

### inspect body: `Body` (MCP `read_body`)

```json
{"url":"http://127.0.0.1:18450/more.json","status":200,"content_type":"application/json","text":"{\"text\": \"loaded on scroll\"}\n","truncated":false,"binary_path":null}
{"url":"http://127.0.0.1:18450/bottom.png","status":200,"content_type":"image/png","text":null,"truncated":false,"binary_path":"assets/127.0.0.1_18450/bottom.png"}
```

Text is cut to `--max-bytes` (default 32768). A binary body has `text: null` and
`binary_path`, relative to a `wret export` folder.

### serve: `Listening` (MCP `serve_start`, `serve_stop`)

```json
{
  "listen": "127.0.0.1:8899",
  "ca_cert": "/path/to/archive/ca.pem",
  "ca_spki_sha256": "hfT1cAiWl0rZ4d7qKrY/SUvf2ykjthyz9YgshPQ3L24=",
  "chromium_args": [
    "--proxy-server=http://127.0.0.1:8899",
    "--proxy-bypass-list=<-loopback>",
    "--ignore-certificate-errors-spki-list=hfT1cAiWl0rZ4d7qKrY/SUvf2ykjthyz9YgshPQ3L24="
  ]
}
```

`wret serve` prints this once, then serves until Ctrl+C (request log on stderr).
MCP runs one proxy at a time.

### screen.json

```json
{
  "id": 3,
  "url": "http://127.0.0.1:18450/page2.html",
  "title": "Second",
  "reached_by": [{"kind": "click", "label": "Second page", "selector": "body > a:nth-of-type(1)"}],
  "actions": [
    {
      "action": {"kind": "click", "label": "Random id page", "selector": "body > a:nth-of-type(2)"},
      "to": 5,
      "requests": [
        {"method": "GET", "resource_type": "Document", "status": 200, "url": "http://127.0.0.1:18450/rand.html", "variant": null},
        {"method": "GET", "resource_type": "Xhr", "status": 200, "url": "http://127.0.0.1:18450/r/e5b2258e-....json", "variant": null}
      ]
    }
  ]
}
```

### api/examples/&lt;operationId&gt;/

`request.json`: `{method, url, headers: [[name, value], ...], body, body_bytes}`.
`response.json`: `{status, headers: [[name, value], ...], body, body_bytes}`.
A JSON body is parsed; a body cut to `--max-example-bytes` is text.

### archive.json `streams`

WebSocket and EventSource connections, in the order the pages opened them (equal
recordings once). The export does not copy them; read them from the archive.

```json
"streams": [
  {"kind": "WebSocket", "url": "ws://127.0.0.1:18450/ws", "frames": [
    {"sent": false, "data": "hello from ws"},
    {"sent": true, "data": "ping"},
    {"sent": false, "data": "echo:ping"}
  ]},
  {"kind": "EventSource", "url": "http://127.0.0.1:18450/events", "events": [
    {"event": "message", "id": "", "data": "first event"},
    {"event": "update", "id": "2", "data": "second event"}
  ]}
]
```

`sent` is true for messages the page sent. A binary frame has `"binary": true` and
base64 `data`.

## Recipes

### Rebuild the site

1. `INDEX.md` screen table: one row per UI state.
2. Per screen: `screen.png` for the look, `dom.html` for structure and class
   names, `text.md` for copy.
3. `api/flows.md` for what each user action does: which screen it leads to and
   which requests it makes, in order. `screen.json` has the same per screen.
4. Styles and images from `assets/<host>/...`; API data shapes from
   `api/openapi.json` and `api/examples/`.
5. To compare your rebuild with the original, drive the replica with `wret serve`.

### Recover the frontend code

1. `sources/` first: the original files (TypeScript, components) unpacked from
   source maps. `index.json` `sources` names each file's map.
2. `assets/` second: the shipped bundles, HTML and CSS when no source map exists.
3. A `sourcemap_missing` gap lists maps referenced but not found.

### Document the API

1. `api/openapi.json`: every recorded XHR/fetch operation with templated path,
   query params, request and response JSON schemas and one example each.
   `x-wret-screens` names the screens that call it.
2. `api/auth.md`: auth headers and the cookies the browser sent (live values) and which
   endpoints send them. Set-Cookie headers are not visible at capture, so it cannot say
   which response set a cookie.
3. `api/examples/<operationId>/`: one real request/response pair per operation.
4. `api/flows.md`: the order calls happen in for each user action.
5. Only recorded traffic is in the spec: operations the UI never called during
   capture are not there. Say so in the docs you write.
