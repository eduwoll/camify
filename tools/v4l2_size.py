#!/usr/bin/env python3
"""Imprime WxH do formato atual do dispositivo v4l2 (ex.: 1920x1080).

Usa VIDIOC_G_FMT. Tenta CAPTURE (leitor) e cai para OUTPUT (produtor).
"""
import fcntl
import os
import struct
import sys

VIDIOC_G_FMT = 0xC0D05604
BUF_TYPE_CAPTURE = 1
BUF_TYPE_OUTPUT = 2


def main() -> int:
    dev = sys.argv[1] if len(sys.argv) > 1 else "/dev/video10"
    fd = os.open(dev, os.O_RDWR)
    try:
        for buf_type in (BUF_TYPE_CAPTURE, BUF_TYPE_OUTPUT):
            buf = bytearray(208)
            struct.pack_into("<I", buf, 0, buf_type)
            try:
                fcntl.ioctl(fd, VIDIOC_G_FMT, buf)
            except OSError:
                continue
            width, height = struct.unpack_from("<II", buf, 8)
            if width and height:
                print(f"{width}x{height}")
                return 0
    finally:
        os.close(fd)
    return 1


if __name__ == "__main__":
    sys.exit(main())
