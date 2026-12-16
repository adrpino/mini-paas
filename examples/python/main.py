import os
from http.server import BaseHTTPRequestHandler, HTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.end_headers()
        self.wfile.write(b"Hello from Python!\n")


port = int(os.environ.get("PORT", 3000))
print(f"Server running at port {port}", flush=True)
HTTPServer(("0.0.0.0", port), Handler).serve_forever()
