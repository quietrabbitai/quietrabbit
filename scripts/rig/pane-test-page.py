#!/usr/bin/env python3
"""A made-up sign-in page for checking typing in a Cloud Chat pane by hand (items.id=1076).

Serves on this computer only. Run it, then start the debug app with
`--qr-rig-pane-page=http://127.0.0.1:8765/` (scripts/rig/README.md). Nothing typed
into the page is sent or stored anywhere.
"""

import http.server

PORT = 8765
STYLE = (
    "<meta charset=utf-8><style>body{font:16px sans-serif;margin:16px}"
    "input,textarea{display:block;width:280px;font:inherit;margin:4px 0 16px}</style>"
)
EYE = "<button type=button onclick=\"p.type=p.type=='password'?'text':'password'\">eye</button>"
MAIN = (
    STYLE + "<p>Made-up page. Use made-up words only.</p>"
    "<label>Text box<textarea></textarea></label>"
    "<label>Password box<input id=p type=password></label>" + EYE +
    "<p><button onclick=\"window.open('/popup','p','width=360,height=300')\">"
    "Open the made-up popup</button></p>"
)
POPUP = (
    STYLE + "<label>Text box<input></label>"
    "<label>Password box<input id=p type=password></label>" + EYE
)


class Page(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = (POPUP if self.path == "/popup" else MAIN).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    print(f"made-up page at http://127.0.0.1:{PORT}/  (Ctrl+C to stop)")
    http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Page).serve_forever()
