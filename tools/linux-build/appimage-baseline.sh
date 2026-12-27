#!/usr/bin/env bash
# Run inside the same GLIBC baseline image used to build the release binary.
set -euo pipefail
export LC_ALL=C
unset LD_LIBRARY_PATH LD_PRELOAD LD_AUDIT

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ "$(getconf GNU_LIBC_VERSION)" != "glibc 2.35" ]]; then
  echo "AppImage library export and verification require glibc 2.35" >&2
  exit 1
fi

collect_libraries() {
  local binary=$1 output=$2 dependencies resolved soname path
  if [[ ! -d "$output" || -n "$(find "$output" -mindepth 1 -print -quit)" ]]; then
    echo "AppImage library output must be an empty directory" >&2
    return 1
  fi
  dependencies="$(ldd "$binary")"
  if [[ "$dependencies" == *'not found'* ]]; then
    printf 'Unresolved baseline libraries:\n%s\n' "$dependencies" >&2
    return 1
  fi

  resolved="$(awk '$2 == "=>" && $3 ~ /^\// { print $1, $3 }' <<< "$dependencies")"
  while read -r soname path; do
    case "$soname" in
      libxkbcommon*.so*|libxcb*.so*|libXau.so*|libXdmcp.so*)
        cp -L -- "$path" "$output/$soname"
        ;;
    esac
  done <<< "$resolved"

  # The launch environment also has these libraries, so launch alone cannot prove they were bundled.
  for soname in libxkbcommon.so.0 libxkbcommon-x11.so.0 libxcb.so.1 libxcb-xkb.so.1 libXau.so.6 libXdmcp.so.6; do
    if [[ ! -f "$output/$soname" ]]; then
      printf 'Missing baseline AppImage library: %s\n' "$soname" >&2
      return 1
    fi
  done
}

verify_appimage() {
  local image=$1 binary=$2 runtime_segments runtime_dependencies path expected_version version
  local -a payload_elfs=()
  local work
  work="$(mktemp -d /tmp/cbx-appimage.XXXXXXXX)"
  trap "rm -r -- '$work'" EXIT
  cd "$work"
  export HOME="$work/home" XDG_CONFIG_HOME="$work/config" XDG_DATA_HOME="$work/data" XDG_RUNTIME_DIR="$work/run" TMPDIR="$work"
  mkdir -m 700 "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_RUNTIME_DIR" expected-libs

  runtime_segments="$(readelf --program-headers --wide "$image")"
  runtime_dependencies="$(readelf --dynamic --wide "$image")"
  if [[ "$runtime_segments" == *INTERP* || "$runtime_dependencies" == *'(NEEDED)'* ]]; then
    echo "AppImage outer runtime must be static" >&2
    return 1
  fi
  timeout 30s "$image" --appimage-extract >/dev/null
  cmp -- "$binary" squashfs-root/usr/bin/clipboardx

  find squashfs-root -type f -print0 > payload-files
  while IFS= read -r -d '' path; do
    if cmp -n 4 -s -- "$path" <(printf '\177ELF'); then
      payload_elfs+=("$path")
    fi
  done < payload-files
  python3 -u "$SCRIPT_DIR/verify-glibc-ceiling.py" --max 2.35 "${payload_elfs[@]}"

  collect_libraries "$binary" expected-libs
  diff -qr --no-dereference expected-libs squashfs-root/usr/lib
  sha256sum squashfs-root/usr/lib/*
  expected_version="$(timeout 30s "$binary" --version)"
  version="$(timeout 30s env APPIMAGE_EXTRACT_AND_RUN=1 "$image" --version)"
  if [[ "$expected_version" != 'clipboardx '* || "$version" != "$expected_version" ]]; then
    printf 'AppImage version mismatch: expected %s, got %s\n' "$expected_version" "$version" >&2
    return 1
  fi
  printf 'AppImage launched on glibc 2.35: %s\n' "$version"
}

if [[ $# -ne 3 ]]; then
  echo "usage: $0 collect <absolute-binary> <output-dir> | verify <absolute-appimage> <absolute-binary>" >&2
  exit 2
fi
case "$1" in
  collect) collect_libraries "$2" "$3" ;;
  verify) verify_appimage "$2" "$3" ;;
  *) exit 2 ;;
esac
