"""Bind the release inputs to one checked-out revision and workflow run before signing."""

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from verify_desktop_zip import verify_package


RECEIPT = "build-receipt.json"
WINDOWS_ARM = "clipboardx-windows-aarch64-portable.zip"
PACKAGES = {
    "release-windows-x86_64": {
        "clipboardx-windows-x86_64-portable.zip",
        "clipboardx-windows-x86_64-setup.exe",
    },
    "release-macos-universal": {
        f"clipboardx-macos-{arch}.{ext}"
        for arch in ("aarch64", "x86_64") for ext in ("zip", "dmg")
    },
    **{
        f"release-linux-{arch}": {
            f"clipboardx-linux-{arch}.{ext}" for ext in ("AppImage", "tar.gz")
        }
        for arch in ("aarch64", "x86_64")
    },
}


def package_names(folder: Path, group: str, recorded: bool) -> list[str]:
    if group not in PACKAGES or folder.is_symlink() or not folder.is_dir():
        raise ValueError(f"Invalid build group: {group}")
    names = {p.name for p in folder.iterdir()}
    expected = PACKAGES[group].copy()
    if group == "release-windows-x86_64" and WINDOWS_ARM in names:
        expected.add(WINDOWS_ARM)
    if names != expected.union({RECEIPT} if recorded else set()):
        raise ValueError(f"Unexpected or missing files in {group}")
    for name in names:
        path = folder / name
        if path.is_symlink() or not path.is_file() or not path.stat().st_size:
            raise ValueError(f"Invalid release input: {name}")
    return sorted(expected)


def receipt(folder: Path, names: list[str], group: str, tag: str, commit: str, run: str) -> bytes:
    if not tag or not re.fullmatch(r"[0-9a-f]{40}", commit) or not re.fullmatch(r"[1-9][0-9]*", run):
        raise ValueError("Invalid release identity")
    assets = {}
    for name in names:
        digest = hashlib.sha256()
        with (folder / name).open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
            assets[name] = {"bytes": stream.tell(), "sha256": digest.hexdigest()}
    data = {"group": group, "tag": tag, "commit": commit, "run": run, "assets": assets}
    return json.dumps(data, sort_keys=True, separators=(",", ":")).encode("utf-8")


def record(folder: Path, group: str, tag: str, commit: str, run: str) -> None:
    names = package_names(folder, group, False)
    data = receipt(folder, names, group, tag, commit, run)
    with (folder / RECEIPT).open("xb") as stream:
        stream.write(data)


def collect(source: Path, output: Path, tag: str, commit: str, run: str) -> None:
    if source.is_symlink() or {p.name for p in source.iterdir()} != PACKAGES.keys():
        raise ValueError("Unexpected or missing build group")
    if output.exists() or output.is_symlink():
        raise ValueError("Release output already exists")
    with tempfile.TemporaryDirectory(dir=output.parent) as staging:
        payload = Path(staging) / "assets"
        payload.mkdir()
        for group in PACKAGES:
            folder = source / group
            names = package_names(folder, group, True)
            for name in names:
                dest = payload / name
                with (folder / name).open("rb") as src, dest.open("xb") as dst:
                    shutil.copyfileobj(src, dst)
                if dest.suffix == ".zip":
                    verify_package(dest, tag)
            # Hash the bytes that will reach the signer, including the manual installers.
            expected = receipt(payload, names, group, tag, commit, run)
            with (folder / RECEIPT).open("rb") as stream:
                if stream.read(len(expected) + 1) != expected:
                    raise ValueError(f"Build receipt mismatch: {group}")
        payload.rename(output)


if __name__ == "__main__":
    mode, source, target = sys.argv[1:]
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    ref = os.environ["GITHUB_SHA"]
    if not re.fullmatch(r"[0-9a-f]{40}", ref):
        raise ValueError("Invalid workflow revision")
    tagged = subprocess.check_output(["git", "rev-parse", "--verify", ref + "^{commit}"], text=True)
    if revision != tagged.strip():
        raise ValueError("Release checkout differs from workflow commit")
    identity = (os.environ["GITHUB_REF_NAME"], revision, os.environ["GITHUB_RUN_ID"])
    if mode == "record":
        record(Path(source), target, *identity)
    elif mode == "collect":
        collect(Path(source), Path(target), *identity)
    else:
        raise ValueError("Expected record or collect")
