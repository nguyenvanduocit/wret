#!/usr/bin/env bash
# End-to-end test on the real surface: capture the fixture site in a browser,
# stop the site, then verify the offline replica. Then break the archive and
# check that verify notices.
#
# Env: WRET (binary, default target/release/wret), WRET_BROWSER_ARGS (extra
# browser flags, e.g. "--browser /usr/bin/google-chrome --no-sandbox"),
# PORT (default 18450; PORT+1 serves the cross-site iframe).
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
wret="${WRET:-$here/../../target/release/wret}"
port="${PORT:-18450}"
read -r -a browser_args <<< "${WRET_BROWSER_ARGS:-}"
work="$(mktemp -d)"
pids=()

cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  rm -rf "$work"
}
trap cleanup EXIT

stop_servers() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  pids=()
}

fail() { echo "FAIL: $*" >&2; exit 1; }

python3 "$here/server.py" "$here/site" "$port" & pids+=($!)
python3 "$here/server.py" "$here/site" "$((port + 1))" & pids+=($!)
for _ in $(seq 50); do curl -sf "http://127.0.0.1:$port/" >/dev/null && break; sleep 0.1; done

echo "== capture"
"$wret" capture "http://127.0.0.1:$port/" -o "$work/archive" "${browser_args[@]}" 2> "$work/capture.log" \
  || { cat "$work/capture.log" >&2; fail "capture failed"; }
cat "$work/capture.log" >&2

echo "== archive contents"
python3 - "$work/archive/archive.json" <<'EOF'
import json, sys
urls = {x["url"].split("/", 3)[3].split("?")[0] for x in json.load(open(sys.argv[1]))["exchanges"]}
need = {"bottom.png": "lazy image below the fold", "more.json": "content loaded on scroll",
        "frame.js": "cross-site iframe subresource", "data.txt": "range request",
        "app.js.map": "source map (in-page fetch)", "csp.js.map": "source map the CSP blocks",
        "popup.html": "popup document (window.open)", "popup.json": "request made by the popup"}
rand = [u for u in urls if u.startswith("r/") and u.endswith(".json")]
if not rand:
    sys.exit("missing from archive: /r/<uuid>.json (rand.html did not run)")
missing = [f"{k} ({v})" for k, v in need.items() if k not in urls]
if missing:
    sys.exit("missing from archive: " + ", ".join(missing))
print("all expected resources recorded")
EOF

echo "== WebSocket and server-sent event streams recorded"
python3 - "$work/archive/archive.json" "$port" <<'EOF12'
import json, sys
port = sys.argv[2]
streams = json.load(open(sys.argv[1]))["streams"]
ws = [s for s in streams if s["kind"] == "WebSocket" and s["url"] == f"ws://127.0.0.1:{port}/ws"]
want = [{"sent": False, "data": "hello from ws"}, {"sent": True, "data": "ping"}, {"sent": False, "data": "echo:ping"}]
if not ws or sorted(map(json.dumps, ws[0]["frames"])) != sorted(map(json.dumps, want)) or ws[0]["frames"][-1] != want[-1]:
    sys.exit(f"WebSocket /ws not recorded as {want}: {streams}")
sse = [s for s in streams if s["kind"] == "EventSource" and s["url"] == f"http://127.0.0.1:{port}/events"]
events = [(e["event"], e["data"]) for e in sse[0]["events"]] if sse else None
if events != [("message", "first event"), ("update", "second event")]:
    sys.exit(f"EventSource /events not recorded with its two events: {streams}")
print(f"streams: /ws with {len(ws[0]['frames'])} frames, /events with {len(events)} events")
EOF12

echo "== a request that never finishes is reported"
grep -q "never finishes loading, ignored from now on: http://127.0.0.1:$port/poll" "$work/capture.log" \
  || fail "capture did not log the never-finishing /poll request"
python3 - "$work/archive/archive.json" "http://127.0.0.1:$port/poll" <<'EOF10'
import json, sys
never = json.load(open(sys.argv[1]))["report"]["never_finished"]
if sys.argv[2] not in never:
    sys.exit(f"{sys.argv[2]} not in report.never_finished: {never}")
print(f"report.never_finished: {never}")
EOF10
"$wret" inspect gaps "$work/archive" --json > "$work/gaps.json"
python3 - "$work/gaps.json" "http://127.0.0.1:$port/poll" <<'EOF11'
import json, sys
gaps = json.load(open(sys.argv[1]))
want = {"kind": "never_finished", "detail": sys.argv[2], "fix": "expected: replay holds it open like the live site"}
if want not in gaps:
    sys.exit(f"no never_finished gap for /poll: {gaps}")
print("inspect gaps: never_finished gap for /poll")
EOF11

echo "== excluded lists only same-origin links the flags can bring in"
python3 - "$work/archive/archive.json" <<'EOF'
import json, sys
excluded = json.load(open(sys.argv[1]))["report"]["excluded"]
if not any(u.endswith("/login") for u in excluded):
    sys.exit(f"/login (default deny list) not in excluded: {excluded}")
if any("example.invalid" in u for u in excluded):
    sys.exit(f"off-origin link listed as excluded: {excluded}")
print("excluded holds /login, not the off-origin link")
EOF

echo "== calls recorded"
python3 - "$work/archive/graph.json" <<'EOF'
import json, sys
calls = json.load(open(sys.argv[1]))["calls"]
def has(path, pred):
    return any(pred(c) and any(r["url"].endswith(path) for r in c["requests"]) for c in calls)
if not has("/app.js", lambda c: c["from"] is None):
    sys.exit("no root call (from: null) requested /app.js")
if not has("/more.json", lambda c: True):
    sys.exit("no call requested /more.json")
print("calls carry the requests each action triggered")
EOF

echo "== forms filled"
python3 - "$work/archive" <<'EOF12'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
graph = json.load(open(root / "graph.json"))
fills = [e for e in graph["edges"] if e["action"]["kind"] == "fill"]
form = [e for e in fills if any(f["name"] == "q" and f["value"] == "test" for f in e["action"]["fields"])]
lone = [e for e in fills if any(f["name"] == "filter" for f in e["action"]["fields"])]
if not form or not lone:
    sys.exit(f"want fill edges for the search form and the lone filter field, got {fills}")
texts = [(root / "bodies" / s["text"]).read_text() for s in graph["states"] if s.get("text")]
for want in ("3 search results for test", "tag filter applied: test"):
    if not any(want in t for t in texts):
        sys.exit(f"no state shows {want!r}")
urls = {x["url"].split("/", 3)[3] for x in json.load(open(root / "archive.json"))["exchanges"]}
for need in ("search.html?q=test", "results.json", "filtered.json"):
    if need not in urls:
        sys.exit(f"missing from archive: {need}")
print(f"{len(fills)} fill edges; the search form and the Enter-submitted filter reached their results")
EOF12

echo "== state snapshots"
python3 - "$work/archive" <<'EOF2'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
states = json.load(open(root / "graph.json"))["states"]
for s in states:
    for k in ("dom", "text", "screenshot"):
        if not s.get(k):
            sys.exit(f"state {s['id']} has no {k}")
    if not (root / "bodies" / s["screenshot"]).read_bytes().startswith(b"\x89PNG"):
        sys.exit(f"state {s['id']} screenshot is not a PNG")
print(f"{len(states)} states carry dom, text and a PNG screenshot")
signed = [
    s["id"] for s in states
    if "Signed in as demo" in (root / "bodies" / s["text"]).read_text(encoding="utf-8")
]
if not signed:
    sys.exit("no state shows the popup's answer (Signed in as demo)")
print(f"state {signed[0]} shows what the popup reported to its opener")
EOF2

echo "== export"
"$wret" export "$work/archive" "$work/out"
[ -f "$work/out/INDEX.md" ] || fail "export wrote no INDEX.md"
compgen -G "$work/out/screens/0-*/screen.png" >/dev/null || fail "export wrote no screen 0 screenshot"
grep -q '/more.json' "$work/out/api/flows.md" || fail "flows.md does not mention /more.json"
cmp -s "$work/out/assets/127.0.0.1_$port/app.js" "$here/site/app.js" || fail "exported app.js differs from the served file"
echo "export folder has the index, screens, flows and assets"
python3 - "$work/out/api/openapi.json" <<'EOF8'
import json, sys
paths = json.load(open(sys.argv[1]))["paths"]
ops = [f"{m.upper()} {p}" for p, item in paths.items() for m, op in item.items()
       if isinstance(op, dict) and op.get("x-wret-screens")]
if not ops:
    sys.exit("no operation in openapi.json carries x-wret-screens")
print(f"openapi.json: x-wret-screens on {', '.join(ops)}")
EOF8

echo "== source maps"
src="$work/out/sources/127.0.0.1_$port/app/src/app.ts"
[ -f "$src" ] || fail "export wrote no original source $src"
grep -q 'original app source' "$src" || fail "$src lacks the original source"
grep -q 'app.js.map' "$work/out/api/openapi.json" && fail "the source map fetch is listed as an API"
csp_src="$work/out/sources/127.0.0.1_$port/app/src/csp.ts"
grep -q 'original csp source' "$csp_src" 2>/dev/null || fail "$csp_src lacks the CSP-blocked map's source"
grep -q "source map recorded (loadNetworkResource, 200): http://localhost:$((port + 1))/csp.js.map" "$work/capture.log" \
  || fail "csp.js.map was not recorded through loadNetworkResource"
echo "original sources unpacked from app.js.map (in-page) and csp.js.map (CSP-blocked, loadNetworkResource); the map is not an API"

echo "== mcp"
rpc() { printf '{"jsonrpc":"2.0","id":%s,"method":"tools/call","params":{"name":"%s","arguments":%s}}\n' "$1" "$2" "$3"; }
{
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"0"}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  rpc 2 inspect_screens "{\"archive\":\"$work/archive\"}"
  rpc 3 serve_stop '{}'
  rpc 4 inspect_screens "{\"archive\":\"$work/nonexistent\"}"
} | "$wret" mcp > "$work/mcp.out" 2> "$work/mcp.err" || { cat "$work/mcp.err" >&2; fail "wret mcp failed"; }
"$wret" inspect screens "$work/archive" --json > "$work/screens.json"
python3 - "$work/mcp.out" "$work/screens.json" <<'EOF7'
import json, sys
replies = {}
for line in open(sys.argv[1]).read().splitlines():
    msg = json.loads(line)  # stdout carries nothing but JSON-RPC
    if "id" in msg:
        replies[msg["id"]] = msg
if set(replies) != {1, 2, 3, 4}:
    sys.exit(f"mcp replied to {sorted(replies)}, want 1-4: {replies}")
if replies[1]["result"]["serverInfo"]["name"] != "wret":
    sys.exit(f"initialize: {replies[1]}")
screens = replies[2]["result"]
if screens.get("isError") or json.loads(screens["content"][0]["text"]) != json.load(open(sys.argv[2])):
    sys.exit(f"inspect_screens differs from `inspect screens --json`: {screens}")
def error_text(r):
    res = r["result"]
    return res["content"][0]["text"] if res.get("isError") else None
if not (error_text(replies[3]) or "").startswith("Error: no proxy is running"):
    sys.exit(f"serve_stop with no proxy should be a tool error: {replies[3]}")
if not (error_text(replies[4]) or "").startswith("Archive: "):
    sys.exit(f"inspect_screens on a missing archive should be an Archive tool error: {replies[4]}")
print(f"mcp: inspect_screens returns the {len(json.load(open(sys.argv[2])))} screens of `inspect screens --json`; errors name their class")
EOF7

echo "== serve injects the determinism script"
"$wret" serve "$work/archive" --port "$((port + 2))" --json > "$work/serve-inject.out" 2>/dev/null & inject_pid=$!
pids+=($inject_pid)
for _ in $(seq 50); do [ -s "$work/serve-inject.out" ] && break; sleep 0.1; done
curl -s --noproxy "" -D "$work/root.headers" -o "$work/root.html" -x "http://127.0.0.1:$((port + 2))" \
  -H 'Accept: text/html' "http://127.0.0.1:$port/"
kill "$inject_pid" 2>/dev/null || true
grep -q 'CLOCK_MS' "$work/root.html" || fail "serve did not inject the determinism script into the root HTML"
grep -q '"hello from ws"' "$work/root.html" || fail "serve did not inject the stream replay script into the root HTML"
grep -qi '^content-security-policy' "$work/root.headers" && fail "serve kept the Content-Security-Policy header on replayed HTML"
echo "serve: root HTML carries the determinism script and no CSP header"

echo "== serve --json"
"$wret" serve "$work/archive" --port "$((port + 2))" --json > "$work/serve.out" 2> "$work/serve.err" & serve_pid=$!
pids+=($serve_pid)
for _ in $(seq 50); do [ -s "$work/serve.out" ] && break; sleep 0.1; done
[ -s "$work/serve.out" ] || fail "serve --json printed nothing"
curl -s --noproxy "" -o /dev/null -x "http://127.0.0.1:$((port + 2))" "http://127.0.0.1:$port/"
sleep 0.3
kill "$serve_pid" 2>/dev/null || true
grep -q "GET http://127.0.0.1:$port/" "$work/serve.err" || fail "serve --json did not log the proxied request on stderr"
python3 - "$work/serve.out" <<'EOF6'
import json, sys
lines = open(sys.argv[1]).read().splitlines()
if len(lines) != 1:
    sys.exit(f"serve --json stdout has {len(lines)} lines: {lines}")
d = json.loads(lines[0])
if not d["listen"] or not d["chromium_args"]:
    sys.exit(f"unexpected listening document: {d}")
print("serve --json: stdout is exactly one JSON document")
EOF6

echo "== the seeded uuid is the same in a second capture"
"$wret" capture "http://127.0.0.1:$port/rand.html" -o "$work/rand-archive" --depth 0 "${browser_args[@]}" 2> "$work/rand.log" \
  || { cat "$work/rand.log" >&2; fail "capture of rand.html failed"; }
python3 - "$work/archive/archive.json" "$work/rand-archive/archive.json" <<'EOF9'
import json, sys
def rand(path):
    return {x["url"] for x in json.load(open(path))["exchanges"] if "/r/" in x["url"]}
first, second = rand(sys.argv[1]), rand(sys.argv[2])
if len(second) != 1 or not second <= first:
    sys.exit(f"second capture requested {second}, first recorded {first}")
print(f"both captures requested {next(iter(second)).rsplit('/', 1)[1]}")
EOF9

stop_servers
curl -sf "http://127.0.0.1:$port/" >/dev/null && fail "fixture server still up"

echo "== verify (site offline)"
"$wret" verify "$work/archive" --cases 12 "${browser_args[@]}" | tee "$work/verify.txt" || fail "verify should pass"
grep -q "held open (never finished during capture): GET http://127.0.0.1:$port/poll" "$work/verify.txt" \
  || fail "verify did not print /poll as held open"

echo "== verify --json (site offline)"
"$wret" verify "$work/archive" --cases 4 --json "${browser_args[@]}" > "$work/verify.json" 2>/dev/null \
  || fail "verify --json should exit 0 on a good archive"
python3 - "$work/verify.json" "http://127.0.0.1:$port/poll" <<'EOF3'
import json, sys
r = json.load(open(sys.argv[1]))
if r["failure"] is not None:
    sys.exit(f"verify --json reported a failure: {r['failure']}")
if not any(m["url"].split("?")[0] == sys.argv[2] for m in r["held_open"]):
    sys.exit(f"{sys.argv[2]} not in verify --json held_open: {r['held_open']}")
print("verify --json: one document, failure is null, /poll held open")
EOF3
code=0
"$wret" inspect screens "$work/nonexistent" --json > "$work/err.json" || code=$?
[ "$code" = 4 ] || fail "inspect on a missing archive should exit 4, got $code"
python3 - "$work/err.json" <<'EOF4'
import json, sys
e = json.load(open(sys.argv[1]))
if e["code"] != 4 or not e["error"]:
    sys.exit(f"unexpected error document: {e}")
print("missing archive: exit 4 and an error document")
EOF4

echo "== verify a replica whose WebSocket answers differently"
cp -R "$work/archive" "$work/ws-archive"
python3 - "$work/ws-archive/archive.json" <<'EOF13'
import json, sys
archive = json.load(open(sys.argv[1]))
for s in archive["streams"]:
    for f in s.get("frames", []):
        if f["data"] == "echo:ping":
            f["data"] = "echo:tampered"
json.dump(archive, open(sys.argv[1], "w"))
EOF13
code=0
"$wret" verify "$work/ws-archive" --cases 2 "${browser_args[@]}" > "$work/verify-ws.txt" 2>&1 || code=$?
[ "$code" = 1 ] || fail "verify should exit 1 when the recorded WebSocket reply changes, got $code"
grep -q "content differs" "$work/verify-ws.txt" \
  || fail "verify should fail on page content when the WebSocket reply changes: $(tail -5 "$work/verify-ws.txt")"
echo "verify fails when the replayed WebSocket reply differs from the recording"

echo "== verify a broken replica"
python3 - "$work/archive" <<'EOF'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
archive = json.loads((root / "archive.json").read_text())
body = b'{"text": "tampered"}'
digest = hashlib.sha256(body).hexdigest()
(root / "bodies" / digest).write_bytes(body)
for x in archive["exchanges"]:
    if x["url"].endswith("/more.json"):
        x["body"] = digest
(root / "archive.json").write_text(json.dumps(archive))
EOF
if "$wret" verify "$work/archive" --cases 4 "${browser_args[@]}"; then
  fail "verify should fail on a tampered archive"
fi
code=0
"$wret" verify "$work/archive" --cases 4 --json "${browser_args[@]}" > "$work/verify-bad.json" 2>/dev/null || code=$?
[ "$code" = 1 ] || fail "verify --json on a tampered archive should exit 1, got $code"
python3 - "$work/verify-bad.json" <<'EOF5'
import json, sys
r = json.load(open(sys.argv[1]))
if not (r["failure"] and r["failure"]["reason"]):
    sys.exit(f"tampered archive: no failure reason in {r}")
print("verify --json on a tampered archive: exit 1 with a reason")
EOF5
echo "PASS: e2e"
