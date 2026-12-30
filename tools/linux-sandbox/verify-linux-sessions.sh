#!/usr/bin/env bash
# Verifies ClipboardX native startup, encrypted database bootstrap, KSNI D-Bus tray
# initialization, full window close/reopen lifecycle across isolated X11 (Xvfb) and
# headless Wayland (Weston X11-nested software compositor with wl_seat) sessions.

set -euo pipefail

BIN_PATH="${1:-./target/debug/clipboardx}"
if [[ ! -x "$BIN_PATH" ]]; then
  echo "error: executable not found at $BIN_PATH" >&2
  exit 1
fi


WORK_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/cbx-linux-sessions.XXXXXX")"
TRAY_PROBE="$(dirname "$0")/verify-tray.py"
cleanup() {
  rm -rf "$WORK_ROOT"
}
trap cleanup EXIT

# Short-lived display probes can disconnect before GPUI or Weston opens its connection.
# Verify that two independent clients see the same server generation across that gap.
run_session() {
  dbus-run-session -- xvfb-run -a -s "-screen 0 1280x800x24 -noreset" bash -ec '
    xprop -root -f _CBX_SESSION 8s -set _CBX_SESSION stable
    if ! xprop -root -notype _CBX_SESSION | grep -Fxq "_CBX_SESSION = \"stable\""; then
      echo "error: Xvfb reset between independent display clients" >&2
      exit 1
    fi
    xprop -root -remove _CBX_SESSION
    exec "$@"
  ' _ "$@"
}

echo "[1/2] Running X11 smoke test (Xvfb + D-Bus + native 2D MIT-SHM, zero Vulkan)..."
X11_DATA="$WORK_ROOT/x11-data"
run_session env \
  GPUI_WGPU_BACKENDS=vulkan \
  VK_DRIVER_FILES=/nonexistent/cbx-shm-must-not-load-vulkan.json \
  VK_ICD_FILENAMES=/nonexistent/cbx-shm-must-not-load-vulkan.json \
  WAYLAND_DISPLAY="" \
  XDG_SESSION_TYPE=x11 \
  "$BIN_PATH" --smoke-test --data-dir "$X11_DATA"
test -f "$X11_DATA/history.db"
run_session env \
  -u WAYLAND_DISPLAY XDG_SESSION_TYPE=x11 \
  python3 "$TRAY_PROBE" "$BIN_PATH"
echo "X11 smoke test passed."

if command -v weston >/dev/null 2>&1; then
  echo "[2/2] Running headless Wayland smoke test (Weston + wl_seat + D-Bus)..."
  WL_RUNTIME="$WORK_ROOT/xdg-runtime"
  WL_DATA="$WORK_ROOT/wayland-data"
  WL_LOG="$WORK_ROOT/weston.log"
  mkdir -p "$WL_RUNTIME"
  chmod 0700 "$WL_RUNTIME"

  # Host Weston inside an isolated 24-bit Xvfb screen with `--backend=x11-backend.so --use-pixman`
  # so the compositor exposes a real `wl_seat` (keyboard + pointer) and `xdg_wm_base` without GPU
  # hardware or seatd/logind permissions, then strip `DISPLAY` from ClipboardX so GPUI connects
  # strictly as a pure native Wayland client.
  run_session bash -c '
    set -euo pipefail
    export XDG_RUNTIME_DIR="$1"
    BIN="$2"
    WL_DATA="$3"
    WL_LOG="$4"

    weston --no-config --backend=x11-backend.so --use-pixman --socket=cbx-wl-0 --idle-time=0 >"$WL_LOG" 2>&1 &
    WESTON_PID=$!
    trap "kill $WESTON_PID >/dev/null 2>&1 || true" EXIT
    for _ in $(seq 1 50); do
      if [[ -S "$XDG_RUNTIME_DIR/cbx-wl-0" ]]; then
        break
      fi
      if ! kill -0 "$WESTON_PID" >/dev/null 2>&1; then
        echo "error: weston exited prematurely before creating Wayland socket:" >&2
        cat "$WL_LOG" >&2 || true
        exit 1
      fi
      sleep 0.1
    done
    if [[ ! -S "$XDG_RUNTIME_DIR/cbx-wl-0" ]]; then
      echo "error: timed out waiting for Wayland socket $XDG_RUNTIME_DIR/cbx-wl-0:" >&2
      cat "$WL_LOG" >&2 || true
      exit 1
    fi

    if ! env -u DISPLAY \
      WAYLAND_DISPLAY=cbx-wl-0 \
      XDG_SESSION_TYPE=wayland \
      GPUI_WGPU_BACKENDS=vulkan \
      VK_DRIVER_FILES=/nonexistent/cbx-shm-must-not-load-vulkan.json \
      VK_ICD_FILENAMES=/nonexistent/cbx-shm-must-not-load-vulkan.json \
          "$BIN" --smoke-test --data-dir "$WL_DATA"; then
      echo "error: Wayland single-process smoke test failed; weston compositor log:" >&2
      cat "$WL_LOG" >&2 || true
      exit 1
    fi
    test -f "$WL_DATA/history.db"
    env -u DISPLAY WAYLAND_DISPLAY=cbx-wl-0 XDG_SESSION_TYPE=wayland \
      python3 "$5" "$BIN"
    echo "Wayland smoke test passed."
  ' _ "$WL_RUNTIME" "$BIN_PATH" "$WL_DATA" "$WL_LOG" "$TRAY_PROBE"
else
  echo "error: Weston is required for the Wayland session check" >&2
  exit 1
fi
