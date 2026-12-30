"""Check desktop update packages at build time and again before signing."""

from __future__ import annotations

import hashlib
import plistlib
from xml.parsers.expat import ExpatError
import stat
import sys
from pathlib import Path, PurePosixPath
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


MAC_INFO = "ClipboardX.app/Contents/Info.plist"
MAC_ICON = "ClipboardX.app/Contents/Resources/AppIcon.icns"
MAC_SIGNATURE = "ClipboardX.app/Contents/_CodeSignature/CodeResources"


class UniqueKeys(dict):
    def __setitem__(self, key, value):
        if key in self:
            raise ValueError(f"Duplicate bundle key: {key}")
        super().__setitem__(key, value)


def verify_bundle(archive, entries, tag):
    limits = {MAC_ENTRY: MAX_BINARY_BYTES, MAC_INFO: 1 << 20,
              MAC_ICON: 16 << 20, MAC_SIGNATURE: 1 << 20}
    directories = {str(parent) + "/" for name in limits
                   for parent in PurePosixPath(name).parents if parent != PurePosixPath(".")}
    seen = set()
    for member in entries:
        name = member.orig_filename
        if name in seen or name != member.filename:
            raise ValueError(f"Ambiguous bundle member: {name}")
        seen.add(name)
        mode = member.external_attr >> 16
        if name in directories:
            if member.file_size or not stat.S_ISDIR(mode):
                raise ValueError(f"Invalid bundle directory: {name}")
            continue
        if name not in limits or not stat.S_ISREG(mode) or not 0 < member.file_size <= limits[name]:
            raise ValueError(f"Unexpected or invalid bundle file: {name}")
        if name == MAC_ENTRY:
            if not mode & stat.S_IXUSR:
                raise ValueError("Missing owner execute permission")
            continue
        # Read through EOF so the ZIP reader also checks resource CRCs.
        data = archive.read(member)
        if name == MAC_INFO:
            try:
                info = plistlib.loads(data, fmt=plistlib.FMT_XML, dict_type=UniqueKeys)
            except (ExpatError, plistlib.InvalidFileException) as error:
                raise ValueError("Invalid bundle metadata") from error
            version = tag.removeprefix("v")
            expected = {
                "CFBundleIdentifier": "dev.clipboardx.app",
                "CFBundleExecutable": "ClipboardX",
                "CFBundleShortVersionString": version,
                "CFBundleVersion": version,
                "CFBundlePackageType": "APPL",
                "CFBundleIconFile": "AppIcon",
            }
            if not version or not tag.startswith("v") or not isinstance(info, dict):
                raise ValueError("Invalid release tag or bundle metadata")
            if any(info.get(key) != value for key, value in expected.items()):
                raise ValueError("Bundle identity or version differs from release")
            if info.get("LSUIElement") is not True or info.get("NSHighResolutionCapable") is not True:
                raise ValueError("Missing menu bar or high resolution support")
    if not seen.issuperset(limits):
        raise ValueError("Incomplete macOS app bundle")


def verify_package(path: Path, tag: str, binary: Path | None = None) -> None:
    entry, machine = PACKAGES[path.name]
    try:
        with ZipFile(path) as archive:
            entries = archive.infolist()
            if entry == MAC_ENTRY:
                verify_bundle(archive, entries, tag)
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
    package, executable, tag = sys.argv[1:]
    verify_package(Path(package), tag, Path(executable))
