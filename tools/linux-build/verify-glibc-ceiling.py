#!/usr/bin/env python3
"""Verifies Linux ELF binaries stay within the GLIBC ceiling and forbidden DT_NEEDED policy."""

from __future__ import annotations

import argparse
import re
import subprocess
import sys

GLIBC_SYMBOL_RE = re.compile(r"\bGLIBC_([0-9]+(?:\.[0-9]+)+)\b")
VERSION_REF_RE = re.compile(r"^\s*0x[\da-f]+\s+0x[\da-f]+\s+[\da-f]+\s+(GLIBC_\S+)", re.M | re.I)
RELR_TAG_RE = re.compile(r"^\s*(?:RELR|RELRSZ|RELRENT)\s+0x", re.M)
NEEDED_RE = re.compile(r"NEEDED\s+(\S+)")

DEFAULT_FORBIDDEN_NEEDED_PREFIXES = (
    "libwayland-client",
    "libgtk-",
    "libgdk-",
    "libappindicator",
    "libayatana-appindicator",
    "libwebkit",
    "libfuse.so.2",
)


def parse_version(raw: str) -> tuple[int, ...]:
    return tuple(int(part) for part in raw.strip().split("."))


def extract_glibc_versions(objdump_output: str) -> list[tuple[int, ...]]:
    return sorted({parse_version(match) for match in GLIBC_SYMBOL_RE.findall(objdump_output)})


def extract_needed_libs(objdump_p_output: str) -> list[str]:
    return NEEDED_RE.findall(objdump_p_output)


def loader_requirements(dynamic: str) -> list[tuple[int, ...]]:
    # Loader-only requirements have no imported symbol in the dynamic symbol table.
    versions = set()
    for name in VERSION_REF_RE.findall(dynamic):
        if name == "GLIBC_ABI_DT_RELR":
            versions.add((2, 36))
        elif match := GLIBC_SYMBOL_RE.fullmatch(name):
            versions.add(parse_version(match[1]))
        else:
            raise ValueError(f"unrecognized GLIBC loader requirement: {name}")
    if RELR_TAG_RE.search(dynamic):
        versions.add((2, 36))
    return sorted(versions)


def find_forbidden_needed(
    needed: list[str],
    forbidden_prefixes: tuple[str, ...] = DEFAULT_FORBIDDEN_NEEDED_PREFIXES,
) -> list[str]:
    violations: list[str] = []
    for lib in needed:
        low = lib.lower()
        if any(low.startswith(prefix.lower()) for prefix in forbidden_prefixes):
            violations.append(lib)
    return violations


def format_version(ver: tuple[int, ...]) -> str:
    return ".".join(str(part) for part in ver)


def check_binary(
    bin_path: str,
    max_version: tuple[int, ...],
    forbidden_prefixes: tuple[str, ...],
) -> None:
    sym_out = subprocess.check_output(["objdump", "-T", bin_path], text=True)
    versions = extract_glibc_versions(sym_out)
    if not versions:
        raise SystemExit(f"ERROR: no GLIBC version symbols found in {bin_path}")

    dyn_out = subprocess.check_output(["objdump", "-p", bin_path], text=True)
    try:
        highest = max(versions + loader_requirements(dyn_out))
    except ValueError as error:
        raise SystemExit(f"ERROR: {bin_path}: {error}") from error
    needed = extract_needed_libs(dyn_out)
    print(
        f"{bin_path}: max GLIBC_{format_version(highest)} "
        f"(ceiling <= {format_version(max_version)}), DT_NEEDED={needed}"
    )

    if highest > max_version:
        raise SystemExit(
            f"ERROR: {bin_path} requires GLIBC_{format_version(highest)} "
            f"which exceeds ceiling GLIBC_{format_version(max_version)}"
        )

    violations = find_forbidden_needed(needed, forbidden_prefixes)
    if violations:
        raise SystemExit(
            f"ERROR: {bin_path} dynamically links forbidden DT_NEEDED libraries: "
            f"{', '.join(violations)}"
        )


def run_self_test() -> int:
    references = "    0x069691b4 0x00 02 GLIBC_2.34\n    0x00fd0e42 0x00 04 GLIBC_ABI_DT_RELR\n"
    assert loader_requirements(references) == [(2, 34), (2, 36)]
    assert loader_requirements("  RELR                  0x00000000000005f0\n") == [(2, 36)]
    assert loader_requirements("    0x00000001 0x00 0a GLIBC_2.43\n") == [(2, 43)]
    assert not loader_requirements("    0x00000001 0x00 03 GLIBCXX_3.4.30\n")
    try:
        loader_requirements("    0x00000001 0x00 02 GLIBC_PRIVATE\n")
    except ValueError:
        pass
    else:
        raise AssertionError("accepted an unversioned internal GLIBC requirement")
    versions = extract_glibc_versions("00000000 DF *UND* 00000000 GLIBC_2.34 pthread\nGLIBC_2.2.5\n")
    assert versions == [(2, 2, 5), (2, 34)], f"unexpected versions: {versions}"
    needed = extract_needed_libs(
        "  NEEDED               libc.so.6\n"
        "  NEEDED               libxcb.so.1\n"
        "  NEEDED               libwayland-client.so.0\n"
    )
    assert needed == ["libc.so.6", "libxcb.so.1", "libwayland-client.so.0"]
    assert find_forbidden_needed(needed) == ["libwayland-client.so.0"]
    assert find_forbidden_needed(["libc.so.6", "libm.so.6", "libxkbcommon.so.0"]) == []
    print("verify-glibc-ceiling.py self-test OK")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Enforce maximum GLIBC dynamic symbol version and DT_NEEDED policy."
    )
    parser.add_argument(
        "--max",
        dest="max_glibc",
        default="2.35",
        help="Maximum allowed GLIBC version (default: 2.35)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in parser and policy self-tests without inspecting ELF files",
    )
    parser.add_argument("binaries", nargs="*", help="Paths to Linux ELF binaries to inspect")
    args = parser.parse_args()

    if args.self_test:
        return run_self_test()
    if not args.binaries:
        parser.error("at least one binary path is required unless --self-test is specified")

    ceiling = parse_version(args.max_glibc)
    for binary in args.binaries:
        check_binary(binary, ceiling, DEFAULT_FORBIDDEN_NEEDED_PREFIXES)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
