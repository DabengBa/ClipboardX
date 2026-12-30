"""Exercise release collection with synthetic, platform-specific assets."""

import tempfile
import unittest
from pathlib import Path
from zipfile import ZipFile, ZipInfo

from collect_release import collect
from verify_desktop_zip import MAC_ENTRY, WIN_ENTRY, verify_package


def executable(mac, arm):
    data = bytearray(512)
    if mac:
        data[:4] = bytes.fromhex("cffaedfe")
        data[4:8] = bytes.fromhex("0c000001" if arm else "07000001")
        data[12] = 2
    else:
        data[:2] = b"MZ"
        data[60] = 128
        data[128:134] = bytes.fromhex("5045000064aa" if arm else "504500006486")
        data[152:154] = bytes.fromhex("0b02")
    return bytes(data)


def write_zip(path, arm):
    mac = "macos" in path.name
    with ZipFile(path, "w") as archive:
        archive.writestr(MAC_ENTRY if mac else WIN_ENTRY, executable(mac, arm))
        if mac:
            archive.writestr("ClipboardX.app/Contents/Info.plist", b"metadata")


class ReleaseCollection(unittest.TestCase):
    def setUp(self):
        sandbox = tempfile.TemporaryDirectory()
        self.addCleanup(sandbox.cleanup)
        self.source = Path(sandbox.name) / "inputs"
        self.output = self.source.parent / "artifacts"
        self.expected = {}
        for group, members in {
            "windows-x86_64": ("windows-x86_64-portable.zip", "windows-x86_64-setup.exe"),
            "macos-universal": ("macos-x86_64.zip", "macos-x86_64.dmg",
                                "macos-aarch64.zip", "macos-aarch64.dmg"),
            "linux-x86_64": ("linux-x86_64.AppImage", "linux-x86_64.tar.gz"),
            "linux-aarch64": ("linux-aarch64.AppImage", "linux-aarch64.tar.gz"),
        }.items():
            folder = self.source / ("release-" + group)
            folder.mkdir(parents=True)
            for member in members:
                path = folder / ("clipboardx-" + member)
                if member.endswith(".zip"):
                    write_zip(path, "aarch64" in member)
                else:
                    path.write_bytes(member.encode())
                self.expected[path.name] = path.read_bytes()
        self.mac = self.source / "release-macos-universal/clipboardx-macos-aarch64.zip"
        self.win = self.source / "release-windows-x86_64/clipboardx-windows-x86_64-portable.zip"
        self.arm = self.source / "release-linux-aarch64/clipboardx-linux-aarch64.AppImage"
        self.wrong = self.source / "release-linux-x86_64" / self.arm.name

    def assert_rejected(self):
        with self.assertRaises(ValueError):
            collect(self.source, self.output)
        self.assertFalse(self.output.exists())

    def test_preserves_exact_bytes(self):
        collect(self.source, self.output)
        self.assertEqual({p.name: p.read_bytes() for p in self.output.iterdir()}, self.expected)

    def test_duplicate_from_other_build(self):
        self.wrong.write_bytes(b"other build")
        self.assert_rejected()

    def test_wrong_build_without_duplicate(self):
        self.arm.rename(self.wrong)
        self.assert_rejected()

    def test_missing_empty_or_nested_asset(self):
        self.arm.unlink()
        self.assert_rejected()
        self.arm.touch()
        self.assert_rejected()
        self.arm.unlink()
        self.arm.mkdir()
        self.assert_rejected()

    def test_symlink_in_place_of_file(self):
        self.arm.unlink()
        self.arm.symlink_to(self.wrong.parent / "clipboardx-linux-x86_64.AppImage")
        self.assert_rejected()

    def test_optional_windows_portable(self):
        name = "clipboardx-windows-aarch64-portable.zip"
        path = self.win.with_name(name)
        write_zip(path, True)
        collect(self.source, self.output)
        self.assertEqual((self.output / name).read_bytes(), path.read_bytes())

    def test_wrong_architecture_in_correct_build_group(self):
        for path, arm in ((self.mac, False), (self.win, True)):
            with self.subTest(package=path.name):
                write_zip(path, arm)
                self.assert_rejected()
                path.write_bytes(self.expected[path.name])

    def test_rejects_missing_and_ambiguous_entry_points(self):
        with ZipFile(self.mac, "a") as archive:
            archive.writestr(MAC_ENTRY.lower(), executable(True, True))
        self.assert_rejected()
        with ZipFile(self.mac, "w") as archive:
            archive.writestr("ClipboardX", executable(True, True))
        self.assert_rejected()

    def test_rejects_non_regular_and_additional_windows_payloads(self):
        link = ZipInfo(WIN_ENTRY)
        link.external_attr = 0o120777 << 16
        with ZipFile(self.win, "w") as archive:
            archive.writestr(link, executable(False, False))
        self.assert_rejected()
        write_zip(self.win, False)
        with ZipFile(self.win, "a") as archive:
            archive.writestr("extra.dll", b"unexpected")
        self.assert_rejected()

    def test_rejects_malformed_package_and_truncated_header(self):
        self.win.write_bytes(b"invalid")
        self.assert_rejected()
        with ZipFile(self.win, "w") as archive:
            archive.writestr(WIN_ENTRY, b"MZ")
        self.assert_rejected()

    def test_compares_complete_executable_with_build(self):
        source = self.source.parent / "app"
        for path, entry in ((self.mac, MAC_ENTRY), (self.win, WIN_ENTRY)):
            data = executable(path == self.mac, path == self.mac) + bytes(70000)
            with ZipFile(path, "w") as archive:
                archive.writestr(entry, data)
            source.write_bytes(data)
            verify_package(path, source)
            source.write_bytes(data[:-1] + b"x")
            with self.assertRaisesRegex(ValueError, "differs from build"):
                verify_package(path, source)


if __name__ == "__main__":
    unittest.main()
