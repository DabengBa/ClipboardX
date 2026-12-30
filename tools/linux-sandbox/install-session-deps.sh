#!/usr/bin/env bash
# Shared runtime for the private X11 and Wayland sessions. Callers append build tools.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends \
  xvfb xauth x11-utils x11-xkb-utils dbus-x11 weston mesa-vulkan-drivers libgl1-mesa-dri \
  libxkbcommon0 libxkbcommon-x11-0 libxcb1 libx11-6 libx11-xcb1 libwayland-client0 \
  libxtst6 libfontconfig1 libfreetype6 python3 xdotool libglib2.0-bin \
  "$@"
