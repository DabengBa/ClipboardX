#!/usr/bin/env python3
"""Verifies that Linux ELF binaries stay within the declared GLIBC version ceiling."""

from __future__ import annotations

import argparse
import re
import subprocess
import sys

GLIBC_SYMBOL_RE = re.compile(r"GLIBC_([0-9]+(?:\.[0-9]+)+)")
NEEDED_RE = re.compile(r"NEEDED\s+(\S+)")


def parse_version(raw: str) -> tuple[int, ...]:
    return tuple(int(part) for part in raw.strip().split("."))


def extract_glibc_versions(objdump_output: str) -> list[tuple[int, ...]]:
    return sorted({parse_version(match) for match in GLIBC_SYMBOL_RE.findall(objdump_output)})


def format_version(ver: tuple[int, ...]) -> str:
    return ".".join(str(part) for part in ver)


def check_binary(bin_path: str, max_version: tuple[int, ...]) -> None:
    sym_out = subprocess.check_output(["objdump", "-T", bin_path], text=True)
    versions = extract_glibc_versions(sym_out)
    if not versions:
        raise SystemExit(f"ERROR: no GLIBC version symbols found in {bin_path}")

    highest = versions[-1]
    dyn_out = subprocess.check_output(["objdump", "-p", bin_path], text=True)
    needed = NEEDED_RE.findall(dyn_out)
    print(
        f"{bin_path}: max GLIBC_{format_version(highest)} "
        f"(ceiling <= {format_version(max_version)}), DT_NEEDED={needed}"
    )

    if highest > max_version:
        raise SystemExit(
            f"ERROR: {bin_path} requires GLIBC_{format_version(highest)} "
            f"which exceeds ceiling GLIBC_{format_version(max_version)}"
        )


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Enforce maximum GLIBC dynamic symbol version for Linux ELF outputs."
    )
    parser.add_argument(
        "--max",
        dest="max_glibc",
        default="2.35",
        help="Maximum allowed GLIBC version (default: 2.35)",
    )
    parser.add_argument("binaries", nargs="+", help="Paths to Linux ELF binaries to inspect")
    args = parser.parse_args()

    ceiling = parse_version(args.max_glibc)
    for binary in args.binaries:
        check_binary(binary, ceiling)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
