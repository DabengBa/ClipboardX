#!/usr/bin/env bash
# Builds Linux ClipboardX binaries (`clipboardx` and `clipboardx-daemon`) inside
# the pinned Ubuntu 22.04 (GLIBC 2.35) Docker baseline image while reusing the
# host Rust toolchain and Cargo cache at matching absolute paths.

set -euo pipefail

MODE="${1:-}"
if [[ "$MODE" != "ci" && "$MODE" != "release" ]]; then
  echo "usage: $0 <ci|release>" >&2
  exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
IMAGE_TAG="${CBX_LINUX_BUILD_IMAGE:-clipboardx-linux-glibc235:local}"

CARGO_BIN_PATH="$(command -v cargo)"
CARGO_BIN_DIR="$(dirname "$CARGO_BIN_PATH")"
RUSTC_BIN_PATH="$(command -v rustc)"
RUSTC_BIN_DIR="$(dirname "$RUSTC_BIN_PATH")"

CARGO_HOME_HOST="${CARGO_HOME:-$HOME/.cargo}"
RUSTUP_HOME_HOST="${RUSTUP_HOME:-$HOME/.rustup}"
mkdir -p "$CARGO_HOME_HOST"

if [[ "$MODE" == "ci" ]]; then
  # Isolate containerized CI artifacts from host-built `target/ci` so no C
  # static libraries compiled against a newer host glibc can leak into links.
  TARGET_DIR_HOST="${CBX_CONTAINER_TARGET_DIR:-$REPO_ROOT/target/linux-compat}"
  BUILD_CMDS='cargo build -p cbx-app --bin clipboardx --profile ci && cargo build -p cbx-app --bin clipboardx-daemon --no-default-features --profile ci'
else
  TARGET_DIR_HOST="${CBX_CONTAINER_TARGET_DIR:-$REPO_ROOT/target}"
  BUILD_CMDS='cargo build --release -p cbx-app --bin clipboardx && cargo build --release -p cbx-app --bin clipboardx-daemon --no-default-features'
fi

mkdir -p "$TARGET_DIR_HOST"

echo "Building baseline Linux container image ($IMAGE_TAG) from Dockerfile.glibc235..."
docker build \
  -f "$SCRIPT_DIR/Dockerfile.glibc235" \
  -t "$IMAGE_TAG" \
  "$SCRIPT_DIR"

DOCKER_ARGS=(
  run --rm
  --user "$(id -u):$(id -g)"
  -v "$REPO_ROOT:$REPO_ROOT"
  -v "$CARGO_HOME_HOST:$CARGO_HOME_HOST"
  -w "$REPO_ROOT"
  -e "HOME=/tmp/cbx-home"
  -e "CARGO_HOME=$CARGO_HOME_HOST"
  -e "CARGO_TARGET_DIR=$TARGET_DIR_HOST"
  -e "CARGO_INCREMENTAL=0"
  -e "CARGO_TERM_COLOR=always"
)

CONTAINER_PATH="$CARGO_BIN_DIR:$RUSTC_BIN_DIR:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
if [[ -d "$RUSTUP_HOME_HOST" ]]; then
  DOCKER_ARGS+=(-v "$RUSTUP_HOME_HOST:$RUSTUP_HOME_HOST" -e "RUSTUP_HOME=$RUSTUP_HOME_HOST")
fi
if [[ -n "${RUSTUP_TOOLCHAIN:-}" ]]; then
  DOCKER_ARGS+=(-e "RUSTUP_TOOLCHAIN=$RUSTUP_TOOLCHAIN")
fi

# Mount any toolchain installation prefix outside CARGO_HOME/RUSTUP_HOME (e.g. /usr/local/cargo).
for extra_dir in "$CARGO_BIN_DIR" "$RUSTC_BIN_DIR"; do
  if [[ "$extra_dir" != "$CARGO_HOME_HOST"* && "$extra_dir" != "$RUSTUP_HOME_HOST"* && "$extra_dir" != "/usr/bin" && "$extra_dir" != "/bin" ]]; then
    DOCKER_ARGS+=(-v "$extra_dir:$extra_dir:ro")
  fi
done

DOCKER_ARGS+=(-e "PATH=$CONTAINER_PATH")

echo "Running $MODE build inside $IMAGE_TAG (CARGO_TARGET_DIR=$TARGET_DIR_HOST)..."
docker "${DOCKER_ARGS[@]}" "$IMAGE_TAG" bash -c "
  set -euo pipefail
  mkdir -p /tmp/cbx-home
  export PATH=\"$CONTAINER_PATH\"
  getconf GNU_LIBC_VERSION
  rustc --version
  cargo --version
  $BUILD_CMDS
"
