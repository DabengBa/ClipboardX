#!/usr/bin/env python3
"""Collect native window evidence in an isolated Linux desktop session."""

import argparse
import ctypes as C
import json
import os
from pathlib import Path
import re
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from probe_common import evaluate_frame_bgra, parse_hex_rgb
from stage_runner import read_runtime_log
from linux.summon_probe import X, XWindowAttributes


def x11_windows(display, pid):
    windows = {}
    for window in display.client_windows():
        if display.property_values(window, display.pid_atom, 6, 1) != [pid]:
            continue
        attrs = XWindowAttributes()
        if display.x11.XGetWindowAttributes(display.dpy, window, C.byref(attrs)):
            windows[window] = (attrs.map_state == 2, attrs.width, attrs.height)
    return windows


def x11_observe(args, emit, emitted):
    display = X()
    generations = {}
    baseline = display.grab(0, 0, 1280, 800)
    marker = parse_hex_rgb("#FF00AA")
    target_generation = 2 if args.stage == "H-rebuild" else 1
    target_window = None
    while Path(f"/proc/{args.pid}").exists():
        runtime = read_runtime_log(args.runtime, args.pid, partial=True)
        names = {event["event"] for event in runtime}
        windows = x11_windows(display, args.pid)
        mapped = {window: info for window, info in windows.items() if info[0]}
        active = [window for window, (_, width, height) in mapped.items() if width > 200 and height > 100]
        if active and 1 not in generations:
            generations[1] = active[0]
        if "rebuild_requested" in names and active and active[0] != generations.get(1):
            generations[2] = active[0]
        old = generations.get(1)
        if "hide_requested" in names and old and old not in mapped:
            emit("window_unmapped", f"xid={old};generation=1")
            if old not in windows:
                emit("window_destroyed", f"xid={old};generation=1")
        if args.stage == "H-capsule-off" and "capsule_observed" in names and not mapped:
            emit("window_unmapped", f"x11_owned_viewable_windows=0;pid={args.pid}")
        if args.stage == "H-capsule-on" and "capsule_observed" in names and mapped:
            emit("capsule_mapped", f"xids={','.join(str(window) for window in mapped)};pid={args.pid}")

        if args.stage.startswith("H-capsule"):
            if "finish" in names or "failure" in names:
                return
            time.sleep(.015)
            continue
        candidate = generations.get(target_generation)
        if candidate in active and candidate != target_window:
            target_window = candidate
            emit("window_mapped", f"xid={candidate};generation={target_generation}")
        if target_window in active and not emitted.intersection({"first_frame_valid", "probe_marker_frame"}) and not emitted.intersection(
            {"wrong_first_frame", "blank_or_skeleton_frame", "stale_or_wrong_frame"},
        ):
            rects = display.viewable_rects(args.pid)
            if len(rects) == 1:
                left, top, right, bottom = rects[0]
                width, height = right - left, bottom - top
                frame = display.grab(left, top, width, height)
                if frame and 0 <= left < right <= 1280 and 0 <= top < bottom <= 800 and baseline:
                    background = b"".join(baseline[(row * 1280 + left) * 4:(row * 1280 + right) * 4]
                                          for row in range(top, bottom))
                    check = evaluate_frame_bgra(background, frame, expected_rgb=marker,
                                                forbidden_rgb=parse_hex_rgb("#FF2200"),
                                                min_distinct_buckets=2, sample_step_pixels=2)
                    if check.verdict != "no_change":
                        if check.verdict == "valid":
                            name = "first_frame_valid" if args.stage == "E" else "probe_marker_frame"
                        else:
                            name = check.verdict
                        emit(name, f"xid={target_window};generation={target_generation};marker={check.observed_marker}")
        for event in runtime:
            if event["event"] == "input_received" and f"generation={target_generation}" in event["detail"]:
                emit("input_ready", f"runtime_key_receipt;{event['detail']}")
        if "finish" in names or "failure" in names:
            return
        time.sleep(.015)


class WaylandReceipts:
    def __init__(self, emit):
        self.emit = emit
        self.first_surface = None
        self.second_surface = None
        self.first_destroyed = False
        self.old_buffers = set()
        self.shm_buffers = set()
        self.pending_buffers = set()
        self.deleted_buffers = set()
        self.surface_acknowledged = False

    def consume(self, line):
        shm_created = re.search(r"wl_shm_pool@\d+\.create_buffer\(new id wl_buffer@(\d+),", line)
        if shm_created and not self.first_destroyed:
            self.shm_buffers.add(int(shm_created[1]))
        created = re.search(r"\.get_xdg_surface\(new id xdg_surface@\d+, wl_surface@(\d+)\)", line)
        if created:
            surface = int(created[1])
            if self.first_surface is None:
                self.first_surface = surface
            elif self.first_destroyed and self.second_surface is None:
                self.second_surface = surface
        attached = re.search(r"wl_surface@(\d+)\.attach\(wl_buffer@(\d+),", line)
        if attached:
            surface, buffer_id = map(int, attached.groups())
            if surface == self.first_surface and not self.first_destroyed:
                self.old_buffers.add(buffer_id)
                self.deleted_buffers.discard(buffer_id)
                self.emit("wayland_buffer_attach_1", line.strip())
            elif surface == self.second_surface:
                self.emit("wayland_buffer_attach_2", line.strip())
        destroyed = re.search(r"wl_(surface|buffer)@(\d+)\.destroy\(\)", line)
        if destroyed:
            kind, object_id = destroyed[1], int(destroyed[2])
            if kind == "surface" and object_id == self.first_surface:
                self.first_destroyed = True
            if kind == "buffer" and object_id in self.old_buffers - self.deleted_buffers:
                self.pending_buffers.add(object_id)
        acknowledged = re.search(r"wl_display@\d+\.delete_id\((\d+)\)", line)
        if acknowledged:
            object_id = int(acknowledged[1])
            if self.first_destroyed and not self.surface_acknowledged and object_id == self.first_surface:
                self.surface_acknowledged = True
                self.emit("window_destroyed", f"wl_surface={object_id};generation=1;delete_id=true")
            if object_id in self.pending_buffers:
                self.pending_buffers.remove(object_id)
                self.deleted_buffers.add(object_id)
            if self.surface_acknowledged and self.old_buffers and self.deleted_buffers == self.old_buffers:
                buffers = ",".join(map(str, sorted(self.old_buffers)))
                kind = "wl_shm_buffer_ids" if self.old_buffers <= self.shm_buffers else "wl_buffer_ids"
                self.emit("resource_released", f"{kind}={buffers};generation=1;delete_id=true")


def complete_log_lines(path, offset):
    with path.open("rb") as log:
        log.seek(offset)
        complete, newline, _ = log.read().rpartition(b"\n")
    return complete.decode(errors="replace").splitlines(), offset + len(complete) + len(newline)


def wayland_observe(args, emit):
    receipts = WaylandReceipts(emit)
    offset = 0
    while Path(f"/proc/{args.pid}").exists():
        if not args.app_log.exists():
            time.sleep(.01)
            continue
        lines, offset = complete_log_lines(args.app_log, offset)
        for line in lines:
            receipts.consume(line)
        time.sleep(.015)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pid", type=int)
    parser.add_argument("stage")
    parser.add_argument("output", type=Path)
    parser.add_argument("launched_ns", type=int)
    parser.add_argument("runtime", type=Path)
    parser.add_argument("app_log", type=Path)
    args = parser.parse_args()
    if not Path("/.dockerenv").is_file():
        parser.error("native Linux observer requires an isolated Docker display")
    events = []
    emitted = set()

    def emit(name, detail):
        if name in emitted:
            return
        emitted.add(name)
        elapsed = (time.monotonic_ns() - args.launched_ns) // 1000
        events.append({"elapsed_us": elapsed, "event": name, "detail": detail})

    try:
        if os.environ.get("XDG_SESSION_TYPE") == "wayland":
            wayland_observe(args, emit)
        else:
            x11_observe(args, emit, emitted)
    finally:
        args.output.write_text(json.dumps({"pid": args.pid, "stage": args.stage, "events": events}),
                               encoding="utf-8")


if __name__ == "__main__":
    main()
