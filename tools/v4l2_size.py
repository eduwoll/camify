#!/usr/bin/env python3
"""Imprime WxH do formato atual do dispositivo v4l2 (ex.: 1920x1080).

Com --check-capture, retorna 0 se o dispositivo anuncia CAPTURE (há produtor)
e 1 caso contrário (ex.: v4l2loopback OUTPUT-only sem daemon conectado).
"""
import argparse
import fcntl
import os
import struct
import sys

VIDIOC_QUERYCAP = 0x80685600
VIDIOC_G_FMT = 0xC0D05604
BUF_TYPE_CAPTURE = 1
BUF_TYPE_OUTPUT = 2
V4L2_CAP_VIDEO_CAPTURE = 0x1


def query_caps(fd):
    buf = bytearray(104)
    fcntl.ioctl(fd, VIDIOC_QUERYCAP, buf)
    capabilities = struct.unpack_from("<I", buf, 84)[0]
    device_caps = struct.unpack_from("<I", buf, 88)[0]
    return capabilities, device_caps


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("dev", nargs="?", default="/dev/video10")
    parser.add_argument("--check-capture", action="store_true")
    args = parser.parse_args()

    fd = os.open(args.dev, os.O_RDWR)
    try:
        if args.check_capture:
            caps, devcaps = query_caps(fd)
            return 0 if (caps | devcaps) & V4L2_CAP_VIDEO_CAPTURE else 1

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
