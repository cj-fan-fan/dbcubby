#!/usr/bin/env python3 -I
"""A server on this computer that behaves like GitHub's releases, to test updating with
(1.18.0, scripts/update-test.sh serve). https only, on 127.0.0.1 only.

  <base>/releases/latest/download/<file>   302 → <base>/releases/download/v<newest>/<file>
  <base>/releases/download/v<v>/<file>     302 → /store/v<v>/<file>?token
  /store/…                                 the file

What is served is <dir>/site/v<version>/<file>. A word in <dir>/mode changes what happens to the
package from the next request on: cut, slow, 404, 500, http, endless, other (another byte).
Every request is written to <dir>/requests.log with all its headers.
"""
import http.server
import pathlib
import re
import ssl
import sys
import time

folder = pathlib.Path(sys.argv[1]).resolve()
port = int(sys.argv[2])
BASE = "/cj-fan-fan/dbcubby"
SITE = folder / "site"
PACKAGE = (".app.tar.gz", "-setup.exe")


def newest():
    versions = [p.name for p in SITE.iterdir() if re.fullmatch(r"v\d+\.\d+\.\d+", p.name)]
    return max(versions, key=lambda v: [int(x) for x in v[1:].split(".")], default=None)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def go(self, status, headers=(), body=b""):
        self.send_response_only(status)
        for k, v in headers:
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.close_connection = True

    def do_GET(self):
        with open(folder / "requests.log", "a", encoding="utf-8") as f:
            f.write(f"{self.requestline}\n{self.headers}\n")
        mode_file = folder / "mode"
        mode = mode_file.read_text().strip() if mode_file.exists() else ""
        path = self.path.split("?")[0]
        host = f"https://localhost:{port}"
        if m := re.fullmatch(re.escape(BASE) + r"/releases/latest/download/([\w.-]+)", path):
            v = newest()
            return self.go(302, [("Location", f"{host}{BASE}/releases/download/{v}/{m[1]}")]) if v else self.go(404)
        if m := re.fullmatch(re.escape(BASE) + r"/releases/download/(v[\d.]+)/([\w.-]+)", path):
            to = f"{'http' if mode == 'http' and m[2].endswith(PACKAGE) else 'https'}://localhost:{port}/store/{m[1]}/{m[2]}?sig=a%2Bb&se=2027"
            return self.go(302, [("Location", to)])
        m = re.fullmatch(r"/store/(v[\d.]+)/([\w.-]+)", path)
        file = SITE / m[1] / m[2] if m else None
        if not file or not file.is_file():
            return self.go(404)
        body = file.read_bytes()
        if not m[2].endswith(PACKAGE) or not mode:
            return self.go(200, [("Content-Type", "application/octet-stream")], body)
        if mode in ("404", "500"):
            return self.go(int(mode))
        if mode == "other":
            return self.go(200, [], body[:1000] + bytes([body[1000] ^ 1]) + body[1001:])
        self.send_response_only(200)
        if mode != "endless":
            self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        if mode == "cut":
            self.wfile.write(body[: len(body) // 2])
        elif mode == "slow":
            for i in range(0, len(body), len(body) // 40 + 1):
                self.wfile.write(body[i : i + len(body) // 40 + 1])
                time.sleep(0.25)
        elif mode == "endless":
            try:
                while True:
                    self.wfile.write(body)
            except OSError:
                pass


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True


tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
tls.load_cert_chain(folder / "leaf.pem", folder / "leaf.key")
server = Server(("127.0.0.1", port), Handler)
server.socket = tls.wrap_socket(server.socket, server_side=True, do_handshake_on_connect=False)
print(f"https://localhost:{port}{BASE}  ← {SITE}", flush=True)
server.serve_forever()
