"""The HTTPS side of run.py's network: desk.test is the NeoDesk server's API,
releases.test the fake releases. GitHub's names lead here too, and every
request for them is written down as a failure of the test build."""

import http.client
import http.server
import json
import ssl
import sys
import time
from pathlib import Path

RELEASES, LOG, API = Path("/releases"), open("/log/front.log", "a", buffering=1), sys.argv[1]


class Front(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def answer(self):
        host = (self.headers.get("Host") or "").split(":")[0]
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        headers = {}
        if host == "desk.test":
            try:
                conn = http.client.HTTPConnection(API, 21121, timeout=20)
                sent = {k: v for k, v in self.headers.items() if k.lower() not in ("connection", "accept-encoding")}
                sent |= {"X-Forwarded-Proto": "https", "X-Forwarded-For": self.client_address[0], "X-Forwarded-Host": host}
                conn.request(self.command, self.path, body, sent)
                got = conn.getresponse()
                status, data = got.status, got.read()
                # All of them: the server signs its answers in one
                headers = {k: v for k, v in got.getheaders() if k.lower() not in ("connection", "transfer-encoding", "content-length", "date", "server")}
            except OSError as err:
                status, data = 502, str(err).encode()
        elif host == "releases.test":
            file = (RELEASES / self.path.lstrip("/")).resolve()
            found = RELEASES in file.parents and file.is_file()
            status, data = (200, file.read_bytes()) if found else (404, b"")
        else:
            status, data = 404, b""
        if host != "desk.test" or self.path == "/api/health" or "headless-update" in self.path:
            LOG.write(json.dumps({"at": time.time(), "host": host, "path": self.path, "from": self.client_address[0], "status": status}) + "\n")
        self.send_response(status)
        for key, value in headers.items():
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    do_GET = do_POST = do_PUT = do_DELETE = do_HEAD = answer

    def log_message(self, *args):
        pass


server = http.server.ThreadingHTTPServer(("0.0.0.0", 443), Front)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain("/log/front.pem")
server.socket = context.wrap_socket(server.socket, server_side=True, do_handshake_on_connect=False)
server.serve_forever()
