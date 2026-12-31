"""Run the feature-gated crash suites and require an exact boundary inventory."""
from collections import Counter
from pathlib import Path
import os
import re
import subprocess
import sys


def inventory():
    durable = {
        "b2-blob-before-tx": "after_blob_before_tx_commit",
        "b3-inside-tx": "inside_sqlite_tx_before_commit",
        "b4-commit-before-receipt": "after_commit_before_receipt",
        "b5-delete-before-gc": "after_delete_commit_before_gc",
        "b6-gc-unlink": "during_gc_unlink",
    }
    points = {(f"{suite}-{key}", stage)
              for suite in ("engine", "host") for key, stage in durable.items()}
    points.update((key, "before_atomic_rename") for key in
                  ("engine-b1-rename-blob", "host-b1a-config", "host-b1b-blob"))
    points.update(("reset", "sync_reset_" + stage) for stage in (
        "after_epoch_write", "after_first_peer_zero", "after_local_pushed_write",
        "before_tx_commit", "after_commit_before_cache_save",
    ))
    points.update(("replay", "sync_commit_" + stage) for stage in (
        "after_batch_apply_before_watermark", "after_watermark_before_cache_save",
        "before_clear_replay_pending", "after_clear_replay_pending",
    ))
    return Counter(points)


def verify(output):
    hits = Counter()
    for line in output.splitlines():
        if "FAULT_BOUNDARY_HIT " not in line:
            continue
        match = re.search(
            r"FAULT_BOUNDARY_HIT run_id=(\S+) stage=(\S+) child_pid=[1-9]\d* "
            r"detail=.* killed_status=.+ reaped=true marker_removed=true$", line)
        if not match:
            raise ValueError("incomplete cleanup or malformed receipt")
        run, stage = match.groups()
        if (run, stage) == ("run", "expected"):
            run = "control"
        elif re.fullmatch(r"replay-\d+-" + re.escape(stage), run):
            run = "replay"
        elif re.fullmatch("run_" + re.escape(stage) + r"_\d+", run):
            run = "reset"
        hits[run, stage] += 1
    expected = inventory()
    expected["control", "expected"] = 1
    if hits != expected:
        raise ValueError(f"missing={expected - hits}, unexpected={hits - expected}")
    reopens = Counter()
    states = {}
    for line in output.splitlines():
        if "RECOVERY_REOPEN " not in line:
            continue
        match = re.search(
            r"RECOVERY_REOPEN run_id=(\S+) entry=(production|standalone) pass=([12]) "
            r"rows=(\d+) events=(\d+) seq=(\d+)$", line)
        if not match:
            raise ValueError("malformed recovery receipt")
        run, entry, number, rows, events, seq = match.groups()
        state = (rows, events, seq)
        empty = run in ("host-b1a-config", "host-b2-blob-before-tx")
        if rows != str(int(not empty)) or states.setdefault(run, state) != state:
            raise ValueError(f"unexpected recovery state for {run}")
        reopens[run, entry, number] += 1
    required = Counter((run, entry, number) for run, _ in expected if run.startswith("host-")
                       for entry in ("production", "standalone") for number in ("1", "2"))
    if reopens != required:
        raise ValueError(f"missing={required - reopens}, unexpected={reopens - required}")
    for mode, outcome, armed in (
        ("missing", "Some(TimedOut)", "false"),
        ("wrong", "Some(InvalidData)", "false"),
        ("exit", "Some(Other)", "false"),
        ("valid", "None", "true"),
    ):
        pattern = rf"mode={mode} pid=[1-9]\d* expected={re.escape(outcome)} armed={armed} residue=0"
        if len(re.findall(pattern, output)) != 1:
            raise ValueError(f"unverified observer control: {mode}")
    if not re.search(r"backpressure metrics: peak_depth=8/8, .*cancelled=(?:[4-9]|[1-9]\d+), completed_writes=(?:[4-9]|[1-9]\d+),", output):
        raise ValueError("missing writer saturation and cancellation receipt")


def audit(output):
    verify(output)
    for invalid in ("", output.replace("stage=before_atomic_rename", "stage=other", 1),
                    output + "\n" + output, output.replace("reaped=true", "reaped=false", 1),
                    output.replace("mode=missing", "mode=other"),
                    output.replace("backpressure metrics:", ""),
                    output.replace("RECOVERY_REOPEN ", "", 1),
                    output.replace("entry=production", "entry=standalone", 1),
                    output.replace(" pass=2 rows=", " pass=1 rows=", 1),
                    output.replace(" pass=2 rows=", " pass=2 rows=9", 1)):
        try:
            verify(invalid)
        except ValueError:
            continue
        raise ValueError("negative control was accepted")
    print(f"Verified {len(inventory())} crash boundaries, four observer cases, "
          "two passes per host recovery entry, writer saturation and ten negative controls.")


def run(package, *args):
    command = ["cargo", "test", "--locked", "--profile", "ci", "-p", package,
               "--features", "fault-injection" + (",test-support" if package == "cbx-host" else ""),
               *args, "--", "--nocapture", "--test-threads=1"]
    result = subprocess.run(command, cwd=Path(__file__).resolve().parents[1],
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            env={**os.environ, "CARGO_TERM_COLOR": "never"},
                            encoding="utf-8", errors="replace", timeout=900)
    print(result.stdout, flush=True)
    result.check_returncode()
    return result.stdout


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    audit("\n".join((
        run("cbx-config", "--lib", "fault_point::observer"),
        run("cbx-host", "--test", "real_crash_boundary_recovery"),
        run("cbx-engine", "--test", "crash_recovery_w5_w6_invariants",
            "--test", "sync_repo_epoch_atomic_invariants",
            "--test", "sync_group_replay_truncation_invariants",
            "--test", "queue_backpressure_and_scale"),
    )))
