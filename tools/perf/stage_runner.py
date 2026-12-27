#!/usr/bin/env python3
"""Run the same feature-gated Release binary through alternating stage pairs.

Supply the frozen executable, its SHA-256, Cargo.lock, and a Release build
context with toolchain, target, device, and display. Use a new output directory.

For example, run the isolated Linux sessions with:
  bash tools/perf/linux/run_stages.sh EXE OUT FULL_HEAD_SHA --rounds 5

For a standalone Darwin 300-second diagnostic, use:
  python3 tools/perf/stage_runner.py --exe EXE --out OUT --git-sha SOURCE_ID \\
    --artifact-sha256 SHA256 --cargo-lock Cargo.lock --build-context CONTEXT_JSON \\
    --stage H-destroy --hide-hold-ms 309000

Use an external observer for window/renderer receipts and a platform collector
for counters absent from the default sampler. A standalone run is diagnostic.
"""

from __future__ import annotations

import argparse
import csv
from dataclasses import asdict, dataclass
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import time

from stage_metrics import counters
from stage_stats import paired_summary

HEADER = "elapsed_us\tpid\tevent\tdetail"
HIDDEN_CHECKPOINTS = (1, 10, 60, 300)
HIDDEN_SAMPLE_MARGIN_MS = 50
HIDDEN_STAGES = {"H-retain", "H-destroy", "H-rebuild"}
RENDERER_ENV = {"GPUI_LINUX_RENDERER", "GPUI_WGPU_BACKENDS", "VK_DRIVER_FILES", "VK_ICD_FILENAMES",
                "ZED_DEVICE_ID"}
STAGE_EVENTS = {
    "B-empty": {"host_ready"},
    "B-40": {"host_ready"},
    "B-51": {"host_ready"},
    "C-listener": {"host_ready", "listener_started"},
    "C-tray": {"host_ready", "tray_created"},
    "C-both": {"host_ready", "listener_started", "tray_created"},
    "D": {"host_ready", "gpui_ready"},
    "E": {"gpui_ready", "window_created", "frame_callback"},
    "F": {"window_created", "frame_callback"},
    "F-search": {"window_created", "frame_callback", "search_applied"},
    "G-image-baseline": {"window_created", "frame_callback"},
    "G-glyph": {"window_created", "frame_callback"},
    "G-image": {"window_created", "frame_callback", "image_cache_loaded"},
    "G-preview": {"window_created", "frame_callback", "image_cache_loaded"},
    "H-retain": {"window_created", "hide_requested", "visibility_call_accepted", "window_entity_retained",
                 "resource_release_requested", "cache_entries_drained"},
    "H-destroy": {"window_created", "hide_requested", "window_remove_requested", "window_entity_removed", "resource_release_requested", "cache_entries_drained"},
    "H-rebuild": {"hide_requested", "window_remove_requested", "window_entity_removed", "rebuild_requested",
                  "resource_release_requested", "cache_entries_drained", "window_created", "frame_callback"},
    "H-capsule-off": {"capsule_observed"},
    "H-capsule-on": {"capsule_observed"},
}
VISUAL_EVENTS = {"window_mapped", "first_frame_valid", "input_ready"}
HISTORY_VISUAL_STAGES = {"F", "F-search", "G-glyph", "G-image-baseline", "G-image",
                         "G-preview", "H-rebuild"}
EXTERNAL_EVENTS = {
    "E": VISUAL_EVENTS, "F": VISUAL_EVENTS, "F-search": VISUAL_EVENTS, "G-glyph": VISUAL_EVENTS,
    "G-image-baseline": VISUAL_EVENTS,
    "G-image": VISUAL_EVENTS, "G-preview": VISUAL_EVENTS,
    "H-retain": {"window_unmapped", "resource_released"},
    "H-destroy": {"window_destroyed", "resource_released"},
    "H-rebuild": VISUAL_EVENTS | {"window_destroyed", "resource_released"},
    "H-capsule-off": {"window_unmapped"}, "H-capsule-on": {"capsule_mapped"},
}
BAD_EVENTS = {"lost_toggle", "no_change", "white_frame", "skeleton_frame", "wrong_first_frame",
              "blank_or_skeleton_frame", "stale_or_wrong_frame", "timeout", "wrong_input",
              "unverified_first_frame", "unmapped", "observer_failure"}
LISTENERS = {"C-listener", "C-both"}
PRIMARY_COUNTERS = {
    "Linux": {"Pss_Anon_kib", "Pss_kib", "vm_swap_kib", "major_faults", "fd", "threads", "mappings"},
    "Windows": {"private_bytes", "working_set_bytes"},
    "Darwin": {"physical_footprint_bytes", "compressed_bytes", "pageins"},
}
BUDGET_COUNTERS = {
    "Linux": {"gpu_bytes"},
    "Windows": {"gpu_dedicated_bytes", "etw_hard_faults"},
    "Darwin": {"gpu_bytes"},
}


@dataclass(frozen=True)
class Profile:
    name: str
    env: dict[str, str]
    expected: str = ""


DEFAULT_PROFILE = Profile("session-default", {})


@dataclass(frozen=True)
class Comparison:
    name: str
    control: str
    candidate: str
    control_profile: Profile = DEFAULT_PROFILE
    candidate_profile: Profile = DEFAULT_PROFILE


MATRIX = (
    Comparison("host", "A", "B-empty"),
    Comparison("history-40", "B-empty", "B-40"),
    Comparison("history-51", "B-empty", "B-51"),
    Comparison("listener", "B-51", "C-listener"),
    Comparison("tray", "B-51", "C-tray"),
    Comparison("listener-and-tray", "B-51", "C-both"),
    Comparison("gpui", "B-51", "D"),
    Comparison("empty-window", "D", "E"),
    Comparison("history-view", "E", "F"),
    Comparison("history-search", "F", "F-search"),
    Comparison("glyph", "F", "G-glyph"),
    Comparison("image", "G-image-baseline", "G-image"),
    Comparison("preview", "G-image", "G-preview"),
    Comparison("hide-retain", "G-image", "H-retain"),
    Comparison("hide-destroy", "H-retain", "H-destroy"),
    Comparison("hide-rebuild", "H-destroy", "H-rebuild"),
    Comparison("capsule", "H-capsule-off", "H-capsule-on"),
)


def monotonic_ns():
    if sys.platform == "darwin":
        return time.clock_gettime_ns(time.CLOCK_MONOTONIC)
    return time.monotonic_ns()


def monotonic_seconds():
    return monotonic_ns() / 1_000_000_000


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def runtime_rows(content, pid):
    fields = content.splitlines()
    if not fields or fields[0] != HEADER:
        raise ValueError("missing or invalid stage event header")
    events = []
    previous = -1
    for row in csv.reader(fields[1:], delimiter="\t", quoting=csv.QUOTE_NONE):
        if len(row) != 4:
            raise ValueError(f"malformed stage event {row!r}")
        uptime, owner, name, detail = row
        elapsed = int(uptime)
        if int(owner) != pid or elapsed < 0 or elapsed < previous or not name:
            raise ValueError("stage event has invalid PID, event name, or monotonic time")
        events.append({"elapsed_us": elapsed, "pid": pid, "event": name, "detail": detail})
        previous = elapsed
    return events


def read_runtime_log(path, pid, partial=False):
    if not path.exists():
        return []
    content = path.read_text(encoding="utf-8")
    if partial and not content.endswith("\n"):
        content = content.rpartition("\n")[0]
    return runtime_rows(content, pid) if content else []


def detail_fields(row):
    return dict(item.split("=", 1) for item in row["detail"].split(";") if "=" in item)


def validate_runtime(stage, events, code):
    names = [row["event"] for row in events]
    if not names or names[0] != "start":
        return "missing_start"
    if detail_fields(events[0]).get("stage") != stage:
        return "runtime_stage_mismatch"
    failure = next((name for name in names if name in BAD_EVENTS or name == "failure"), None)
    if failure:
        return failure
    if code != 0:
        return f"candidate_exit_{code}"
    if names.count("ready") != 1 or names.count("start") != 1 or names[-1] != "finish":
        return "missing_or_duplicate_runtime_receipt"
    if names.count("finish") != 1:
        return "duplicate_finish"
    missing = STAGE_EVENTS.get(stage, set()) - set(names)
    if missing:
        return "missing_runtime_events:" + ",".join(sorted(missing))
    generations = {}
    for row in events:
        generations.setdefault(row["event"], []).append(detail_fields(row))
    if stage == "G-preview" and not any(row.get("full_resolution") == "true"
                                       for row in generations["image_cache_loaded"]):
        return "missing_full_resolution_cache"
    if stage in HIDDEN_STAGES:
        if not any(row.get("count", "0").isdecimal() and int(row["count"]) > 0
                   for row in generations["cache_entries_drained"]):
            return "no_cache_entry_drained"
    if stage == "H-rebuild":
        for key in ("window_created", "frame_callback"):
            if [row.get("generation") for row in generations[key]] != ["1", "2"]:
                return "missing_second_window_generation:" + key
        lifecycle = [(row["event"], detail_fields(row).get("generation")) for row in events]
        ordered = [("window_created", "1"), ("window_entity_removed", "1"),
                   ("rebuild_requested", "2"), ("window_created", "2"), ("frame_callback", "2")]
        try:
            positions = [lifecycle.index(item) for item in ordered]
        except ValueError:
            return "incomplete_rebuild_lifecycle"
        if positions != sorted(positions):
            return "wrong_rebuild_lifecycle_order"
    if stage.startswith("H-capsule"):
        expected = "true" if stage.endswith("-on") else "false"
        if not any(row.get("enabled") == expected for row in generations["capsule_observed"]):
            return "capsule_state_mismatch"
    return ""


def observed_rows(path, pid, stage, span_us):
    if not path.exists():
        return []
    payload = json.loads(path.read_text(encoding="utf-8"))
    if payload["pid"] != pid or payload["stage"] != stage:
        raise ValueError("observer output belongs to a different attempt")
    events = payload["events"]
    previous = -1
    for row in events:
        elapsed = row.get("elapsed_us")
        if type(elapsed) is not int or not previous <= elapsed <= span_us or elapsed < 0:
            raise ValueError("observer generated invalid elapsed timestamps")
        if not isinstance(row.get("event"), str) or not isinstance(row.get("detail"), str):
            raise ValueError("observer needs event name and human-verifiable evidence detail")
        if not row["detail"]:
            raise ValueError("observer event has no evidence detail")
        previous = elapsed
    return events


def verify_observation(stage, rows, expected_backend):
    names = [row["event"] for row in rows]
    bad = next((name for name in names if name in BAD_EVENTS), "")
    if bad:
        return "fail", bad
    required = EXTERNAL_EVENTS.get(stage, set())
    eligible = rows
    if stage == "H-rebuild":
        destroyed = next((row["elapsed_us"] for row in rows if row["event"] == "window_destroyed"
                          and detail_fields(row).get("generation") == "1"), None)
        eligible = [row for row in rows if row["event"] not in VISUAL_EVENTS and row["event"] != "window_destroyed"
                    or row["event"] == "window_destroyed" and detail_fields(row).get("generation") == "1"
                    or row["event"] in VISUAL_EVENTS and destroyed is not None and row["elapsed_us"] > destroyed
                    and detail_fields(row).get("generation") == "2"]
    if stage in HISTORY_VISUAL_STAGES:
        eligible = [row for row in eligible if row["event"] != "first_frame_valid"
                    or detail_fields(row).get("rows_verified") == "true"]
    missing = required - {row["event"] for row in eligible}
    renderer_receipts = {detail_fields(row).get("backend") for row in rows
                         if row["event"] == "renderer_verified"}
    if expected_backend and renderer_receipts != {expected_backend}:
        missing = missing | {"renderer_verified:" + expected_backend}
    if missing:
        return "blocked", "unverified_external_events:" + ",".join(sorted(missing))
    if VISUAL_EVENTS <= required:
        times = {name: next(row["elapsed_us"] for row in eligible if row["event"] == name)
                 for name in VISUAL_EVENTS}
        if not times["window_mapped"] <= times["first_frame_valid"] <= times["input_ready"]:
            return "fail", "invalid_visual_receipt_order"
    return "pass", ""


def listener_allowed(args):
    display = os.environ.get("DISPLAY", "")
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    wayland = os.environ.get("WAYLAND_DISPLAY")
    isolated_wayland = bool(runtime and wayland and
                            (Path(runtime) / wayland).is_relative_to(Path(runtime)) and
                            Path(wayland).name == wayland and not display)
    return (args.isolated_linux_listener and sys.platform.startswith("linux") and
            Path("/.dockerenv").is_file() and (display.startswith(":") or isolated_wayland))


def finish_process(process):
    if process is None:
        return None
    try:
        return process.wait(timeout=1)
    except subprocess.TimeoutExpired:
        process.terminate()
    try:
        return process.wait(timeout=2)
    except subprocess.TimeoutExpired:
        process.kill()
        return process.wait(timeout=4)


def hidden_checkpoints(hold_ms):
    return tuple(delay for delay in HIDDEN_CHECKPOINTS if delay * 1000 + HIDDEN_SAMPLE_MARGIN_MS < hold_ms)


def expected_sample_labels(stage, hide_hold_ms):
    labels = {"ready"}
    if stage in HIDDEN_STAGES:
        labels.update(f"hidden_{delay}s" for delay in hidden_checkpoints(hide_hold_ms))
    return labels


def missing_sample_counters(record, labels, required):
    return {label: {name for name in required if type(record["samples"].get(label, {}).get(name)) is not int}
            for label in labels}


def timed_samples(path, app, args, record, stage, launched):
    sampled = set()
    errors = []
    hide_observed_at = None
    deadline = launched + args.stage_timeout + (args.hide_hold_ms / 1000 if stage in HIDDEN_STAGES else 0)
    while app.poll() is None and monotonic_seconds() < deadline:
        now = monotonic_seconds()
        current = read_runtime_log(path, app.pid, partial=True)
        first_hide = next((row for row in current if row["event"] == "hide_requested"), None)
        phases = []
        ready = any(row["event"] == "ready" for row in current)
        if ready and (first_hide is None or stage not in HIDDEN_STAGES):
            phases.append(("ready", None))
        if first_hide and stage in HIDDEN_STAGES:
            if hide_observed_at is None:
                hide_observed_at = now
                record["hide_observed_us"] = round((now - launched) * 1_000_000)
            if not any(row["event"] in {"rebuild_requested", "finish", "failure"} for row in current):
                phases.extend((f"hidden_{delay}s", hide_observed_at + delay)
                              for delay in hidden_checkpoints(args.hide_hold_ms))
        for label, due in phases:
            if label in sampled or (due is not None and now < due):
                continue
            sampled.add(label)
            try:
                record["samples"][label] = counters(app.pid, args.collector)
                record["sample_observed_us"][label] = round((now - launched) * 1_000_000)
            except (OSError, ValueError, subprocess.SubprocessError) as error:
                errors.append(f"{label}: {error}")
        time.sleep(.02)
    return errors, app.poll() is None


def run_stage(args, directory, stage, profile, shared):
    directory.mkdir()
    record = dict(shared, stage=stage, profile=asdict(profile), status="blocked",
                  reason="", runtime_valid=False, samples={}, sample_observed_us={}, events=[], observed=[], pid=None,
                  exit=None, started_utc=datetime.now(timezone.utc).isoformat())
    if stage in LISTENERS and not listener_allowed(args):
        record["reason"] = "blocked:listener_requires_isolated_docker_display"
        write_json(directory / "attempt.json", record)
        return record
    with tempfile.TemporaryDirectory(prefix="cbx-perf-") as temporary:
        work = Path(temporary)
        data = work / "data"
        runtime_log = data / "perf-events.tsv"
        observation = work / "observation.json"
        environment = os.environ | profile.env
        hold = args.hide_hold_ms if stage in HIDDEN_STAGES else args.hold_ms
        command = [str(args.exe), "--perf-stage", stage, "--data-dir", str(data),
                   "--perf-hold-ms", str(hold)]
        if stage in LISTENERS:
            command.append("--perf-isolated-listener")
        app = observer = None
        timed_out = False
        try:
            with (work / "app.log").open("wb") as log, (work / "observer.log").open("wb") as observer_log:
                launch_ns = monotonic_ns()
                launched = launch_ns / 1_000_000_000
                app = subprocess.Popen(command, env=environment, stdout=log, stderr=subprocess.STDOUT)
                record["pid"] = app.pid
                if args.observer and stage in EXTERNAL_EVENTS:
                    observer = subprocess.Popen(
                        [*args.observer, str(app.pid), stage, str(observation), str(launch_ns), str(runtime_log), str(work / "app.log")],
                        env=environment, stdout=observer_log, stderr=subprocess.STDOUT,
                    )
                record["sample_errors"], timed_out = timed_samples(
                    runtime_log, app, args, record, stage, launched,
                )
                record["exit"] = finish_process(app)
                record["observer_exit"] = finish_process(observer)
                record["events"] = read_runtime_log(runtime_log, app.pid)
                record["observed"] = observed_rows(observation, app.pid, stage,
                                                   round((monotonic_seconds() - launched) * 1_000_000))
            reason = validate_runtime(stage, record["events"], record["exit"])
            if timed_out:
                reason = "stage_timeout" + (":" + reason if reason else "")
            record["runtime_valid"] = not reason
            if not reason and observer and record["observer_exit"] != 0:
                reason = f"observer_exit_{record['observer_exit']}"
            if reason:
                record.update(status="fail", reason=reason)
            else:
                record["status"], record["reason"] = verify_observation(
                    stage, record["observed"],
                    profile.expected,
                )
                expected = expected_sample_labels(stage, args.hide_hold_ms)
                needed = PRIMARY_COUNTERS.get(platform.system(), set())
                missing = missing_sample_counters(record, expected, needed)
                metric_errors = sorted(label for label in expected if label not in record["samples"] or missing[label])
                if metric_errors:
                    record["missing_sample_labels"] = metric_errors
                    if record["status"] == "pass":
                        record.update(status="blocked", reason="missing_required_process_metrics")
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
            record.update(status="fail", reason=f"probe_error:{error}")
        finally:
            finish_process(observer)
            finish_process(app)
            for source in (runtime_log, observation, work / "app.log", work / "observer.log"):
                if source.is_file():
                    shutil.copyfile(source, directory / source.name)
            write_json(directory / "attempt.json", record)
    return record


def renderer_pair(path):
    if path is None:
        return ()
    profiles = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(profiles, list) or len(profiles) != 2:
        raise ValueError("renderer pair requires exactly two profiles")
    control, candidate = (Profile(**item) for item in profiles)
    if control.expected == candidate.expected or not control.expected or not candidate.expected:
        raise ValueError("renderer pair requires distinct expected renderer identities")
    if control.env == candidate.env:
        raise ValueError("renderer pair requires distinct renderer settings")
    for profile in (control, candidate):
        if any(key not in RENDERER_ENV
               or type(value) is not str for key, value in profile.env.items()):
            raise ValueError("renderer profile may only set renderer environment variables")
    return (Comparison("renderer", "G-preview", "G-preview", control, candidate),)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--exe", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path, help="New evidence directory")
    parser.add_argument("--git-sha", required=True)
    parser.add_argument("--artifact-sha256", required=True)
    parser.add_argument("--cargo-lock", required=True, type=Path)
    parser.add_argument("--build-context", required=True, type=Path,
                        help="JSON with toolchain, target, Release profile, display and device fingerprint")
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--hold-ms", type=int, default=1000)
    parser.add_argument("--hide-hold-ms", type=int, default=309000 if platform.system() == "Darwin" else 300500,
                        help="Hidden dwell in milliseconds (default: %(default)s)")
    parser.add_argument("--stage-timeout", type=float, default=20)
    parser.add_argument("--comparison", action="append", help="Run only the named pair; repeatable")
    parser.add_argument("--stage", choices=sorted({"A"} | set(STAGE_EVENTS)),
                        help="Run one unpaired diagnostic stage")
    parser.add_argument("--renderer-pair", type=Path)
    parser.add_argument("--isolated-linux-listener", action="store_true")
    parser.add_argument("--observer", nargs="+", help="Prefix; receives PID, stage, JSON output, launch monotonic ns, runtime event path, application log path")
    parser.add_argument("--collector", nargs="+", help="Command prefix; receives PID; stdout is JSON counters")
    args = parser.parse_args(argv)
    args.exe = args.exe.resolve(strict=True)
    if args.rounds < 1 or not 250 <= args.hold_ms <= 310000 or not 250 <= args.hide_hold_ms <= 310000 or args.stage_timeout <= 0:
        parser.error("rounds, timeout and dwell must be positive (dwell bounds 250..310000 ms)")
    if not (len(args.git_sha) == 40 and all(char in "0123456789abcdef" for char in args.git_sha)):
        parser.error("git SHA must be the full lowercase commit ID")
    def artifact_identity():
        identity = args.exe.stat()
        return identity.st_dev, identity.st_ino, identity.st_size, identity.st_mtime_ns, identity.st_ctime_ns
    candidate_identity = artifact_identity()
    digest = sha256(args.exe)
    if digest != args.artifact_sha256.lower():
        parser.error("candidate SHA-256 does not match the supplied build hash")
    if args.stage and (args.comparison or args.renderer_pair):
        parser.error("a standalone stage cannot be mixed with comparisons")
    comparisons = MATRIX + renderer_pair(args.renderer_pair)
    if args.comparison:
        unknown = set(args.comparison) - {pair.name for pair in comparisons}
        if unknown:
            parser.error(f"unknown comparisons: {', '.join(sorted(unknown))}")
        comparisons = tuple(pair for pair in comparisons if pair.name in args.comparison)
    context = json.loads(args.build_context.read_text(encoding="utf-8"))
    if not isinstance(context, dict) or any(not context.get(key) for key in
                                             ("toolchain", "target", "profile", "display", "device")):
        parser.error("build context must identify toolchain, target, profile, display and device")
    if context["profile"] != "release":
        parser.error("The staged probe requires a Release candidate")
    args.out.mkdir()
    args.out = args.out.resolve()
    shared = {
        "git_sha": args.git_sha, "artifact_sha256": digest, "cargo_lock_sha256": sha256(args.cargo_lock),
        "system": platform.platform(), "session_type": os.environ.get("XDG_SESSION_TYPE"),
        "context": context, "hold_ms": args.hold_ms, "hide_hold_ms": args.hide_hold_ms,
    }
    if args.stage:
        write_json(args.out / "manifest.json", shared | {"standalone_stage": args.stage})
        result = run_stage(args, args.out / "diagnostic", args.stage, DEFAULT_PROFILE, shared)
        write_json(args.out / "summary.json", {
            "status": result["status"], "reason": result["reason"], "budget_eligible": False,
            "budget_ineligible_reasons": ["standalone_diagnostic"],
        })
        return 0 if result["status"] == "pass" else 1
    write_json(args.out / "manifest.json", shared | {"comparisons": [asdict(pair) for pair in comparisons],
                                                    "rounds": args.rounds})
    samples = {pair.name: [] for pair in comparisons}
    for round_number in range(1, args.rounds + 1):
        for pair in comparisons:
            root = args.out / f"{pair.name}-{round_number:02d}"
            root.mkdir()
            stages = [("control", pair.control, pair.control_profile),
                      ("candidate", pair.candidate, pair.candidate_profile)]
            collected = {}
            for arm, stage, profile in stages if round_number % 2 else reversed(stages):
                if artifact_identity() != candidate_identity:
                    collected[arm] = {"status": "fail", "reason": "candidate_changed", "stage": stage,
                                      "samples": {}, "events": []}
                    write_json(root / f"{arm}-candidate-changed.json", collected[arm])
                    continue
                print(f"{pair.name} round={round_number} {arm} {stage}", flush=True)
                collected[arm] = run_stage(args, root / arm, stage, profile, shared)
                print(f"  {collected[arm]['status']} {collected[arm]['reason']}", flush=True)
            samples[pair.name].append((collected["control"], collected["candidate"]))
    summary = {name: paired_summary(pairs, args.rounds) for name, pairs in samples.items()}
    diagnostics = {name: paired_summary(pairs, args.rounds, diagnostics=True)
                   for name, pairs in samples.items()}
    records = [row for pairs in samples.values() for pair in pairs for row in pair]
    failures = [row for row in records if row["status"] != "pass"]
    budget_counters = BUDGET_COUNTERS.get(platform.system(), set())
    missing_budget_counters = sorted({f"{label}.{name}" for row in records
                                      for label, names in missing_sample_counters(
                                          row, expected_sample_labels(row["stage"], args.hide_hold_ms),
                                          budget_counters,
                                      ).items() for name in names})
    budget_reasons = []
    if failures:
        budget_reasons.append("failed_or_blocked_attempts")
    if args.rounds < 5 or (hidden_checkpoints(args.hide_hold_ms) != HIDDEN_CHECKPOINTS
                          and any(pair.name.startswith("hide-") for pair in comparisons)):
        budget_reasons.append("insufficient_rounds_or_hidden_dwell")
    if set(summary) != {pair.name for pair in MATRIX} | {"renderer"}:
        budget_reasons.append("incomplete_matrix_or_renderer_pair")
    if missing_budget_counters:
        budget_reasons.append("missing_budget_counters:" + ",".join(missing_budget_counters))
    if Path("/.dockerenv").is_file():
        budget_reasons.append("container_rehearsal_only")
    if artifact_identity() != candidate_identity or sha256(args.exe) != digest:
        budget_reasons.append("candidate_changed")
    write_json(args.out / "summary.json", {
        "comparisons": summary,
        "runtime_only_diagnostics": diagnostics,
        "attempt_counts": {status: sum(row["status"] == status for row in records)
                           for status in ("pass", "fail", "blocked")},
        "budget_eligible": not budget_reasons,
        "budget_ineligible_reasons": budget_reasons,
    })
    return 1 if failures or budget_reasons else 0


if __name__ == "__main__":
    sys.exit(main())
