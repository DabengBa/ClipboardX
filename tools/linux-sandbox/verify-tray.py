"""Exercise the production tray in a private D-Bus and display session."""

import os
from pathlib import Path
import re
import subprocess as sp
import sys
import tempfile
import time


def call(destination, path, method, *args):
    return sp.check_output(
        ["gdbus", "call", "--session", "--dest", destination, "--object-path",
         path, "--method", method, *args],
        text=True, timeout=5,
    )


def check_alive(app):
    if app.poll() is not None:
        raise RuntimeError(f"ClipboardX exited unexpectedly ({app.returncode})")


def find_tray(app):
    bus = "org.freedesktop.DBus"
    path = "/org/freedesktop/DBus"
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        check_alive(app)
        names = call(bus, path, bus + ".ListNames")
        match = re.search(rf"'(org\.kde\.StatusNotifierItem-{app.pid}-\d+)'", names)
        if match:
            name = match[1]
            owner = call(bus, path, bus + ".GetConnectionUnixProcessID", name)
            if owner.strip() != f"(uint32 {app.pid},)":
                raise RuntimeError("Unexpected tray owner")
            return name
        time.sleep(0.1)
    raise RuntimeError("No StatusNotifierItem for the launched process")


def check_tray(app, name):
    check_alive(app)
    title = call(name, "/StatusNotifierItem", "org.freedesktop.DBus.Properties.Get",
                 "org.kde.StatusNotifierItem", "Title")
    menu = call(name, "/MenuBar", "com.canonical.dbusmenu.GetLayout", "0", "1", "['label']")
    if "ClipboardX" not in title or menu.count("'label'") < 5:
        raise RuntimeError("Tray title or menu missing")
    if "libgtk" in Path(f"/proc/{app.pid}/maps").read_text():
        raise RuntimeError("Tray loaded GTK")


def x11_visible(pid):
    result = sp.run(["xdotool", "search", "--onlyvisible", "--pid", str(pid)],
                    capture_output=True, text=True, timeout=3)
    if result.returncode not in (0, 1) or result.stderr:
        raise RuntimeError("Cannot enumerate X11 windows")
    for window in result.stdout.split():
        geometry = sp.run(["xdotool", "getwindowgeometry", "--shell", window],
                          capture_output=True, text=True, timeout=3)
        if geometry.returncode:
            # A window can disappear between enumeration and inspection.
            return None
        width, height = map(int, re.findall(r"(?:WIDTH|HEIGHT)=(\d+)", geometry.stdout))
        if width > 260 and height > 160:
            return True
    return False


def wayland_settled(trace, transitions):
    # Only the child receives WAYLAND_DEBUG. Replay every event, including
    # a leave between samples that would otherwise hide a transient dismissal.
    size = trace.stat().st_size
    if size > 16 * 1024 * 1024:
        raise RuntimeError("Protocol trace exceeded the probe budget")
    with trace.open("rb") as stream:
        data = stream.read(size)
    events = re.findall(rb"wl_keyboard[@#]\d+\.(enter|leave)\(", data)
    expected = ([b"enter", b"leave"] * 3)[:transitions]
    if events != expected[:len(events)]:
        raise RuntimeError(f"Unexpected keyboard focus transitions: {events[:8]}")
    return len(events) == transitions


def wait_state(app, trace, transitions):
    deadline = time.monotonic() + 12
    stable_since = None
    while time.monotonic() < deadline:
        check_alive(app)
        if trace:
            matched = wayland_settled(trace, transitions)
        else:
            matched = x11_visible(app.pid) is bool(transitions % 2)
        if matched:
            if stable_since is None:
                stable_since = time.monotonic()
            if time.monotonic() - stable_since >= 0.35:
                return
        else:
            stable_since = None
        time.sleep(0.05)
    raise RuntimeError(f"Tray transition {transitions} did not settle")


def verify(binary, root):
    session = os.environ["XDG_SESSION_TYPE"]
    env = dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(root / "config"),
               XDG_DATA_HOME=str(root / "data"), XDG_CACHE_HOME=str(root / "cache"),
               GPUI_LINUX_RENDERER="shm")
    trace = None
    if session == "wayland":
        if os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY") != "cbx-wl-0":
            raise RuntimeError("Expected the isolated Weston socket without X11 fallback")
        trace = root / "protocol.log"
        env["WAYLAND_DEBUG"] = "client"
    elif session == "x11" and os.environ.get("DISPLAY") and not os.environ.get("WAYLAND_DISPLAY"):
        env["XDG_RUNTIME_DIR"] = str(root)
    else:
        raise RuntimeError("Expected a single display backend")
    with (root / "protocol.log").open("wb") as output:
        app = sp.Popen([binary, "--minimized", "--data-dir", root / "profile"],
                       env=env, stdout=sp.DEVNULL, stderr=output)
        try:
            name = find_tray(app)
            check_tray(app, name)
            wait_state(app, trace, 0)
            for transition in range(1, 7):
                call(name, "/StatusNotifierItem", "org.kde.StatusNotifierItem.Activate", "0", "0")
                wait_state(app, trace, transition)
            check_tray(app, name)
            print(f"{session}: tray menu and three activation cycles passed")
        finally:
            if app.poll() is None:
                app.terminate()
                try:
                    app.wait(timeout=5)
                except sp.TimeoutExpired:
                    app.kill()
                    app.wait()


if __name__ == "__main__":
    if not os.environ.get("DBUS_SESSION_BUS_ADDRESS") or not os.environ.get("XAUTHORITY"):
        raise SystemExit("Run through verify-linux-sessions.sh with private D-Bus and Xvfb")
    with tempfile.TemporaryDirectory(prefix="cbx-tray-") as tmp:
        verify(sys.argv[1], Path(tmp))
