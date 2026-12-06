"""Fixture server for the wret end-to-end test.

Static files with HTTP Range support, plus /poll: a long-poll request that
stays open (like chat or live-update endpoints), and /r/<id>.json: any id answers `{}`
(the page rand.html builds the id with crypto.randomUUID), /ws: a WebSocket that
greets, then echoes each message, and /events: an event stream that sends two
events and stays open. HTML documents carry
`Content-Security-Policy: connect-src 'self'`, and /csp.js names its source map
on the other fixture server (PORT+1) in a `SourceMap` header: the page itself
cannot fetch that map, so capture has to load it outside the page.
Usage: python3 server.py <dir> <port>
"""
import base64
import hashlib
import os
import re
import struct
import sys
import time
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer


class Handler(SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path == "/ws":
            self._websocket()
            return
        if self.path == "/events":
            self._events()
            return
        if self.path.startswith("/poll"):
            time.sleep(30)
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

    def _websocket(self):
        key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
        self.end_headers()
        self.close_connection = True
        self._ws_send("hello from ws")
        while (msg := self._ws_recv()) is not None:
            self._ws_send("echo:" + msg)

    def _ws_send(self, text):
        data = text.encode()
        head = bytes([0x81, len(data)]) if len(data) < 126 else bytes([0x81, 126]) + struct.pack("!H", len(data))
        self.wfile.write(head + data)
        self.wfile.flush()

    def _ws_recv(self):
        """Next text message from the client, None once it closes."""
        while True:
            head = self.rfile.read(2)
            if len(head) < 2:
                return None
            opcode, n = head[0] & 0x0F, head[1] & 0x7F
            if n == 126:
                n = struct.unpack("!H", self.rfile.read(2))[0]
            elif n == 127:
                n = struct.unpack("!Q", self.rfile.read(8))[0]
            mask = self.rfile.read(4)
            payload = bytes(b ^ mask[i % 4] for i, b in enumerate(self.rfile.read(n)))
            if opcode == 8:
                return None
            if opcode == 1:
                return payload.decode()

    def _events(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        self.close_connection = True
        try:
            self.wfile.write(b"data: first event\n\nevent: update\nid: 2\ndata: second event\n\n")
            self.wfile.flush()
            while True:
                time.sleep(1)
                self.wfile.write(b": keep-alive\n\n")
                self.wfile.flush()
        except OSError:
            pass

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
