"""Meter small synthetic PUT, HEAD and GET requests to the fixture's private RustFS."""

import threading
import time
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit


def meter(stack, upstream, samples):
    target = urlsplit(upstream)
    if target.hostname != "127.0.0.1" or not target.port or target.scheme != "http":
        raise ValueError("expected disposable RustFS on loopback")

    class Meter(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_):
            pass  # Signed URLs are private.

        def forward(self):
            size = int(self.headers.get("Content-Length", 0))
            if not 0 <= size <= 2**20 or "Transfer-Encoding" in self.headers:
                self.send_error(413)
                return
            body = self.rfile.read(size)
            start = time.perf_counter()
            conn = HTTPConnection(target.hostname, target.port, timeout=12)
            try:
                conn.request(self.command, self.path, body, dict(self.headers))
                response = conn.getresponse()
                data = response.read(2**20 + 1)
                if len(data) > 2**20:
                    self.send_error(502)
                    return
                samples.append(
                    {
                        "method": self.command,
                        "status": response.status,
                        "sent": size,
                        "received": len(data),
                        "ms": round((time.perf_counter() - start) * 1000, 3),
                    }
                )
                self.send_response_only(response.status)
                for key, value in response.getheaders():
                    if key.lower() not in ("transfer-encoding", "connection", "content-length"):
                        self.send_header(key, value)
                length = response.getheader("Content-Length") if self.command == "HEAD" else str(len(data))
                self.send_header("Content-Length", length)
                self.end_headers()
                self.wfile.write(data)
            finally:
                conn.close()

        do_GET = do_HEAD = do_PUT = forward

    server = ThreadingHTTPServer(("127.0.0.1", 0), Meter)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    stack.callback(server.server_close)
    stack.callback(server.shutdown)
    return f"http://127.0.0.1:{server.server_port}"
