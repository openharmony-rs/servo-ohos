#!/usr/bin/env python3
"""Count user instructions of servoshell while it loads one page, per thread class.

usage: phasecount.py SERVOSHELL URL --runs N --done JS_EXPR [--out FILE] [-- servoshell args]

servoshell starts on about:blank with a WebDriver server. One counter per existing thread
(inherited by the threads it creates) is enabled around the navigation and read once the
page says it is done. A second counter covers the whole process from exec.
"""

import argparse
import ctypes
import json
import os
import platform
import re
import shutil
import signal
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request

libc = ctypes.CDLL(None, use_errno=True)
SYS_PERF_EVENT_OPEN = {"x86_64": 298, "aarch64": 241}[platform.machine()]
PERF_TYPE_HARDWARE = 0
PERF_COUNT_HW_INSTRUCTIONS = 1
ENABLE, DISABLE = 0x2400, 0x2401
# disabled, inherit, exclude_kernel, exclude_hv
FLAGS = 1 | 2 | 1 << 5 | 1 << 6
# total time enabled and running, to notice a multiplexed counter
READ_FORMAT = 1 | 2


def perf_open(tid, disabled=True):
    flags = FLAGS if disabled else FLAGS & ~1
    attr = struct.pack("IIQQQQQ", PERF_TYPE_HARDWARE, 128, PERF_COUNT_HW_INSTRUCTIONS, 0, 0, READ_FORMAT, flags)
    attr = ctypes.create_string_buffer(attr.ljust(128, b"\0"))
    fd = libc.syscall(SYS_PERF_EVENT_OPEN, attr, tid, -1, -1, 0)
    if fd < 0:
        raise OSError(ctypes.get_errno(), f"perf_event_open for {tid}: {os.strerror(ctypes.get_errno())}")
    return fd


def perf_read(fd):
    value, enabled, running = struct.unpack("QQQ", os.read(fd, 24))
    return value, enabled == running


def threads(pid):
    found = {}
    for tid in os.listdir(f"/proc/{pid}/task"):
        try:
            found[int(tid)] = open(f"/proc/{pid}/task/{tid}/comm").read().strip()
        except OSError:
            pass
    return found


def thread_class(name):
    return re.sub(r"[#-]?\d+$", "", name) or name


def wd(port, method, path, body=None, timeout=120):
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}{path}", data=data, method=method, headers={"Content-Type": "application/json"}
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return json.loads(response.read() or b"{}")


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


WAIT = """
const done = arguments[arguments.length - 1];
const ready = () => { try { return %s; } catch (e) { return false; } };
const started = performance.now();
const poll = () => {
  if (ready()) {
    requestAnimationFrame(() => requestAnimationFrame(() => done(performance.now())));
  } else if (performance.now() - started > 60000) {
    done(-1);
  } else {
    requestAnimationFrame(poll);
  }
};
poll();
"""

METRICS = """
const done = arguments[arguments.length - 1];
const out = {};
for (const e of performance.getEntriesByType("paint")) out[e.name] = e.startTime;
out.elements = document.querySelectorAll("*").length;
out.lines = window.agentUiHarness ? window.agentUiHarness.lines : undefined;
try {
  new PerformanceObserver((list) => {
    const entries = list.getEntries();
    out.lcp = entries.length ? entries[entries.length - 1].startTime : null;
    done(out);
  }).observe({ type: "largest-contentful-paint", buffered: true });
  setTimeout(() => done(out), 500);
} catch (e) {
  out.lcp_error = String(e);
  done(out);
}
"""


def one(args, index):
    port = free_port()
    config = tempfile.mkdtemp(prefix="phasecount-")
    command = [args.servoshell, "--headless", f"--webdriver={port}", f"--config-dir={config}", "--window-size=438x944"]
    command += args.extra + ["about:blank"]
    env = dict(os.environ, **dict(item.split("=", 1) for item in args.env))
    # The shell stops itself before it becomes servoshell, so that the counter covers all of it.
    child = subprocess.Popen(
        ["/bin/sh", "-c", 'kill -STOP $$; exec "$@"', "sh"] + command,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    record = {}
    fds = {}
    try:
        os.waitpid(child.pid, os.WUNTRACED)
        whole = perf_open(child.pid, disabled=False)
        os.kill(child.pid, signal.SIGCONT)
        deadline = time.monotonic() + 30
        while True:
            try:
                wd(port, "GET", "/status", timeout=2)
                break
            except Exception:
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.05)
        session = "/session/" + wd(port, "POST", "/session", {"capabilities": {}})["value"]["sessionId"]
        wd(port, "POST", session + "/timeouts", {"script": 90000})
        time.sleep(args.settle)
        record["startup"] = perf_read(whole)[0]

        names = {}
        while True:
            now = threads(child.pid)
            new = [tid for tid in now if tid not in fds]
            if not new:
                break
            for tid in new:
                try:
                    fds[tid] = perf_open(tid)
                    names[tid] = now[tid]
                except OSError:
                    pass
        for fd in fds.values():
            libc.ioctl(fd, ENABLE, 0)
        started = time.monotonic()
        wd(port, "POST", session + "/url", {"url": args.url})
        record["done_ms"] = wd(port, "POST", session + "/execute/async", {"script": WAIT % args.done, "args": []})[
            "value"
        ]
        time.sleep(args.quiet)
        for fd in fds.values():
            libc.ioctl(fd, DISABLE, 0)
        record["wall_s"] = time.monotonic() - started
        record["whole"] = perf_read(whole)[0]
        classes = {}
        clean = True
        for tid, fd in fds.items():
            value, ok = perf_read(fd)
            clean &= ok
            key = thread_class(names[tid])
            classes[key] = classes.get(key, 0) + value
        record["threads"] = len(fds)
        record["not_multiplexed"] = clean
        record["classes"] = dict(sorted(classes.items(), key=lambda item: -item[1]))
        record["load"] = sum(classes.values())
        record["page"] = wd(port, "POST", session + "/execute/async", {"script": METRICS, "args": []})["value"]
    except Exception as error:
        record["error"] = repr(error)
    finally:
        child.kill()
        child.wait()
        for fd in fds.values():
            os.close(fd)
        shutil.rmtree(config, ignore_errors=True)
    return record


def spread(values):
    middle = statistics.median(values)
    return middle, 100 * (max(values) - min(values)) / middle, 100 * statistics.pstdev(values) / statistics.mean(values)


def main():
    argv = sys.argv[1:]
    split = argv.index("--") if "--" in argv else len(argv)
    parser = argparse.ArgumentParser()
    parser.add_argument("servoshell")
    parser.add_argument("url")
    parser.add_argument("--runs", type=int, default=10)
    parser.add_argument("--done", default='document.readyState === "complete"')
    parser.add_argument("--settle", type=float, default=1.0)
    parser.add_argument("--quiet", type=float, default=0.0, help="seconds to keep counting after the page is done")
    parser.add_argument("--env", action="append", default=[])
    parser.add_argument("--exclude", default="llvmpipe", help="thread classes left out of the `servo` sum (regex)")
    parser.add_argument("--out")
    args = parser.parse_args(argv[:split])
    args.extra = argv[split + 1 :]

    records = [one(args, index) for index in range(args.runs)]
    good = [r for r in records if "error" not in r and r["done_ms"] >= 0]
    for r in good:
        r["servo"] = sum(v for k, v in r["classes"].items() if not re.search(args.exclude, k))
    summary = {"runs": len(records), "good": len(good), "errors": [r["error"] for r in records if "error" in r]}
    if good:
        for key in ("startup", "whole", "load", "servo", "done_ms"):
            summary[key] = dict(zip(("median", "range_pct", "cv_pct"), spread([r[key] for r in good])))
        names = sorted({k for r in good for k in r["classes"]}, key=lambda k: -good[0]["classes"].get(k, 0))
        summary["classes"] = {
            k: dict(zip(("median", "range_pct", "cv_pct"), spread([r["classes"].get(k, 0) or 1 for r in good])))
            for k in names[:12]
        }
        summary["page"] = {k: v for k, v in good[0]["page"].items() if k != "lines"}
        summary["not_multiplexed"] = all(r["not_multiplexed"] for r in good)
    if args.out:
        with open(args.out, "w") as f:
            json.dump({"args": vars(args), "summary": summary, "records": records}, f, indent=1)
    json.dump(summary, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
