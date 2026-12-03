#!/usr/bin/env python3
"""Hermes voice bridge: native gateway WebSocket JSON-RPC -> NDJSON /turn.

The bridge never starts `hermes chat`. It attaches to the long-lived gateway,
keeps one Hermes session per station conversation, and forwards only
`message.delta` / `message.complete` text to the station adapter.
"""

import argparse
import json
import os
import subprocess
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from websockets.sync.client import connect

HERMES = "/root/.local/bin/hermes"
ENV = {
    "HOME": "/root",
    "PATH": "/root/.local/bin:/usr/local/bin:/usr/bin:/bin",
}


def attach():
    out = subprocess.run(
        [HERMES, "gateway", "attach", "--start", "--json"],
        capture_output=True,
        text=True,
        timeout=90,
        env=ENV,
    )
    if out.returncode != 0:
        raise RuntimeError((out.stdout + out.stderr).strip()[-800:])
    info = json.loads(out.stdout)
    if info.get("state") != "ready" or not info.get("url"):
        raise RuntimeError("gateway not ready: " + json.dumps(info, ensure_ascii=False)[:500])
    return info


class Gateway:
    def __init__(self):
        self.lock = threading.Lock()
        self.sessions = {}

    def ask(self, text, station_key):
        with self.lock:
            info = attach()
            with connect(
                info["url"],
                subprotocols=info["protocols"],
                origin=None,
                open_timeout=15,
                close_timeout=5,
                max_size=8 * 1024 * 1024,
            ) as ws:
                sid = self.sessions.get(station_key)
                if sid:
                    try:
                        self.rpc(ws, "session.resume", {"session_id": sid})
                    except Exception:
                        sid = None
                if not sid:
                    created = self.rpc(
                        ws,
                        "session.create",
                        {
                            "request_id": uuid.uuid4().hex,
                            "source": "oneshot",
                            "toolsets": [],
                            "max_turns": 1,
                            "reasoning": "none",
                            "client": {"name": "orbita-voice", "version": "0.1"},
                        },
                    )
                    sid = created.get("session_id") or created.get("session", {}).get(
                        "session_id"
                    )
                    if not sid:
                        raise RuntimeError("session.create returned no session_id")
                    self.sessions[station_key] = sid
                self.rpc(
                    ws,
                    "prompt.submit",
                    {
                        "session_id": sid,
                        "submission_id": uuid.uuid4().hex,
                        "text": text,
                    },
                )
                answer = []
                while True:
                    raw = ws.recv(timeout=180)
                    frame = json.loads(raw)
                    params = frame.get("params") or {}
                    kind = params.get("type")
                    if params.get("session_id") not in (None, sid):
                        continue
                    if kind == "message.delta":
                        payload = params.get("payload") or {}
                        delta = payload.get("text") or ""
                        if delta:
                            answer.append(delta)
                            yield {"type": "delta", "text": delta}
                    elif kind == "message.complete":
                        payload = params.get("payload") or {}
                        final = payload.get("text") or "".join(answer)
                        if not answer and final:
                            answer.append(final)
                            yield {"type": "delta", "text": final}
                        yield {"type": "done", "text": "".join(answer), "session_id": sid}
                        return
                    elif kind in ("error", "message.error"):
                        raise RuntimeError(
                            json.dumps(frame, ensure_ascii=False)[:800]
                        )

    @staticmethod
    def rpc(ws, method, params=None):
        rid = uuid.uuid4().hex
        frame = {"jsonrpc": "2.0", "id": rid, "method": method}
        if params is not None:
            frame["params"] = params
        ws.send(json.dumps(frame, ensure_ascii=False))
        while True:
            msg = json.loads(ws.recv(timeout=180))
            if msg.get("id") == rid and "method" not in msg:
                if "error" in msg:
                    raise RuntimeError(f"{method}: {msg['error']}")
                return msg.get("result") or {}


GATEWAY = Gateway()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        print("%s - %s" % (self.address_string(), fmt % args), flush=True)

    def send_json(self, status, payload):
        body = json.dumps(payload, ensure_ascii=False).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path in ("/health", "/healthz"):
            self.send_json(200, {"status": "ok", "backend": "hermes-gateway", "stream": True})
        else:
            self.send_json(404, {"error": "not found"})

    def do_POST(self):
        if self.path.rstrip("/") != "/turn":
            self.send_json(404, {"error": "not found"})
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
            request = json.loads(self.rfile.read(length) or b"{}")
            text = (request.get("text") or "").strip()
            if not text:
                self.send_json(400, {"error": "no text"})
                return
            station_key = request.get("session_key") or "default"
        except Exception as exc:
            self.send_json(400, {"error": str(exc)})
            return

        self.send_response(200)
        self.send_header("Content-Type", "application/x-ndjson")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

        def emit(payload):
            self.wfile.write(
                (json.dumps(payload, ensure_ascii=False) + "\n").encode()
            )
            self.wfile.flush()

        started = time.monotonic()
        try:
            for event in GATEWAY.ask(text, station_key):
                if event["type"] == "delta":
                    emit(event)
            emit({"type": "timing", "seconds": round(time.monotonic() - started, 3)})
        except Exception as exc:
            self.log_message("turn failed: %s", exc)
            emit({"type": "error", "error": str(exc)[-800:]})
        finally:
            self.close_connection = True


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", default="0.0.0.0")
    parser.add_argument("--port", type=int, default=8082)
    args = parser.parse_args()
    server = ThreadingHTTPServer((args.host, args.port), Handler)
    print(f"hermes native voice bridge on {args.host}:{args.port}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
