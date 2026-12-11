#!/usr/bin/env python3
"""Serves the browser clock probe (EXPERIMENT_PLAN.md E0) on this machine only.

python3 tools/web-probe/serve.py [--port 8000] [--isolated]

--isolated adds the COOP/COEP headers that make the page cross-origin isolated
(finer page clocks, WEB_PLATFORM_RESEARCH.md §2.4). Run the probe once with and
once without it.
"""

import argparse
import pathlib
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer

HERE = pathlib.Path(__file__).resolve().parent
FILES = {"/", "/index.html", "/probe.js"}


class Handler(SimpleHTTPRequestHandler):
    isolated = False

    def __init__(self, *args):
        super().__init__(*args, directory=str(HERE))

    def send_head(self):
        if self.path not in FILES:
            self.send_error(404)
            return None
        return super().send_head()

    def end_headers(self):
        # A cached page would keep the headers of the other mode.
        self.send_header("Cache-Control", "no-store")
        if self.isolated:
            self.send_header("Cross-Origin-Opener-Policy", "same-origin")
            self.send_header("Cross-Origin-Embedder-Policy", "require-corp")
        super().end_headers()


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--port", type=int, default=8000)
    p.add_argument("--isolated", action="store_true", help="send COOP same-origin and COEP require-corp")
    args = p.parse_args()
    Handler.isolated = args.isolated
    with ThreadingHTTPServer(("127.0.0.1", args.port), Handler) as server:
        print(f"http://127.0.0.1:{server.server_address[1]}/ (isolated: {args.isolated}); Ctrl-C stops", flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
