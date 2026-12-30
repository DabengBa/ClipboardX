#!/usr/bin/env python3
"""Reject mismatched Linux release architectures, payloads and manifest entries."""

import argparse
import hashlib
import json
import tarfile
import zlib
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import urlsplit

MACHINES = {"x86_64": 62, "aarch64": 183}


def check_header(header, path, arch, appimage=False):
    if (len(header) != 64 or header[:7] != b"\x7fELF\x02\x01\x01"
            or int.from_bytes(header[18:20], "little") != MACHINES[arch]):
        raise ValueError(f"{path}: expected a little-endian ELF64 for {arch}")
    if appimage and header[8:11] != b"AI\x02":
        raise ValueError(f"{path}: missing type 2 AppImage marker")


def check_elf(path, arch, appimage=False):
    with path.open("rb") as stream:
        check_header(stream.read(64), path, arch, appimage)


def digest(stream):
    result = hashlib.sha256()
    for block in iter(lambda: stream.read(1024 * 1024), b""):
        result.update(block)
    return result.hexdigest()


def check_tarball(source, tar, arch, binary):
    """Read one gzip member, including its trailer, without buffering the executable."""
    decoder = zlib.decompressobj(16 + zlib.MAX_WBITS)

    def read_chunk(size):
        while not decoder.eof:
            data = decoder.unconsumed_tail or source.read(64 * 1024)
            if not data:
                raise ValueError(f"{tar}: truncated gzip stream")
            chunk = decoder.decompress(data, size)
            if chunk:
                return chunk
        if decoder.unused_data or source.read(1):
            raise ValueError(f"{tar}: unexpected bytes after gzip stream")
        return b""

    def read_exact(size):
        result = bytearray()
        while len(result) < size:
            chunk = read_chunk(size - len(result))
            if not chunk:
                raise ValueError(f"{tar}: truncated tar entry")
            result.extend(chunk)
        return bytes(result)

    entry = tarfile.TarInfo.frombuf(read_exact(512), "utf-8", "strict")
    if (entry.name != "clipboardx" or entry.type not in (tarfile.REGTYPE, tarfile.AREGTYPE)
            or not entry.mode & 0o111 or not 64 <= entry.size <= 256 * 1024 * 1024
            or (binary is not None and entry.size != binary.stat().st_size)):
        raise ValueError(f"{tar}: invalid executable in tarball")
    header = read_exact(64)
    check_header(header, tar, arch)
    actual = hashlib.sha256(header)
    remaining = entry.size - len(header)
    while remaining:
        chunk = read_chunk(min(remaining, 1024 * 1024))
        if not chunk:
            raise ValueError(f"{tar}: incomplete executable")
        actual.update(chunk)
        remaining -= len(chunk)
    if binary is not None:
        with binary.open("rb") as original:
            if actual.hexdigest() != digest(original):
                raise ValueError(f"{tar}: tarball binary differs from release build")
    if any(read_exact(-entry.size % 512)):
        raise ValueError(f"{tar}: invalid entry padding")
    padding = 0
    while chunk := read_chunk(16384):
        padding += len(chunk)
        if padding > 1024 * 1024 or any(chunk):
            raise ValueError(f"{tar}: invalid end padding or additional entry")
    if padding < 1024 or padding % 512:
        raise ValueError(f"{tar}: incomplete tar end marker")


def check_dist(directory, arch, binary=None):
    stem = f"clipboardx-linux-{arch}"
    check_elf(directory / f"{stem}.AppImage", arch, appimage=True)
    tar = directory / f"{stem}.tar.gz"
    try:
        with tar.open("rb") as source:
            check_tarball(source, tar, arch, binary)
    except (tarfile.TarError, zlib.error) as error:
        raise ValueError(f"{tar}: invalid release archive") from error


def check_collected(directory):
    for arch in MACHINES:
        check_dist(directory, arch)


def check_manifest(path):
    assets = json.loads(path.read_text(encoding="utf-8"))["assets"]
    for arch in MACHINES:
        for suffix, extension in [("", "AppImage"), ("-tarball", "tar.gz")]:
            key = f"linux-{arch}{suffix}"
            asset = assets.get(key)
            file = path.parent / f"clipboardx-linux-{arch}.{extension}"
            if not asset or not urlsplit(asset["url"]).path.endswith("/" + file.name):
                raise ValueError(f"{key}: missing or incorrectly mapped asset")
            with file.open("rb") as source:
                if (asset["size_bytes"] != file.stat().st_size
                        or asset["sha256_hex"] != digest(source)
                        or len(bytes.fromhex(asset["signature_hex"])) != 64):
                    raise ValueError(f"{key}: metadata does not match artifact")


def must_reject(function, *args):
    try:
        function(*args)
    except ValueError:
        return
    raise AssertionError(f"{function.__name__} accepted invalid release data")


def self_test():
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        manifest = root / "clipboardx-manifest.json"
        assets = {}
        for arch, machine in MACHINES.items():
            binary = root / "clipboardx"
            header = bytearray(64)
            header[:7] = b"\x7fELF\x02\x01\x01"
            header[18:20] = machine.to_bytes(2, "little")
            binary.write_bytes(header)
            check_elf(binary, arch)
            must_reject(check_elf, binary, arch, True)
            other = next(key for key in MACHINES if key != arch)
            must_reject(check_elf, binary, other)
            stem = f"clipboardx-linux-{arch}"
            image = root / f"{stem}.AppImage"
            header[8:11] = b"AI\x02"
            image.write_bytes(header)
            tar = root / f"{stem}.tar.gz"
            with tarfile.open(tar, "w:gz", format=tarfile.GNU_FORMAT) as archive:
                entry = archive.gettarinfo(str(binary), arcname="clipboardx")
                entry.mode = 0o755
                with binary.open("rb") as source:
                    archive.addfile(entry, source)
            check_dist(root, arch, binary)
            original = tar.read_bytes()
            damaged = bytearray(original)
            damaged[-8] ^= 1
            for bad in (original[:-8], damaged, original + b"x", original * 2):
                tar.write_bytes(bad)
                must_reject(check_dist, root, arch, binary)
                must_reject(check_dist, root, arch)
            tar.write_bytes(original)
            binary.write_bytes(header)
            must_reject(check_dist, root, arch, binary)
            for suffix, file in [("", image), ("-tarball", tar)]:
                assets[f"linux-{arch}{suffix}"] = {
                    "url": f"https://example.invalid/{file.name}",
                    "sha256_hex": hashlib.sha256(file.read_bytes()).hexdigest(),
                    "size_bytes": file.stat().st_size,
                    "signature_hex": "00" * 64,
                }
        check_collected(root)
        for arch in MACHINES:
            other = next(key for key in MACHINES if key != arch)
            for extension in ("AppImage", "tar.gz"):
                target = root / f"clipboardx-linux-{arch}.{extension}"
                original = target.read_bytes()
                target.write_bytes((root / f"clipboardx-linux-{other}.{extension}").read_bytes())
                must_reject(check_collected, root)
                target.write_bytes(original)
        manifest.write_text(json.dumps({"assets": assets}), encoding="utf-8")
        check_manifest(manifest)
        assets["linux-aarch64"]["url"] = assets["linux-x86_64"]["url"]
        manifest.write_text(json.dumps({"assets": assets}), encoding="utf-8")
        must_reject(check_manifest, manifest)
        del assets["linux-aarch64"]
        manifest.write_text(json.dumps({"assets": assets}), encoding="utf-8")
        must_reject(check_manifest, manifest)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--arch", choices=MACHINES)
    mode.add_argument("--collected", type=Path)
    mode.add_argument("--manifest", type=Path)
    mode.add_argument("--self-test", action="store_true")
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--dist", type=Path)
    args = parser.parse_args()
    if args.self_test:
        self_test()
    elif args.collected:
        check_collected(args.collected)
    elif args.manifest:
        check_manifest(args.manifest)
    else:
        if not args.binary:
            parser.error("--arch requires --binary")
        check_elf(args.binary, args.arch)
        if args.dist:
            check_dist(args.dist, args.arch, args.binary)
    print("Linux release asset verification passed")


if __name__ == "__main__":
    main()
