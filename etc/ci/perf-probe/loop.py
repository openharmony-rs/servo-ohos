#!/usr/bin/env python3
"""Count the user instructions of a fixed piece of work in this process, a few times."""

import ctypes
import hashlib
import os
import platform
import struct

libc = ctypes.CDLL(None, use_errno=True)
number = {"x86_64": 298, "aarch64": 241}[platform.machine()]
# hardware event, instructions; disabled, inherit, exclude_kernel, exclude_hv
attr = struct.pack("IIQQQQQ", 0, 128, 1, 0, 0, 0, 1 | 2 | 1 << 5 | 1 << 6)
fd = libc.syscall(number, ctypes.create_string_buffer(attr.ljust(128, b"\0")), 0, -1, -1, 0)
if fd < 0:
    raise SystemExit(f"perf_event_open: {os.strerror(ctypes.get_errno())}")
data = bytes(64 << 20)
for _ in range(6):
    libc.ioctl(fd, 0x2403, 0)
    libc.ioctl(fd, 0x2400, 0)
    hashlib.sha256(data).digest()
    libc.ioctl(fd, 0x2401, 0)
    print(struct.unpack("Q", os.read(fd, 8))[0])
