"""Check desktop update packages at build time and again before signing."""

from __future__ import annotations

import hashlib
import stat
import sys
from pathlib import Path
from zipfile import BadZipFile, ZipFile


MAC_ENTRY = "ClipboardX.app/Contents/MacOS/ClipboardX"
WIN_ENTRY = "ClipboardX.exe"
MAX_BINARY_BYTES = 256 * 1024 * 1024
PACKAGES = {
    "clipboardx-macos-x86_64.zip": (MAC_ENTRY, 0x01000007),
    "clipboardx-macos-aarch64.zip": (MAC_ENTRY, 0x0100000C),
    "clipboardx-windows-x86_64-portable.zip": (WIN_ENTRY, 0x8664),
    "clipboardx-windows-aarch64-portable.zip": (WIN_ENTRY, 0xAA64),
}


def matches_machine(header, entry, machine):
    if entry == MAC_ENTRY:
        return (len(header) >= 32 and header[:4] == b"\xcf\xfa\xed\xfe"
                and int.from_bytes(header[4:8], "little") == machine
                and int.from_bytes(header[12:16], "little") == 2)
    if len(header) < 64 or header[:2] != b"MZ":
        return False
    offset = int.from_bytes(header[60:64], "little")
    return (64 <= offset <= len(header) - 26
            and header[offset:offset + 4] == b"PE\0\0"
            and int.from_bytes(header[offset + 4:offset + 6], "little") == machine
            and header[offset + 24:offset + 26] == b"\x0b\x02")


def verify_package(path: Path, binary: Path | None = None) -> None:
    entry, machine = PACKAGES[path.name]
    try:
        with ZipFile(path) as archive:
            entries = archive.infolist()
            if entry == WIN_ENTRY and len(entries) != 1:
                raise ValueError(f"{path.name}: expected only the portable executable")
            matches = [m for m in entries if m.filename.casefold() == entry.casefold()]
            if len(matches) != 1 or matches[0].orig_filename != entry:
                raise ValueError(f"{path.name}: expected one {entry}")
            member = matches[0]
            if member.file_size > MAX_BINARY_BYTES:
                raise ValueError(f"{path.name}: executable exceeds updater limit")
            if stat.S_IFMT(member.external_attr >> 16) not in (0, stat.S_IFREG):
                raise ValueError(f"{path.name}: expected a regular executable")
            if binary is not None and member.file_size != binary.stat().st_size:
                raise ValueError(f"{path.name}: executable size differs from build")
            with archive.open(member) as payload:
                header = payload.read(65536)
                if not matches_machine(header, entry, machine):
                    raise ValueError(f"{path.name}: incorrect executable architecture or format")
                digest = hashlib.sha256(header)
                for chunk in iter(lambda: payload.read(1024 * 1024), b""):
                    digest.update(chunk)
            if binary is not None:
                original = hashlib.sha256()
                with binary.open("rb") as source:
                    for chunk in iter(lambda: source.read(1024 * 1024), b""):
                        original.update(chunk)
                if digest.digest() != original.digest():
                    raise ValueError(f"{path.name}: executable differs from build")
    except BadZipFile as error:
        raise ValueError(f"{path.name}: invalid ZIP or checksum") from error


if __name__ == "__main__":
    package, executable = sys.argv[1:]
    verify_package(Path(package), Path(executable))
