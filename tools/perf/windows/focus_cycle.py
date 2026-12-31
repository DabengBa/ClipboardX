"""Check native and GPUI focus on a private Windows desktop (pywin32, perf-probe build)."""

import argparse
import ctypes as ct
from ctypes import wintypes as wt
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import subprocess
import time
import uuid

import win32event
import win32process
import win32service


class GuiThreadInfo(ct.Structure):
    _fields_ = [
        ("size", wt.DWORD),
        ("flags", wt.DWORD),
        ("active", wt.HWND),
        ("focus", wt.HWND),
        ("capture", wt.HWND),
        ("menu", wt.HWND),
        ("move", wt.HWND),
        ("caret", wt.HWND),
        ("rect", wt.RECT),
    ]


def events(path):
    if not path.exists():
        return []
    # Ignore the last record until its terminating newline has been flushed.
    return [line.split("\t") for line in path.read_text().split("\n")[1:-1]]


def observe(exe, directory, mode, name):
    user = ct.WinDLL("user32", use_last_error=True)
    start = win32process.STARTUPINFO()
    start.lpDesktop = name
    args = [str(exe), "--data-dir", str(directory), "--perf-stage", "F-focus",
            "--perf-hold-ms", "600"]
    proc, thread, pid, tid = win32process.CreateProcess(
        str(exe), subprocess.list2cmdline(args), None, None, False, 0,
        dict(os.environ, CBX_PERF_RENDERER=mode), None, start,
    )
    thread.Close()
    path = directory / "perf-events.tsv"
    released, acquired = set(), set()
    samples = []
    try:
        deadline = time.monotonic() + 45
        while win32event.WaitForSingleObject(proc, 20) != win32event.WAIT_OBJECT_0:
            if time.monotonic() > deadline:
                raise TimeoutError(mode)
            rows = events(path)
            if not rows or rows[-1][2] not in ("hide", "awake"):
                continue
            info = GuiThreadInfo()
            info.size = ct.sizeof(info)
            if not user.GetGUIThreadInfo(tid, ct.byref(info)):
                continue
            cycle = sum(row[2] == "hide" for row in rows)
            marker = rows[-1][2]
            visible = bool(info.active and user.IsWindowVisible(wt.HWND(info.active)))
            sample = [cycle, marker, bool(info.active), visible, bool(info.focus)]
            if not samples or samples[-1] != sample:
                samples.append(sample)
            if marker == "hide" and not info.focus and not visible:
                released.add(cycle)
            if marker == "awake" and visible and info.focus == info.active:
                acquired.add(cycle)
        code = win32process.GetExitCodeProcess(proc)
    finally:
        if win32event.WaitForSingleObject(proc, 0) != win32event.WAIT_OBJECT_0:
            win32process.TerminateProcess(proc, 1)
            win32event.WaitForSingleObject(proc, 5000)
        proc.Close()
    rows = events(path)
    order = ["hide", "focus_released", "wake", "promotion_returned",
             "wake_frame", "focus_acquired", "awake"]
    valid = (code == 0 and bool(rows) and rows[-1][2] == "finish"
             and all(int(row[1]) == pid for row in rows)
             and [row[2] for row in rows if row[2] in order] == order * 5
             and released == acquired == set(range(1, 6)))
    return dict(mode=mode, pid=pid, code=code, passed=valid, samples=samples)


def run(desktop, name, exe, out):
    desktop.SetThreadDesktop()
    return [observe(exe, out / mode, mode, name) for mode in ("cpu", "gpu", "auto")]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    exe = args.exe.resolve(strict=True)
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    sha = hashlib.sha256(exe.read_bytes()).hexdigest()
    name = "cbx-focus-" + uuid.uuid4().hex
    desktop = win32service.CreateDesktop(name, 0, 0x01FF, None)
    try:
        with ThreadPoolExecutor(max_workers=1) as pool:
            results = pool.submit(run, desktop, name, exe, out).result()
    finally:
        desktop.CloseDesktop()
    if hashlib.sha256(exe.read_bytes()).hexdigest() != sha:
        raise RuntimeError("Executable changed during the probe")
    (out / "focus.json").write_text(json.dumps(dict(sha256=sha, results=results), indent=2))
    return 0 if all(item["passed"] for item in results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
