#!/usr/bin/env python3
"""Dispositivo Camify simulado, para testar o daemon sem o celular.

Gera um stream H.264 com ffmpeg (testsrc2), converte para AVCC e serve pelo
protocolo v1 em TCP. Use junto com `camifyd --no-adb` (ou ajuste o daemon para
conectar direto em 127.0.0.1).

Exemplo:
    python3 tools/mock_device.py --port 5000 --width 1280 --height 720
"""
import argparse
import socket
import struct
import subprocess
import sys
import threading
import time

MAGIC = b"CAMI"
TYPE_TEXT, TYPE_VIDEO, TYPE_CODEC_CONFIG, TYPE_PING, TYPE_PONG = 1, 2, 3, 4, 5
FMT_H264 = 1


def header(type_, fmt, flags, frame_id, pts_us, w, h, size):
    return struct.pack("<4sBBBB I Q H H I I".replace(" ", ""),
                       MAGIC, 1, type_, fmt, flags, frame_id,
                       pts_us, w, h, size, 0)


def split_annexb(data):
    """Divide um buffer Annex B em NALs (sem start code)."""
    nals = []
    i, n = 0, len(data)
    start = None
    while i < n - 2:
        if data[i] == 0 and data[i + 1] == 0 and data[i + 2] == 1:
            if start is not None:
                nals.append(data[start:i])
            i += 3
            start = i
        elif i < n - 3 and data[i] == 0 and data[i + 1] == 0 and data[i + 2] == 0 and data[i + 3] == 1:
            if start is not None:
                nals.append(data[start:i])
            i += 4
            start = i
        else:
            i += 1
    if start is not None and start < n:
        nals.append(data[start:])
    return [n for n in nals if n]


def build_stream(width, height):
    cmd = [
        "ffmpeg", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", f"testsrc2=size={width}x{height}:rate=30",
        "-t", "20", "-c:v", "libx264", "-preset", "ultrafast",
        "-tune", "zerolatency", "-profile:v", "baseline", "-pix_fmt", "yuv420p",
        "-x264-params", "aud=1:keyint=30:min-keyint=30:scenecut=0",
        "-f", "h264", "-",
    ]
    raw = subprocess.check_output(cmd)
    nals = split_annexb(raw)
    aus, cur = [], []
    for nal in nals:
        t = nal[0] & 0x1F
        if t == 9 and cur:          # AUD inicia nova access unit
            aus.append(cur)
            cur = []
        cur.append(nal)
    if cur:
        aus.append(cur)

    csd_nals = [n for n in nals if (n[0] & 0x1F) in (7, 8)]
    csd = b"".join(struct.pack(">I", len(n)) + n for n in csd_nals[:3])

    frames = []
    for au in aus:
        payload = b"".join(struct.pack(">I", len(n)) + n for n in au)
        key = any((n[0] & 0x1F) == 5 for n in au)
        frames.append((payload, key))
    return csd, frames


class Mock:
    def __init__(self, conn, args, csd, frames):
        self.conn = conn
        self.args = args
        self.csd = csd
        self.frames = frames
        self.stop = threading.Event()

    def send(self, type_, fmt, flags, fid, pts, payload):
        self.conn.sendall(header(type_, fmt, flags, fid, pts,
                                 self.args.width, self.args.height, len(payload)) + payload)

    def serve(self):
        c = self.conn
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        modes = f"{self.args.width}x{self.args.height}@{self.args.fps}:8000000"
        handshake = "\n".join([
            "CAMIFY 1", "device=MockCam", "android=14", "sdk=34",
            "camera=1", "facing=front", f"width={self.args.width}",
            f"height={self.args.height}", f"fps={self.args.fps}",
            "bitrate=8000000", "codec=avc",
            f"mode={self.args.width}x{self.args.height}@{self.args.fps}",
            f"modes={modes}", "", "",
        ]).encode()
        c.sendall(handshake)
        self.send(TYPE_CODEC_CONFIG, FMT_H264, 0, 0, 0, self.csd)
        print(f"mock: enviando {len(self.frames)} frames", file=sys.stderr)

        threading.Thread(target=self.reader, daemon=True).start()
        interval = 1.0 / self.args.fps
        start = time.monotonic()
        i = 0
        while not self.stop.is_set():
            payload, key = self.frames[i % len(self.frames)]
            now_us = time.monotonic_ns() // 1000
            # simula ~30 ms de pipeline do "dispositivo"
            pts = now_us - 30_000
            self.send(TYPE_VIDEO, FMT_H264, 1 if key else 0, i, pts, payload)
            i += 1
            target = start + i * interval
            delay = target - time.monotonic()
            if delay > 0:
                time.sleep(delay)

    def reader(self):
        try:
            while not self.stop.is_set():
                hdr = self.recv_exact(32)
                if not hdr:
                    break
                _, _, type_, _, _, _, _, _, _, size, _ = struct.unpack("<4sBBBB I Q H H I I".replace(" ", ""), hdr)
                payload = self.recv_exact(size) if size else b""
                if type_ == TYPE_PING and len(payload) >= 8:
                    host_ts = struct.unpack("<Q", payload[:8])[0]
                    dev_ts = time.monotonic_ns() // 1000
                    self.send(TYPE_PONG, 0, 0, 0, dev_ts, struct.pack("<QQ", host_ts, dev_ts))
                elif type_ == TYPE_TEXT:
                    print("mock: comando", payload.decode(errors="replace"), file=sys.stderr)
        except OSError:
            pass
        finally:
            self.stop.set()

    def recv_exact(self, n):
        buf = b""
        while len(buf) < n:
            chunk = self.conn.recv(n - len(buf))
            if not chunk:
                return None
            buf += chunk
        return buf


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, default=5000)
    p.add_argument("--width", type=int, default=1280)
    p.add_argument("--height", type=int, default=720)
    p.add_argument("--fps", type=int, default=30)
    p.add_argument("--bind", default="127.0.0.1")
    args = p.parse_args()

    print("mock: gerando stream H.264...", file=sys.stderr)
    csd, frames = build_stream(args.width, args.height)
    print(f"mock: {len(frames)} access units, CSD {len(csd)} bytes", file=sys.stderr)

    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind((args.bind, args.port))
    srv.listen(1)
    print(f"mock: ouvindo em {args.bind}:{args.port}", file=sys.stderr)
    try:
        while True:
            conn, addr = srv.accept()
            print("mock: cliente", addr, file=sys.stderr)
            m = Mock(conn, args, csd, frames)
            try:
                m.serve()
            except (BrokenPipeError, ConnectionResetError):
                print("mock: cliente desconectou", file=sys.stderr)
            finally:
                conn.close()
    except KeyboardInterrupt:
        pass
    finally:
        srv.close()


if __name__ == "__main__":
    main()
