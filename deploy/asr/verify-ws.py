#!/usr/bin/env python3
"""Minimal stdlib WebSocket smoke test for the orbita-asr :8006 contract.

The service protocol is: one JSON text config message ({"sample_rate":16000}),
then binary PCM16 mono 16 kHz frames. Transcript events come back as JSON text
with fields end_of_utt, text, result_type, reason.

This script deliberately uses only the Python standard library so it does not
depend on the qsg virtualenv. It never records or stores audio.

Examples:
  verify-ws.py --url ws://127.0.0.1:8006/ --silence-seconds 1
  verify-ws.py --url ws://127.0.0.1:8006/ --wav /tmp/phrase-16k.wav \
      --expect "Алиса"

Exit codes: 0 success, 1 verification failure, 2 usage/input error.
"""

import argparse
import base64
import hashlib
import json
import os
import socket
import struct
import sys
import time
import wave
from urllib.parse import urlparse

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
SAMPLE_RATE = 16000
FRAME_MS = 20


class WsError(RuntimeError):
    pass


class WsClient:
    def __init__(self, url, timeout=5.0):
        parsed = urlparse(url)
        if parsed.scheme != "ws":
            raise WsError("only ws:// URLs are supported")
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or 80
        path = parsed.path or "/"
        if parsed.query:
            path += "?" + parsed.query

        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.settimeout(timeout)
        self.buf = bytearray()

        key = base64.b64encode(os.urandom(16)).decode("ascii")
        request = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n"
            "\r\n"
        )
        self.sock.sendall(request.encode("ascii"))

        header = self._read_until(b"\r\n\r\n")
        first, _, rest = header.partition(b"\r\n\r\n")
        self.buf.extend(rest)
        lines = first.decode("latin-1").split("\r\n")
        if not lines or " 101 " not in lines[0]:
            raise WsError(f"WebSocket upgrade failed: {lines[0] if lines else 'no response'}")
        headers = {}
        for line in lines[1:]:
            if ":" in line:
                name, value = line.split(":", 1)
                headers[name.strip().lower()] = value.strip()
        expected = base64.b64encode(
            hashlib.sha1((key + GUID).encode("ascii")).digest()
        ).decode("ascii")
        if headers.get("sec-websocket-accept") != expected:
            raise WsError("bad Sec-WebSocket-Accept")

    def _read_until(self, marker):
        deadline = time.monotonic() + self.sock.gettimeout()
        while marker not in self.buf:
            if time.monotonic() > deadline:
                raise WsError("timed out during WebSocket handshake")
            chunk = self.sock.recv(4096)
            if not chunk:
                raise WsError("connection closed during WebSocket handshake")
            self.buf.extend(chunk)
        index = self.buf.index(marker) + len(marker)
        data = bytes(self.buf[:index])
        del self.buf[:index]
        return data

    def _recv_exact(self, size):
        while len(self.buf) < size:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise WsError("connection closed")
            self.buf.extend(chunk)
        data = bytes(self.buf[:size])
        del self.buf[:size]
        return data

    def send_frame(self, opcode, payload):
        header = bytearray([0x80 | opcode])
        length = len(payload)
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        mask = os.urandom(4)
        header.extend(mask)
        masked = bytes(byte ^ mask[i % 4] for i, byte in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def send_text(self, text):
        self.send_frame(0x1, text.encode("utf-8"))

    def send_binary(self, data):
        self.send_frame(0x2, data)

    def send_pong(self, payload):
        self.send_frame(0xA, payload)

    def recv_frame(self):
        first, second = self._recv_exact(2)
        fin = bool(first & 0x80)
        opcode = first & 0x0F
        masked = bool(second & 0x80)
        length = second & 0x7F
        if length == 126:
            length = struct.unpack("!H", self._recv_exact(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", self._recv_exact(8))[0]
        mask = self._recv_exact(4) if masked else None
        payload = self._recv_exact(length)
        if mask:
            payload = bytes(byte ^ mask[i % 4] for i, byte in enumerate(payload))
        return fin, opcode, payload

    def recv_message(self, timeout):
        """Return (opcode, payload) for a complete text/binary message."""
        self.sock.settimeout(timeout)
        fragments = bytearray()
        fragment_opcode = None
        while True:
            fin, opcode, payload = self.recv_frame()
            if opcode == 0x8:
                raise WsError("server closed the connection")
            if opcode == 0x9:
                self.send_pong(payload)
                continue
            if opcode == 0xA:
                continue
            if opcode in (0x1, 0x2):
                fragment_opcode = opcode
                fragments = bytearray(payload)
            elif opcode == 0x0:
                fragments.extend(payload)
            else:
                raise WsError(f"unexpected WebSocket opcode {opcode}")
            if fin:
                return fragment_opcode, bytes(fragments)

    def close(self):
        try:
            self.send_frame(0x8, b"")
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


def read_wav(path):
    with wave.open(path, "rb") as wav:
        channels = wav.getnchannels()
        width = wav.getsampwidth()
        rate = wav.getframerate()
        frames = wav.readframes(wav.getnframes())
    if channels != 1 or width != 2 or rate != SAMPLE_RATE:
        raise SystemExit(
            f"error: {path} must be mono 16-bit {SAMPLE_RATE} Hz "
            f"(got channels={channels} width={width} rate={rate})"
        )
    return frames


def frame_sleep():
    # Send at roughly 4x realtime; GigaAM CPU RTF is ~0.1.
    time.sleep(FRAME_MS / 4000.0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default="ws://127.0.0.1:8006/")
    parser.add_argument("--wav", help="mono 16-bit 16 kHz PCM WAV to stream")
    parser.add_argument("--silence-seconds", type=float, default=1.0,
                        help="silence when --wav is not given (default 1.0)")
    parser.add_argument("--tail-silence-seconds", type=float, default=2.0,
                        help="silence after a WAV to trigger EOU (default 2.0)")
    parser.add_argument("--final-timeout", type=float, default=15.0,
                        help="seconds to wait for a final transcript")
    parser.add_argument("--expect", help="substring expected in the final text")
    parser.add_argument("--allow-no-transcript", action="store_true",
                        help="silence-only handshake: do not require a transcript")
    parser.add_argument("--connect-timeout", type=float, default=5.0)
    args = parser.parse_args()

    if args.wav:
        try:
            audio = read_wav(args.wav)
        except (wave.Error, EOFError) as error:
            print(f"error: cannot read {args.wav}: {error}", file=sys.stderr)
            return 2
        trailing = b"\x00\x00" * int(SAMPLE_RATE * args.tail_silence_seconds)
        require_final = True
    else:
        audio = b"\x00\x00" * int(SAMPLE_RATE * args.silence_seconds)
        trailing = b""
        require_final = not args.allow_no_transcript

    client = WsClient(args.url, timeout=args.connect_timeout)
    finals = []
    try:
        client.send_text(json.dumps({"sample_rate": SAMPLE_RATE}))
        frame_bytes = int(SAMPLE_RATE * FRAME_MS / 1000) * 2
        for offset in range(0, len(audio), frame_bytes):
            client.send_binary(audio[offset:offset + frame_bytes])
            frame_sleep()
        for offset in range(0, len(trailing), frame_bytes):
            client.send_binary(trailing[offset:offset + frame_bytes])
            frame_sleep()

        if not require_final:
            # Give the server a moment to reject the session or crash.
            try:
                while True:
                    opcode, payload = client.recv_message(0.5)
                    if opcode == 0x1:
                        print(payload.decode("utf-8", "replace"))
            except (TimeoutError, socket.timeout):
                pass
            except WsError as error:
                print(f"WS_FAIL server closed after config: {error}", file=sys.stderr)
                return 1
            print("WS_OK handshake and config accepted; no speech sent")
            return 0

        deadline = time.monotonic() + args.final_timeout
        seen_final = False
        while time.monotonic() < deadline:
            remaining = max(0.1, deadline - time.monotonic())
            try:
                opcode, payload = client.recv_message(min(remaining, 1.0))
            except (TimeoutError, socket.timeout):
                continue
            if opcode != 0x1:
                continue
            text = payload.decode("utf-8", "replace")
            print(text)
            try:
                event = json.loads(text)
            except json.JSONDecodeError:
                continue
            if event.get("end_of_utt"):
                seen_final = True
                finals.append(event)
                if args.expect:
                    if args.expect.casefold() in str(event.get("text", "")).casefold():
                        break
                elif str(event.get("text", "")).strip():
                    break

        if not seen_final:
            print("WS_FAIL no end_of_utt transcript received", file=sys.stderr)
            return 1
        if args.expect:
            joined = " ".join(str(event.get("text", "")) for event in finals)
            if args.expect.casefold() not in joined.casefold():
                print(
                    f"WS_FAIL expected substring {args.expect!r} not found in {joined!r}",
                    file=sys.stderr,
                )
                return 1
        transcripts = [event for event in finals if str(event.get("text", "")).strip()]
        if not transcripts:
            print("WS_FAIL final transcript is empty", file=sys.stderr)
            return 1
        print("WS_OK final transcript received")
        return 0
    finally:
        client.close()


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (WsError, OSError) as error:
        print(f"WS_FAIL {error}", file=sys.stderr)
        sys.exit(1)
