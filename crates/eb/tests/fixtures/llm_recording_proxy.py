#!/usr/bin/env python3
"""Transparent recording proxy for the real external-LLM acceptance run.

It sits between the Custom Model backend (curl + SSE) and the upstream
OpenAI-compatible endpoint so the acceptance harness can see every model call
on the wire: how many went out, which worker marker each request carried, and
what the response reported in `usage`.

Nothing about a request or a response body is rewritten. The client's
`Authorization` header is forwarded verbatim and never logged, and no request
or response body is written to the log — only markers, sizes, status and usage.

Two things are enforced:
  * a hard call budget — once `CALL_BUDGET` chat completions have been
    forwarded, the next one is refused with HTTP 429 instead of reaching the
    provider;
  * prompt upstream teardown when the backend goes away (a cancel kills curl),
    so a cancelled turn stops costing tokens the moment it is cancelled.

Env:
  UPSTREAM_BASE   e.g. https://open.bigmodel.cn/api/coding/paas/v4
  PROXY_LOG       JSONL path, one record per forwarded request
  CALL_BUDGET     hard cap on forwarded chat completions (default 50)

Prints its listening address as the first stdout line.
"""
import json
import os
import re
import select
import socket
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

UPSTREAM = os.environ["UPSTREAM_BASE"].rstrip("/")
LOG_PATH = os.environ.get("PROXY_LOG", "/tmp/eb-accept/wire.jsonl")
BUDGET = int(os.environ.get("CALL_BUDGET", "50"))
MARKER = re.compile(r"EBACC-[A-Za-z0-9]+-[0-9a-f]{6,}")
# Response bytes kept for marker/usage scanning; a longer stream is scanned up
# to this point.
SCAN_CAP = 4 * 1024 * 1024

lock = threading.RLock()
calls = 0


class _Gone(Exception):
    """Unwinds out of the upstream `with` block once the backend is gone."""


def record(entry):
    with lock:
        with open(LOG_PATH, "a", encoding="utf-8") as handle:
            handle.write(json.dumps(entry, separators=(",", ":")) + "\n")
            handle.flush()


def markers(blob):
    return sorted(set(MARKER.findall(blob)))


def usage_of(blob):
    """The last `usage` object in an SSE stream or a plain JSON body."""
    found = None
    for line in blob.splitlines():
        payload = line.strip()
        if payload.startswith("data:"):
            payload = payload[5:].strip()
        if not payload.startswith("{"):
            continue
        try:
            value = json.loads(payload)
        except json.JSONDecodeError:
            continue
        usage = value.get("usage")
        if isinstance(usage, dict):
            found = {
                key: usage[key]
                for key in ("prompt_tokens", "completion_tokens", "total_tokens")
                if isinstance(usage.get(key), int)
            }
    return found


def client_gone(connection):
    """True once the backend closed its end (curl killed by a cancel)."""
    try:
        readable, _, _ = select.select([connection], [], [], 0)
        if not readable:
            return False
        return connection.recv(1, socket.MSG_PEEK) == b""
    except (OSError, ValueError):
        return True


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *args):
        pass

    def do_GET(self):
        self._forward("GET")

    def do_POST(self):
        self._forward("POST")

    def _send_json(self, status, payload):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _forward(self, method):
        global calls
        length = int(self.headers.get("Content-Length", "0") or 0)
        body = self.rfile.read(length) if length else b""
        # The backend talks to `{proxy}/v1/...`; the provider's base already
        # carries its own version segment.
        path = self.path[3:] if self.path.startswith("/v1/") else self.path
        chat = method == "POST" and path.endswith("/chat/completions")
        seq = 0
        if chat:
            with lock:
                if calls >= BUDGET:
                    over_budget = True
                else:
                    over_budget = False
                    calls += 1
                    seq = calls
            if over_budget:
                record({
                    "seq": 0,
                    "refused": True,
                    "reason": f"call budget of {BUDGET} exhausted",
                    "method": method,
                    "path": self.path,
                })
                self._send_json(429, {"error": {
                    "message": f"acceptance call budget of {BUDGET} is exhausted",
                }})
                return

        headers = {"User-Agent": "eb-acceptance-proxy/1"}
        for name in ("Content-Type", "Accept", "Authorization"):
            value = self.headers.get(name)
            if value:
                headers[name] = value
        request = urllib.request.Request(
            UPSTREAM + path,
            data=body if method == "POST" else None,
            method=method,
            headers=headers,
        )

        started = time.time()
        status = 0
        seen = bytearray()
        disconnected = False
        error = ""
        try:
            with urllib.request.urlopen(request, timeout=300) as response:
                status = response.status
                try:
                    self.send_response(status)
                    self.send_header(
                        "Content-Type",
                        response.headers.get("Content-Type", "application/json"),
                    )
                    self.send_header("Connection", "close")
                    self.end_headers()
                except OSError:
                    # The backend is already gone; nothing to stream to.
                    disconnected = True
                    raise _Gone
                while True:
                    # `read1` hands back whatever has arrived instead of
                    # blocking for a full buffer, so a cancelled backend is
                    # noticed between tokens rather than at the end of the
                    # stream.
                    chunk = response.read1(4096)
                    if not chunk:
                        break
                    if len(seen) < SCAN_CAP:
                        seen.extend(chunk[: SCAN_CAP - len(seen)])
                    try:
                        self.wfile.write(chunk)
                        self.wfile.flush()
                    except OSError:
                        # A write can fail with a plain OSError (ENOTCONN) once
                        # the peer is gone, not just EPIPE/ECONNRESET.
                        disconnected = True
                        raise _Gone
                    if client_gone(self.connection):
                        # Leave the `with` block: the upstream connection is
                        # closed and the provider stops generating.
                        disconnected = True
                        break
        except _Gone:
            pass
        except urllib.error.HTTPError as failure:
            status = failure.code
            payload = failure.read()
            seen.extend(payload)
            try:
                self.send_response(status)
                self.send_header(
                    "Content-Type",
                    failure.headers.get("Content-Type", "application/json"),
                )
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
            except OSError:
                disconnected = True
        except Exception as failure:  # upstream unreachable, TLS, timeout
            error = f"{type(failure).__name__}: {failure}"
            try:
                self._send_json(502, {"error": {"message": f"proxy: {error}"}})
            except OSError:
                disconnected = True
        finally:
            # The record is written from `finally` on purpose: a handler that
            # dies any other way would otherwise make the call count lie.
            text = bytes(seen).decode("utf-8", errors="ignore")
            record({
                "seq": seq,
                "refused": False,
                "method": method,
                "path": self.path,
                "status": status,
                "chat": chat,
                "request_markers": markers(body.decode("utf-8", errors="ignore")),
                "response_markers": markers(text),
                "usage": usage_of(text),
                "request_bytes": len(body),
                "response_bytes": len(seen),
                "duration_ms": int((time.time() - started) * 1000),
                "client_disconnected": disconnected,
                "error": error,
            })


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
server.daemon_threads = True
print(f"{server.server_address[0]}:{server.server_address[1]}", flush=True)
try:
    server.serve_forever()
except KeyboardInterrupt:
    sys.exit(0)
