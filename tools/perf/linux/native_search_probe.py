#!/usr/bin/env python3
"""Verify native search input by changing and restoring visible results in isolated X11."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from stage_runner import finish_process, read_runtime_log, sha256
from linux.summon_probe import X
from linux.stage_observer import x11_windows


def pixels(frame, width, left, top, right, bottom):
    return b"".join(frame[(row * width + left) * 4:(row * width + right) * 4]
                    for row in range(top, bottom))


def changed_pixels(before, after):
    return sum(any(abs(before[i+j] - after[i+j]) > 15 for j in range(3))
               for i in range(0, len(before), 4))


def save_frame(path, frame, width, height):
    rgb = bytearray(width * height * 3)
    rgb[0::3] = frame[2::4]
    rgb[1::3] = frame[1::4]
    rgb[2::3] = frame[0::4]
    path.write_bytes(f"P6\n{width} {height}\n255\n".encode() + rgb)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--search-x", type=int, required=True,
                        help="X11 window-local coordinate inside the search field")
    parser.add_argument("--search-y", type=int, required=True,
                        help="X11 window-local coordinate inside the search field")
    args = parser.parse_args()
    if not Path("/.dockerenv").is_file() or os.environ.get("XDG_SESSION_TYPE") != "x11":
        parser.error("requires an isolated Docker X11 display")
    args.out.mkdir()
    app = None
    start = time.monotonic_ns()
    result = {"artifact_sha256": sha256(args.exe), "events": [], "status": "fail"}

    def record(stage, **extra):
        result["events"].append({"event": stage, "elapsed_us": (time.monotonic_ns()-start)//1000, **extra})

    def xdotool(*arguments):
        result = subprocess.run(["xdotool", *map(str, arguments)], text=True,
                                capture_output=True, timeout=2, check=True)
        return result.stdout.strip()

    try:
        with tempfile.TemporaryDirectory(prefix="cbx-native-input-") as temporary:
            data = Path(temporary) / "data"
            events = data / "perf-events.tsv"
            display = X()
            with (args.out / "app.log").open("wb") as logfile:
                app = subprocess.Popen([args.exe, "--perf-stage", "F-search", "--data-dir", data,
                                        "--perf-hold-ms", "12000"], stdout=logfile, stderr=subprocess.STDOUT)
                try:
                    deadline = time.monotonic() + 6
                    while time.monotonic() < deadline and app.poll() is None:
                        rows = read_runtime_log(events, app.pid, partial=True)
                        owned = x11_windows(display, app.pid)
                        viewable = [xid for xid, (mapped, width, height) in owned.items()
                                    if mapped and width > 300 and height > 150]
                        ready = any(row["event"] == "search_applied" and row["detail"] == "matching_rows=1"
                                    for row in rows)
                        if ready and len(viewable) == 1:
                            break
                        time.sleep(.02)
                    else:
                        raise RuntimeError("initial search result or target PID-owned XID not available")
                    xid = viewable[0]
                    record("fixture_single_result", pid=app.pid, xid=xid)
                    rects = display.viewable_rects(app.pid)
                    if len(rects) != 1:
                        raise RuntimeError("exactly one PID-owned window is needed")
                    left, top, right, bottom = rects[0]
                    width, height = right-left, bottom-top

                    def capture(label):
                        if xid not in x11_windows(display, app.pid):
                            raise RuntimeError("target XID no longer belongs to the fixture")
                        raw = display.grab(left, top, width, height)
                        if len(raw) != width * height * 4:
                            raise RuntimeError("input fixture capture incomplete")
                        save_frame(args.out / f"{label}.ppm", raw, width, height)
                        record(label, sha256=hashlib.sha256(raw).hexdigest())
                        # Exclude the instrumentation corner, cursor, title bar and outer window border.
                        editor = pixels(raw, width, 30, 15, width-90, 70)
                        rows = pixels(raw, width, 15, 105, width-50, height-30)
                        return editor, rows

                    time.sleep(.4)
                    capture("initial")
                    xdotool("windowfocus", "--sync", xid)
                    xdotool("mousemove", "--window", xid, args.search_x, args.search_y, "click", 1)
                    xdotool("mousemove", 20, 20)
                    if int(xdotool("getwindowfocus")) != xid:
                        raise RuntimeError("focused XID does not belong to the candidate")
                    xdotool("key", "End")
                    time.sleep(.4)
                    before_editor, before_rows = capture("before")
                    time.sleep(.4)
                    _, control_rows = capture("no_input")
                    control_difference = changed_pixels(before_rows, control_rows)
                    if control_difference > 30:
                        raise RuntimeError(f"no-input history region changed by {control_difference} pixels")
                    record("keyboard_append_requested", key="z")
                    xdotool("key", "z")
                    time.sleep(.4)
                    absent_editor, absent_rows = capture("append")
                    time.sleep(.2)
                    _, stable_absent_rows = capture("append_stable")
                    editor_diff = changed_pixels(before_editor, absent_editor)
                    absent_diff = changed_pixels(before_rows, absent_rows)
                    stability_diff = changed_pixels(absent_rows, stable_absent_rows)
                    if editor_diff < 20 or absent_diff < 400 or stability_diff > 30:
                        raise RuntimeError("appending input did not stably change both editor and history result regions"
                                           f" ({editor_diff=}, {absent_diff=}, {stability_diff=})")
                    record("keyboard_restore_requested", key="BackSpace")
                    xdotool("key", "BackSpace")
                    time.sleep(.4)
                    restored_editor, restored_rows = capture("restore")
                    restored_diff = changed_pixels(before_rows, restored_rows)
                    editor_restored_diff = changed_pixels(before_editor, restored_editor)
                    if restored_diff > 30 or editor_restored_diff >= editor_diff / 2:
                        raise RuntimeError("backspace did not restore both the filtered list and editor"
                                           f" ({restored_diff=}, {editor_restored_diff=})")
                    result["status"] = "pass"
                    result["pixel_counts"] = {key: value for key, value in locals().copy().items()
                                              if key in ("control_difference", "editor_diff", "absent_diff",
                                                         "stability_diff", "restored_diff", "editor_restored_diff")}
                finally:
                    result["exit"] = finish_process(app)
                    if events.exists():
                        (args.out / events.name).write_bytes(events.read_bytes())
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        result["reason"] = str(error)
    finally:
        (args.out / "result.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    return 0 if result["status"] == "pass" else 1


if __name__ == "__main__":
    sys.exit(main())
