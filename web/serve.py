#!/usr/bin/env python3
"""Serve the static build over loopback with the Cloudflare Pages headers."""

import argparse
import fnmatch
import gzip
import mimetypes
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

from build import BROTLI_QUALITY

try:
    import brotli
except ImportError:
    brotli = None

WEB = Path(__file__).resolve().parent
ISOLATION = {"Cross-Origin-Opener-Policy", "Cross-Origin-Embedder-Policy"}


def header_rules(path):
    rules = []
    for line in path.read_text().splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if not line[0].isspace():
            rules.append((line, {}))
        else:
            name, value = line.strip().split(":", 1)
            rules[-1][1][name] = value.strip()
    return rules


def files(directory):
    for file in sorted(directory.rglob("*")):
        if not file.is_file() or file.is_symlink() or file.name.startswith(("_", ".")):
            continue
        url = "/" + file.relative_to(directory).as_posix()
        data = file.read_bytes()
        mime_type = mimetypes.guess_type(file)[0] or "application/octet-stream"
        encodings = {"identity": data, "gzip": gzip.compress(data, compresslevel=BROTLI_QUALITY, mtime=0)}
        if brotli:
            encodings["br"] = brotli.compress(data, quality=BROTLI_QUALITY)
        yield url, (mime_type, encodings)


def accepts_encoding(header):
    for member in header.lower().split(","):
        name, _, parameters = member.strip().partition(";")
        if parameters.strip() not in {"q=0", "q=0.0", "q=0.00", "q=0.000"}:
            yield name.strip()


class Handler(BaseHTTPRequestHandler):
    def serve(self, body):
        request_path = urlsplit(self.path).path
        path = "/index.html" if request_path == "/" else request_path
        item = self.server.files.get(path)
        if item is None:
            self.send_error(404)
            return
        mime_type, encodings = item
        accepted = set(accepts_encoding(self.headers.get("Accept-Encoding", "")))
        encoding = next((name for name in ("br", "gzip") if name in accepted and name in encodings), "identity")
        data = encodings[encoding]
        headers = {}
        for pattern, values in self.server.rules:
            if fnmatch.fnmatchcase(request_path, pattern):
                headers.update(values)
        self.send_response(200)
        self.send_header("Content-Type", mime_type)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Vary", "Accept-Encoding")
        if encoding != "identity":
            self.send_header("Content-Encoding", encoding)
        for name, value in headers.items():
            if self.server.isolated or name not in ISOLATION:
                self.send_header(name, value)
        self.end_headers()
        if body:
            try:
                self.wfile.write(data)
            except (BrokenPipeError, ConnectionResetError):
                # Navigation throttling and canceled requests can close the socket.
                pass

    def do_GET(self):
        self.serve(True)

    def do_HEAD(self):
        self.serve(False)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=WEB / "dist")
    parser.add_argument("--port", type=int, default=8000)
    parser.add_argument("--no-isolation", action="store_true", help="omit COOP and COEP for clock comparisons")
    args = parser.parse_args()
    directory = args.directory.resolve()
    if not (directory / "_headers").is_file() or not (directory / "index.html").is_file():
        parser.error(f"build the static site first: {directory}")
    mimetypes.add_type("application/wasm", ".wasm")
    with ThreadingHTTPServer(("127.0.0.1", args.port), Handler) as server:
        server.files = dict(files(directory))
        server.rules = header_rules(directory / "_headers")
        server.isolated = not args.no_isolation
        print(f"http://127.0.0.1:{server.server_address[1]}/", flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
