# Linux protocol and performance sandbox for ClipboardX.
#
#   docker build -t clipboardx-linux-sandbox -f tools/linux-sandbox/Dockerfile tools/linux-sandbox
#
# X11: Xvfb + xdotool/xclip/x11-utils. Wayland: Weston (x11 backend, pixman) for wl_seat and
# headless sway for wlr/ext data-control clipboard monitoring, wtype/wl-clipboard for input and
# clipboard. fcitx5 provides an input method for IME scenarios. The image builds ClipboardX itself.
FROM rust:1.100.1-bookworm

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      pkg-config clang cmake \
      libx11-dev libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
      libvulkan-dev libfontconfig1-dev libssl-dev mesa-vulkan-drivers \
      xvfb xauth x11-utils xdotool xclip dbus-x11 libglib2.0-bin \
      weston sway xwayland wl-clipboard wtype \
      fcitx5 fcitx5-chinese-addons \
      python3 python3-psutil procps ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN rustup component add clippy rustfmt
# sway refuses to run as root; run Wayland sessions as this user (runuser -u cbx -- ...).
RUN useradd -m -u 1000 cbx

ENV CARGO_TARGET_DIR=/workspace-target-linux
WORKDIR /workspace
