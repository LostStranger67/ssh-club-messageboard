#!/usr/bin/env python3
"""Secondary file store for the Rust message board.

Serves one flat directory of upload files over plain HTTP, bound to the
WireGuard interface only (default 10.8.0.2:9000). The board's TieredStore
(rust/src/storage.rs) talks to it as:

    GET    /uploads/<key>   read (Range forwarded; single-range support)
    HEAD   /uploads/<key>   existence probe (startup backfill)
    PUT    /uploads/<key>   store (atomic: write temp file, rename)
    DELETE /uploads/<key>   remove (quarantine)

Stdlib only — no nginx/PHP needed on the home machine. Writes are
optional: if you prefer a read-only secondary, run this with
SECONDARY_READONLY=1 and let uploads live on the primary only.

Env:
    SECONDARY_BIND        host:port to listen on (default 10.8.0.2:9000)
    SECONDARY_ROOT        directory holding the files (default ./secondary-storage)
    SECONDARY_PREFIX      URL prefix mapped onto the root (default /uploads)
    SECONDARY_TOKEN       if set, PUT/DELETE require
                          "Authorization: Bearer <token>"
    SECONDARY_READONLY    1 to disable PUT/DELETE
"""

import hmac
import os
import sys
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote, urlparse

BIND = os.environ.get("SECONDARY_BIND", "10.8.0.2:9000")
ROOT = Path(os.environ.get("SECONDARY_ROOT", "./secondary-storage")).resolve()
PREFIX = os.environ.get("SECONDARY_PREFIX", "/uploads").rstrip("/")
TOKEN = os.environ.get("SECONDARY_TOKEN", "")
READONLY = os.environ.get("SECONDARY_READONLY", "0") == "1"
MAX_BYTES = int(os.environ.get("SECONDARY_MAX_BYTES", str(25 * 1024 * 1024)))

MIME = {
    ".jpg": "image/jpeg", ".jpeg": "image/jpeg", ".png": "image/png",
    ".gif": "image/gif", ".mp4": "video/mp4", ".webm": "video/webm",
    ".mp3": "audio/mpeg", ".ogg": "audio/ogg", ".wav": "audio/wav",
    ".flac": "audio/flac",
}


def safe_key(raw: str) -> str | None:
    """Single-segment keys only — same trust boundary as TieredStore."""
    key = unquote(raw)
    if not key or key.startswith(".") or key in (".", "..") or "/" in key or "\\" in key:
        return None
    if not all(c.isascii() and (c.isalnum() or c in "-_.") for c in key):
        return None
    return key


def parse_range(value: str, size: int) -> tuple[int, int] | None:
    if size <= 0 or not value.startswith("bytes=") or "," in value:
        return None
    start, sep, end = value[6:].partition("-")
    if not sep or (not start and not end):
        return None
    try:
        if not start:  # suffix range: last N bytes
            suffix = int(end)
            if suffix <= 0:
                return None
            return (max(0, size - suffix), size - 1)
        first = int(start)
        if first < 0 or first >= size:
            return None
        if end:
            last = int(end)
            if last < first:
                return None
            last = min(last, size - 1)
        else:
            last = size - 1
        return (first, last)
    except ValueError:
        return None


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "secondary-storage/1.0"

    def log_message(self, fmt, *args):  # keep stderr useful, not noisy
        sys.stderr.write("%s - %s\n" % (self.address_string(), fmt % args))

    def _key(self) -> str | None:
        parsed = urlparse(self.path)
        if not parsed.path.startswith(PREFIX + "/"):
            self.send_error(404, "Not found")
            return None
        key = safe_key(parsed.path[len(PREFIX) + 1:])
        if key is None:
            self.send_error(400, "Invalid key")
            return None
        return key

    def _authed(self) -> bool:
        if not TOKEN:
            return True
        if hmac.compare_digest(self.headers.get("Authorization") or "", f"Bearer {TOKEN}"):
            return True
        self.send_error(401, "Unauthorized")
        return False

    def do_GET(self):
        self._serve(head_only=False)

    def do_HEAD(self):
        self._serve(head_only=True)

    def _serve(self, head_only: bool):
        key = self._key()
        if key is None:
            return
        path = ROOT / key
        if not path.is_file():
            self.send_error(404, "Not found")
            return
        size = path.stat().st_size
        start, end = 0, size - 1
        status = 200
        range_hdr = self.headers.get("Range")
        if range_hdr:
            parsed = parse_range(range_hdr, size)
            if parsed is None:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{size}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            start, end = parsed
            status = 206
        self.send_response(status)
        self.send_header("Content-Type", MIME.get(path.suffix.lower(), "application/octet-stream"))
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Length", str(end - start + 1))
        if status == 206:
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        self.end_headers()
        if not head_only:
            with open(path, "rb") as fh:
                fh.seek(start)
                remaining = end - start + 1
                while remaining > 0:
                    chunk = fh.read(min(65536, remaining))
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    remaining -= len(chunk)

    def do_PUT(self):
        if READONLY:
            self.send_error(405, "Read-only")
            return
        if not self._authed():
            return
        key = self._key()
        if key is None:
            return
        if "Content-Length" not in self.headers:
            self.send_error(400, "Missing Content-Length")
            return
        try:
            length = int(self.headers["Content-Length"])
        except ValueError:
            self.send_error(400, "Bad Content-Length")
            return
        if length < 0:
            self.send_error(400, "Negative Content-Length")
            return
        if length > MAX_BYTES:
            self.send_error(413, "Payload too large")
            return
        ROOT.mkdir(parents=True, exist_ok=True)
        # Unique temp per request so concurrent PUTs of the same key
        # cannot clobber each other.
        fd, tmp_name = tempfile.mkstemp(dir=ROOT, prefix=f".put-{key}-")
        tmp = Path(tmp_name)
        try:
            with os.fdopen(fd, "wb") as fh:
                remaining = length
                while remaining > 0:
                    chunk = self.rfile.read(min(65536, remaining))
                    if not chunk:
                        raise ConnectionError("truncated PUT body")
                    fh.write(chunk)
                    remaining -= len(chunk)
            os.replace(tmp, ROOT / key)  # atomic publish
        except Exception as exc:
            tmp.unlink(missing_ok=True)
            self.send_error(500, f"Write failed: {exc}")
            return
        self.send_response(204)
        self.end_headers()

    def do_DELETE(self):
        if READONLY:
            self.send_error(405, "Read-only")
            return
        if not self._authed():
            return
        key = self._key()
        if key is None:
            return
        try:
            (ROOT / key).unlink()
            self.send_response(204)
            self.end_headers()
        except FileNotFoundError:
            self.send_error(404, "Not found")
        except OSError as exc:
            self.send_error(500, f"Delete failed: {exc}")


def main():
    host, _, port = BIND.rpartition(":")
    if not host or not port.isdigit():
        sys.exit(f"SECONDARY_BIND must be host:port, got {BIND!r}")
    ROOT.mkdir(parents=True, exist_ok=True)
    print(f"secondary storage on {BIND} -> {ROOT} (prefix {PREFIX}, readonly={READONLY})", flush=True)
    ThreadingHTTPServer((host, int(port)), Handler).serve_forever()


if __name__ == "__main__":
    main()
