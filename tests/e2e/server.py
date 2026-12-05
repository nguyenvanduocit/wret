"""Fixture server for the wret end-to-end test.

Static files with HTTP Range support, plus /poll: a slow request (3s, inside
the settle window, so capture records it), /hang: a request that stays open
(long-poll; only hang.html asks for it), and /r/<id>.json: any id answers `{}`
(the page rand.html builds the id with crypto.randomUUID). HTML documents carry
`Content-Security-Policy: connect-src 'self'`, and /csp.js names its source map
on the other fixture server (PORT+1) in a `SourceMap` header: the page itself
cannot fetch that map, so capture has to load it outside the page.
Usage: python3 server.py <dir> <port>
"""
import os
import re
import sys
import time
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer


class Handler(SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path.split("?")[0] == "/hang":
            time.sleep(60)
            self._send(200, b"{}", "application/json")
            return
        if self.path.startswith("/poll"):
            time.sleep(3)
            self._send(200, b"{}", "application/json")
            return
        if re.fullmatch(r"/r/[^/?]+\.json(\?.*)?", self.path):
            self._send(200, b"{}", "application/json")
            return
        rng = self.headers.get("Range")
        path = self.translate_path(self.path)
        if rng and os.path.isfile(path):
            data = open(path, "rb").read()
            m = re.fullmatch(r"bytes=(\d+)-(\d*)", rng)
            start = int(m.group(1))
            end = int(m.group(2)) if m.group(2) else len(data) - 1
            self.send_response(206)
            self.send_header("Content-Type", self.guess_type(path))
            self.send_header("Content-Range", f"bytes {start}-{end}/{len(data)}")
            self.send_header("Content-Length", str(end - start + 1))
            self.end_headers()
            self.wfile.write(data[start : end + 1])
            return
        super().do_GET()

    def end_headers(self):
        path = self.path.split("?")[0]
        if path == "/" or path.endswith(".html"):
            self.send_header("Content-Security-Policy", "connect-src 'self'")
        if path == "/csp.js":
            other = self.server.server_address[1] + 1
            self.send_header("SourceMap", f"http://localhost:{other}/csp.js.map")
        super().end_headers()

    def _send(self, code, body, ctype):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if __name__ == "__main__":
    directory, port = sys.argv[1], int(sys.argv[2])
    os.chdir(directory)
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
