"""Validate build origins before collecting release assets for signing."""

import shutil
import sys
from pathlib import Path

from verify_desktop_zip import verify_package


def inventory(source: Path, tag: str) -> list[Path]:
    packages = {
        "release-windows-x86_64": {
            "clipboardx-windows-x86_64-portable.zip",
            "clipboardx-windows-x86_64-setup.exe",
        },
        "release-macos-universal": {
            f"clipboardx-macos-{arch}.{ext}"
            for arch in ("aarch64", "x86_64")
            for ext in ("zip", "dmg")
        },
    }
    for arch in ("aarch64", "x86_64"):
        packages[f"release-linux-{arch}"] = {
            f"clipboardx-linux-{arch}.{ext}" for ext in ("AppImage", "tar.gz")
        }
    if source.is_symlink() or {p.name for p in source.iterdir()} != packages.keys():
        raise ValueError("Unexpected or missing build group")
    files = []
    names = set()
    for group, expected in packages.items():
        folder = source / group
        if folder.is_symlink() or not folder.is_dir():
            raise ValueError(f"Invalid build directory: {group}")
        if group == "release-windows-x86_64":
            optional = "clipboardx-windows-aarch64-portable.zip"
            if (folder / optional).exists():
                expected.add(optional)
        if {p.name for p in folder.iterdir()} != expected:
            raise ValueError(f"Unexpected or missing files in {group}")
        for name in sorted(expected):
            asset = folder / name
            if name in names or asset.is_symlink() or not asset.is_file() or not asset.stat().st_size:
                raise ValueError(f"Invalid release asset: {name}")
            if asset.suffix == ".zip":
                verify_package(asset, tag)
            names.add(name)
            files.append(asset)
    return files


def collect(source: Path, output: Path, tag: str) -> None:
    files = inventory(source, tag)
    output.mkdir()
    for asset in files:
        with asset.open("rb") as src, (output / asset.name).open("xb") as dst:
            shutil.copyfileobj(src, dst)


if __name__ == "__main__":
    collect(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3])
