#!/usr/bin/env python3
"""Valida o stream do app Camify sem o daemon.

Conecta em 127.0.0.1:5000 (use `adb forward tcp:5000 tcp:5000`), lê o handshake,
valida os frames e salva o primeiro frame raw NV12 para inspeção.

Exemplo:
    adb forward tcp:5000 tcp:5000
    python3 tools/validate_stream.py --seconds 5
    ffmpeg -f rawvideo -pix_fmt nv12 -s 640x480 -i /tmp/camify_raw.nv12 -y /tmp/camify_raw.png
"""
import argparse
import socket
import struct
import sys
import time

FMT = "<4sBBBBIQHHII"  # 32 bytes: magic, ver, type, format, flags, id, pts, w, h, size, res
TYPE_TEXT, TYPE_VIDEO, TYPE_CODEC_CONFIG, TYPE_PING, TYPE_PONG = 1, 2, 3, 4, 5
FMT_NV12 = 2


def read_exact(sock, n):
    buf = b""
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError
        buf += chunk
    return buf


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=5000)
    p.add_argument("--seconds", type=float, default=5.0)
    p.add_argument("--save", default="/tmp/camify_raw.nv12")
    args = p.parse_args()

    s = socket.create_connection((args.host, args.port), timeout=8)
    s.settimeout(5)
    handshake_raw = b""
    while b"\n\n" not in handshake_raw:
        handshake_raw += read_exact(s, 1)
    lines = handshake_raw.decode(errors="replace").strip().splitlines()
    hs = {}
    for line in lines[1:]:
        if "=" in line:
            k, v = line.split("=", 1)
            hs[k] = v
    print("handshake:")
    for k, v in hs.items():
        print(f"  {k}={v}")

    width = int(hs.get("width", "0"))
    height = int(hs.get("height", "0"))
    codec = hs.get("codec", "avc")
    expected_raw = width * height * 3 // 2

    if codec == "avc":
        cmd = b"request_keyframe"
        s.sendall(struct.pack(FMT, b"CAMI", 1, TYPE_TEXT, 0, 0, 0, 0,
                              width, height, len(cmd), 0) + cmd)

    counts = {}
    video = 0
    keyframes = 0
    bytes_total = 0
    first_pts = None
    last_pts = None
    saved = False
    t0 = time.time()

    while time.time() - t0 < args.seconds:
        hdr = read_exact(s, 32)
        magic, ver, typ, fmt, flags, fid, pts, w, h, size, _ = struct.unpack(FMT, hdr)
        if magic != b"CAMI":
            print("ERRO: magic inválido", magic)
            return 1
        payload = read_exact(s, size) if size else b""
        counts[typ] = counts.get(typ, 0) + 1
        if typ == TYPE_VIDEO:
            video += 1
            bytes_total += size
            if flags & 1:
                keyframes += 1
            if first_pts is None:
                first_pts = pts
            last_pts = pts
            if fmt == FMT_NV12:
                if size != expected_raw:
                    print(f"ERRO: frame raw {size} bytes, esperado {expected_raw}")
                    return 1
                if not saved:
                    open(args.save, "wb").write(payload)
                    saved = True
            elif codec == "raw":
                print(f"ERRO: modo raw mas formato de frame {fmt}")
                return 1

    elapsed = time.time() - t0
    print("\nresultado:")
    print(f"  tipos: {counts}")
    print(f"  frames de vídeo: {video} ({video/elapsed:.1f} fps)")
    print(f"  keyframes: {keyframes}")
    print(f"  banda: {bytes_total*8/elapsed/1e6:.2f} Mbps")
    if first_pts is not None:
        print(f"  pts: {first_pts} .. {last_pts} (delta {(last_pts-first_pts)/1e6:.2f} s)")
    if saved:
        print(f"  frame raw salvo em {args.save} ({expected_raw} bytes)")
        print(f"  converta com: ffmpeg -f rawvideo -pix_fmt nv12 -s {width}x{height} "
              f"-i {args.save} -y /tmp/camify_raw.png")
    s.close()
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (KeyboardInterrupt, EOFError, socket.timeout) as e:
        print(f"interrompido: {e}")
        sys.exit(2)
