#!/usr/bin/env bash
# Run staged Release probes in separate software-rendered Docker sessions.
set -euo pipefail

if [[ "${1:-}" == --help || "${1:-}" == -h ]]; then
    cat <<'USAGE'
Usage: bash tools/perf/linux/run_stages.sh EXE NEW_OUT FULL_HEAD_SHA [runner options]

Run a frozen Release probe inside Docker with isolated Xvfb and Weston sessions.
Set CBX_PERF_SOURCE_TREE to record the frozen source tree.
Set CBX_PERF_SESSION to x11 or wayland to limit the run to one session.

Examples:
  bash tools/perf/linux/run_stages.sh EXE OUT FULL_HEAD_SHA --rounds 5
  CBX_PERF_SESSION=wayland bash tools/perf/linux/run_stages.sh EXE OUT FULL_HEAD_SHA --stage H-destroy

Use python3 tools/perf/stage_runner.py --help for the forwarded options.
USAGE
    exit 0
fi

BIN="$(realpath "${1:?expected candidate path}")"
OUT="$(realpath -m "${2:?expected new evidence path}")"
GIT_SHA="${3:?expected full source commit SHA}"
shift 3
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)"
[[ -f /.dockerenv && ! -e "$OUT" && -x "$BIN" ]]
mkdir -- "$OUT"
export PYTHONDONTWRITEBYTECODE=1
export GPUI_WGPU_BACKENDS=vulkan
export VK_DRIVER_FILES=/nonexistent/clipboardx-probe-software.json
export VK_ICD_FILENAMES="$VK_DRIVER_FILES"
DIGEST="$(sha256sum "$BIN" | cut -d' ' -f1)"
rustc -vV >"$OUT/rustc.txt"
sha256sum "$BIN" "$ROOT/Cargo.lock" >"$OUT/checksums.txt"
uname -a >"$OUT/kernel.txt"
cat /proc/swaps >"$OUT/swaps.txt"
cat /sys/fs/cgroup/cpu.max /sys/fs/cgroup/memory.max >"$OUT/cgroup.txt"
git -C "$ROOT" rev-parse HEAD HEAD^{tree} >"$OUT/checkout.txt"
[[ "$(head -1 "$OUT/checkout.txt")" == "$GIT_SHA" ]]

WORK="$(mktemp -d)"
trap 'rmdir "$WORK" 2>/dev/null || true' EXIT
declare -a CODES=()
case "${CBX_PERF_SESSION:-both}" in
    both) protocols=(x11 wayland) ;;
    x11|wayland) protocols=("$CBX_PERF_SESSION") ;;
    *) exit 2 ;;
esac
for protocol in "${protocols[@]}"; do
    export PROBE_PROTOCOL="$protocol" PROBE_OUTPUT="$OUT" PROBE_ROOT="$ROOT"
    export PROBE_EXE="$BIN" PROBE_SHA="$GIT_SHA" PROBE_DIGEST="$DIGEST" PROBE_WORK="$WORK"
    set +e
    dbus-run-session -- xvfb-run -a -s '-noreset -screen 0 1280x800x24 -dpi 100' bash -c '
        set -euo pipefail
        export XDG_SESSION_TYPE="$PROBE_PROTOCOL"
        export WAYLAND_DISPLAY=""
        xdpyinfo >"$PROBE_OUTPUT/$PROBE_PROTOCOL-xdisplay.txt"
        if [[ "$PROBE_PROTOCOL" == wayland ]]; then
            runtime="$(mktemp -d "$PROBE_WORK/weston.XXXXXXXX")"
            export XDG_RUNTIME_DIR="$runtime"
            export WAYLAND_DISPLAY=clipboardx-perf-wayland
            export WAYLAND_DEBUG=client
            weston --no-config --backend=x11-backend.so --use-pixman --idle-time=0 \
                --width=1280 --height=800 --socket="$WAYLAND_DISPLAY" >"$PROBE_OUTPUT/weston.log" 2>&1 &
            weston_pid=$!
            trap "kill $weston_pid 2>/dev/null || true; wait $weston_pid 2>/dev/null || true; rmdir $runtime 2>/dev/null || true" EXIT
            for i in $(seq 1 50); do
                [[ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]] && break
                kill -0 "$weston_pid"
                sleep .1
            done
            test -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
            unset DISPLAY
        fi
        python3 - "$PROBE_OUTPUT" "$PROBE_PROTOCOL" <<"PY"
import json
from pathlib import Path
import platform
import sys

out, protocol = Path(sys.argv[1]), sys.argv[2]
toolchain = (out / "rustc.txt").read_text()
device = next(line.strip() for line in Path("/proc/cpuinfo").read_text().splitlines()
              if line.startswith("model name"))
data = {
    "toolchain": toolchain,
    "frozen_source_tree": __import__("os").environ.get("CBX_PERF_SOURCE_TREE"),
    "parallel_context": __import__("os").environ.get("CBX_PERF_PARALLEL_CONTEXT"),
    "target": next(line.split(": ", 1)[1] for line in toolchain.splitlines() if line.startswith("host: ")),
    "profile": "release",
    "display": {
        "session": protocol, "width": 1280, "height": 800, "depth": 24, "xvfb_dpi": 100,
        "compositor": "Weston/Pixman" if protocol == "wayland" else "Xvfb",
    },
    "device": {"kernel": platform.platform(), "cpu": device, "hardware_gpu_exposed": Path("/dev/dri").exists()},
}
(out / (protocol + "-context.json")).write_text(json.dumps(data, indent=2) + "\n")
PY
        python3 "$PROBE_ROOT/tools/perf/stage_runner.py" \
            --exe "$PROBE_EXE" --out "$PROBE_OUTPUT/$PROBE_PROTOCOL" --git-sha "$PROBE_SHA" \
            --artifact-sha256 "$PROBE_DIGEST" --cargo-lock "$PROBE_ROOT/Cargo.lock" \
            --build-context "$PROBE_OUTPUT/$PROBE_PROTOCOL-context.json" --isolated-linux-listener \
            --observer python3 "$PROBE_ROOT/tools/perf/linux/stage_observer.py" "$@"
    ' _ "$@" >"$OUT/$protocol.log" 2>&1
    exit_code=$?
    set -e
    printf '%s\n' "$exit_code" >"$OUT/$protocol.exit"
    CODES+=("$exit_code")
done
sha256sum --check "$OUT/checksums.txt"
for code in "${CODES[@]}"; do
    [[ "$code" == 0 ]] || exit 1
done
