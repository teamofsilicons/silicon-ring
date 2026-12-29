#!/usr/bin/env python3
"""Speaks the same sentence with Stone, Meridian, and Vesper via OpenAI GPT-Live.

Uses only the Python standard library and your own OPENAI_API_KEY, and writes one
24 kHz WAV file per voice so you can listen and pick the default silicon voice
(DEFAULT_SILICON_VOICE in crates/ring-proto/src/lib.rs).

Usage:
    OPENAI_API_KEY=sk-... python3 scripts/sample-voices.py
    OPENAI_API_KEY=sk-... python3 scripts/sample-voices.py --out /tmp/voices "Hi, this is Ring."
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import select
import socket
import ssl
import struct
import sys
import time
import urllib.parse
import wave
from pathlib import Path

DEFAULT_URL = "wss://api.openai.com/v1/live/sessions"
DEFAULT_MODEL = "gpt-live-1.2"
DEFAULT_VOICES = ("stone", "meridian", "vesper")
DEFAULT_SENTENCE = (
    "Hi, this is your Ring representative calling with a quick update on your schedule."
)
LIVE_RATE = 24_000
TICK_SECS = 0.02
SILENCE_CHUNK = base64.b64encode(bytes((LIVE_RATE // 50) * 2)).decode("ascii")
AUDIBLE_THRESHOLD = 250
QUIET_END_SECS = 2.0
TIMEOUT_SECS = 60.0
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


class WebSocketClient:
    """Minimal RFC 6455 client over plain TCP or TLS (stdlib only)."""

    def __init__(self, url: str, headers: dict[str, str], timeout: float = 20.0) -> None:
        parsed = urllib.parse.urlparse(url)
        if parsed.scheme not in ("ws", "wss"):
            raise ValueError(f"Unsupported WebSocket scheme: {parsed.scheme!r}")
        host = parsed.hostname
        if not host:
            raise ValueError(f"Missing host in {url!r}")
        port = parsed.port or (443 if parsed.scheme == "wss" else 80)
        path = parsed.path or "/"
        if parsed.query:
            path = f"{path}?{parsed.query}"

        raw = socket.create_connection((host, port), timeout=timeout)
        if parsed.scheme == "wss":
            ctx = ssl.create_default_context()
            self.sock: socket.socket = ctx.wrap_socket(raw, server_hostname=host)
        else:
            self.sock = raw
        self.buf = bytearray()

        key = base64.b64encode(os.urandom(16)).decode("ascii")
        host_header = host if parsed.port is None else f"{host}:{port}"
        lines = [
            f"GET {path} HTTP/1.1",
            f"Host: {host_header}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}",
            "Sec-WebSocket-Version: 13",
        ]
        for k, v in headers.items():
            lines.append(f"{k}: {v}")
        lines.extend(["", ""])
        self.sock.sendall("\r\n".join(lines).encode("utf-8"))

        response = self._read_until(b"\r\n\r\n")
        status_line, *header_lines = response.decode("latin1").split("\r\n")
        if " 101 " not in status_line:
            raise RuntimeError(f"WebSocket handshake failed: {status_line}")
        expected = base64.b64encode(
            hashlib.sha1((key + WS_GUID).encode("ascii")).digest()
        ).decode("ascii")
        resp_headers = {
            k.strip().lower(): v.strip()
            for line in header_lines
            if ":" in line
            for k, v in [line.split(":", 1)]
        }
        if resp_headers.get("sec-websocket-accept") != expected:
            raise RuntimeError("Invalid Sec-WebSocket-Accept header")

    def _read_exact(self, n: int) -> bytes:
        while len(self.buf) < n:
            chunk = self.sock.recv(max(4096, n - len(self.buf)))
            if not chunk:
                raise EOFError("WebSocket closed unexpectedly")
            self.buf.extend(chunk)
        out = bytes(self.buf[:n])
        del self.buf[:n]
        return out

    def _read_until(self, marker: bytes) -> bytes:
        while True:
            idx = self.buf.find(marker)
            if idx != -1:
                out = bytes(self.buf[:idx])
                del self.buf[: idx + len(marker)]
                return out
            chunk = self.sock.recv(4096)
            if not chunk:
                raise EOFError("Connection closed during WebSocket handshake")
            self.buf.extend(chunk)

    def send_frame(self, opcode: int, payload: bytes) -> None:
        mask = os.urandom(4)
        length = len(payload)
        header = bytearray([0x80 | opcode])
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        header.extend(mask)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def send_json(self, obj: dict) -> None:
        self.send_frame(0x1, json.dumps(obj).encode("utf-8"))

    def recv_json(self, timeout: float | None = None) -> dict | None:
        if not self.buf:
            ready, _, _ = select.select([self.sock], [], [], timeout)
            if not ready:
                return None
        while True:
            first, second = self._read_exact(2)
            opcode = first & 0x0F
            masked = bool(second & 0x80)
            length = second & 0x7F
            if length == 126:
                (length,) = struct.unpack("!H", self._read_exact(2))
            elif length == 127:
                (length,) = struct.unpack("!Q", self._read_exact(8))
            mask = self._read_exact(4) if masked else b""
            payload = self._read_exact(length)
            if masked:
                payload = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
            if opcode == 0x1:
                return json.loads(payload.decode("utf-8"))
            if opcode == 0x8:
                raise EOFError("GPT-Live closed the connection")
            if opcode == 0x9:
                self.send_frame(0xA, payload)
            if not self.buf:
                ready, _, _ = select.select([self.sock], [], [], 0)
                if not ready:
                    return None

    def close(self) -> None:
        try:
            self.send_frame(0x8, b"")
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


def trim_silence(pcm: bytes) -> bytes:
    """Trims leading and trailing quiet padding around the spoken utterance."""
    if not pcm:
        return b""
    samples = struct.unpack(f"<{len(pcm) // 2}h", pcm)
    first = next((i for i, s in enumerate(samples) if abs(s) > AUDIBLE_THRESHOLD), None)
    if first is None:
        return b""
    last = next(
        i for i in range(len(samples) - 1, -1, -1) if abs(samples[i]) > AUDIBLE_THRESHOLD
    )
    pad_start = int(LIVE_RATE * 0.12)
    pad_end = int(LIVE_RATE * 0.35)
    start = max(0, first - pad_start)
    end = min(len(samples), last + 1 + pad_end)
    return pcm[start * 2 : end * 2]


def synthesize_voice(
    api_key: str, voice: str, sentence: str, model: str, url: str
) -> tuple[bytes, str]:
    ws = WebSocketClient(url, {"Authorization": f"Bearer {api_key}"})
    try:
        ws.send_json(
            {
                "type": "session.start",
                "session": {
                    "model": model,
                    "instructions": (
                        "Read supplied messages verbatim. Do not add any words or commentary."
                    ),
                    "audio": {
                        "format": {"type": "audio/pcm", "rate": LIVE_RATE},
                        "output": {"voice": voice},
                    },
                    "delegation": {"type": "client"},
                    "input": [
                        {
                            "type": "message",
                            "role": "developer",
                            "content": [
                                {
                                    "type": "input_text",
                                    "text": (
                                        "Speak first. Read exactly this message now, "
                                        f"then stay silent: {sentence}"
                                    ),
                                }
                            ],
                        }
                    ],
                },
            }
        )

        deadline = time.monotonic() + 20.0
        while True:
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise TimeoutError(f"Timed out waiting for session.started ({voice})")
            event = ws.recv_json(timeout=min(rem, 0.5))
            if event is None:
                continue
            etype = event.get("type")
            if etype == "session.started":
                break
            if etype == "error":
                err = event.get("error", {})
                raise RuntimeError(
                    f"GPT-Live refused {voice}: {err.get('code') or err.get('message') or event}"
                )

        pcm = bytearray()
        transcript: list[str] = []
        last_audible: float | None = None
        next_tick = time.monotonic()
        end_at = time.monotonic() + TIMEOUT_SECS

        while time.monotonic() < end_at:
            now = time.monotonic()
            if last_audible is not None and now - last_audible > QUIET_END_SECS:
                break
            if now >= next_tick:
                ws.send_json(
                    {"type": "session.input_audio.append", "audio": SILENCE_CHUNK}
                )
                next_tick = now + TICK_SECS
            wait = max(0.0, min(TICK_SECS, next_tick - time.monotonic()))
            event = ws.recv_json(timeout=wait)
            if event is None:
                continue
            etype = event.get("type")
            if etype == "session.output_audio.delta":
                chunk = base64.b64decode(event.get("delta", ""))
                pcm.extend(chunk)
                if chunk:
                    samples = struct.unpack(f"<{len(chunk) // 2}h", chunk)
                    if any(abs(s) > AUDIBLE_THRESHOLD for s in samples):
                        last_audible = time.monotonic()
            elif etype == "session.output_transcript.delta":
                transcript.append(event.get("delta", ""))
            elif etype == "error":
                err = event.get("error", {})
                raise RuntimeError(
                    f"GPT-Live error ({voice}): {err.get('code') or err.get('message') or event}"
                )
            elif etype == "session.closed":
                break

        try:
            ws.send_json({"type": "session.close"})
        except OSError:
            pass
        trimmed = trim_silence(bytes(pcm))
        if not trimmed:
            raise RuntimeError(f"No audible speech returned for voice {voice!r}")
        return trimmed, "".join(transcript).strip()
    finally:
        ws.close()


def write_wav(path: Path, pcm: bytes) -> None:
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(LIVE_RATE)
        wf.writeframes(pcm)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Synthesize one sentence with Stone, Meridian, and Vesper via GPT-Live."
    )
    parser.add_argument(
        "sentence",
        nargs="?",
        default=DEFAULT_SENTENCE,
        help="Sentence for each voice to speak.",
    )
    parser.add_argument(
        "--out",
        default="voice-samples",
        help="Directory to write <voice>.wav files into (default: ./voice-samples).",
    )
    parser.add_argument(
        "--voices",
        default=",".join(DEFAULT_VOICES),
        help="Comma-separated voices to sample (default: stone,meridian,vesper).",
    )
    parser.add_argument(
        "--model",
        default=os.environ.get("RING_GPT_LIVE_MODEL", DEFAULT_MODEL),
        help=f"GPT-Live model name (default: {DEFAULT_MODEL}).",
    )
    parser.add_argument(
        "--url",
        default=os.environ.get("OPENAI_LIVE_URL", DEFAULT_URL),
        help=argparse.SUPPRESS,
    )
    args = parser.parse_args(argv)

    api_key = os.environ.get("OPENAI_API_KEY", "").strip()
    if not api_key:
        print(
            "Set OPENAI_API_KEY in your environment to synthesize voice samples.",
            file=sys.stderr,
        )
        return 2

    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    voices = [v.strip() for v in args.voices.split(",") if v.strip()]
    written: list[Path] = []

    for voice in voices:
        print(f"Synthesizing {voice} ({args.model})...", flush=True)
        pcm, spoken = synthesize_voice(api_key, voice, args.sentence, args.model, args.url)
        dest = out_dir / f"{voice}.wav"
        write_wav(dest, pcm)
        written.append(dest)
        secs = len(pcm) / (LIVE_RATE * 2)
        print(f"  wrote {dest} ({secs:.2f}s): {spoken or '(no transcript)'}")

    print("\nListen with:")
    for path in written:
        print(f"  afplay {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
