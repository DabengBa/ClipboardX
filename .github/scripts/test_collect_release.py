"""Exercise release collection with synthetic, platform-specific assets."""

import plistlib
import tempfile
import unittest
from pathlib import Path
from zipfile import ZipFile, ZipInfo

from collect_release import RECEIPT, collect, record
from verify_desktop_zip import MAC_ENTRY, MAC_ICON, MAC_INFO, MAC_SIGNATURE, WIN_ENTRY, verify_package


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


TAG = "v1.2.3"
COMMIT = "a" * 40
RUN = "831"
INFO = {
    "CFBundleIdentifier": "dev.clipboardx.app",
    "CFBundleExecutable": "ClipboardX",
    "CFBundleShortVersionString": "1.2.3",
    "CFBundleVersion": "1.2.3",
    "CFBundlePackageType": "APPL",
    "CFBundleIconFile": "AppIcon",
    "LSUIElement": True,
    "NSHighResolutionCapable": True,
}


def write_zip(path, arm, *, binary=None, info=None, omit=None, mode=0o100755):
    mac = "macos" in path.name
    with ZipFile(path, "w") as archive:
        payload = binary if binary is not None else executable(mac, arm)
        if not mac:
            archive.writestr(WIN_ENTRY, payload)
            return
        for name, data in ((MAC_ENTRY, payload), (MAC_ICON, b"icon"),
                           (MAC_SIGNATURE, b"seal"), (MAC_INFO, info or plistlib.dumps(INFO))):
            if name != omit:
                member = ZipInfo(name)
                member.create_system = 3
                member.external_attr = (mode if name == MAC_ENTRY else 0o100644) << 16
                archive.writestr(member, data)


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
            record(folder, folder.name, TAG, COMMIT, RUN)
        self.mac = self.source / "release-macos-universal/clipboardx-macos-aarch64.zip"
        self.win = self.source / "release-windows-x86_64/clipboardx-windows-x86_64-portable.zip"
        self.arm = self.source / "release-linux-aarch64/clipboardx-linux-aarch64.AppImage"
        self.wrong = self.source / "release-linux-x86_64" / self.arm.name

    def assert_rejected(self):
        with self.assertRaises(ValueError):
            collect(self.source, self.output, TAG, COMMIT, RUN)
        self.assertFalse(self.output.exists())

    def test_preserves_exact_bytes(self):
        collect(self.source, self.output, TAG, COMMIT, RUN)
        self.assertEqual({p.name: p.read_bytes() for p in self.output.iterdir()}, self.expected)

    def test_rejects_same_size_change_in_every_build_group(self):
        for pattern in ("*.exe", "*.dmg", "*.AppImage", "*.tar.gz"):
            for path in self.source.rglob(pattern):
                with self.subTest(asset=path.name):
                    data = path.read_bytes()
                    path.write_bytes(data[:-1] + bytes([data[-1] ^ 1]))
                    with self.assertRaisesRegex(ValueError, "Build receipt mismatch"):
                        collect(self.source, self.output, TAG, COMMIT, RUN)
                    self.assertFalse(self.output.exists())
                    path.write_bytes(data)

    def test_rejects_other_valid_executable_in_portable_package(self):
        write_zip(self.win, False, binary=executable(False, False) + b"other")
        with self.assertRaisesRegex(ValueError, "Build receipt mismatch"):
            collect(self.source, self.output, TAG, COMMIT, RUN)
        self.assertFalse(self.output.exists())

    def test_rejects_stale_or_reassigned_receipt(self):
        path = self.arm.parent / RECEIPT
        original = path.read_bytes()
        for old, new in ((TAG, "v1.2.4"), (COMMIT, "b" * 40), ('"831"', '"832"'),
                         ("release-linux-aarch64", "release-linux-x86_64")):
            with self.subTest(old=old):
                changed = original.replace(old.encode(), new.encode())
                self.assertNotEqual(changed, original)
                path.write_bytes(changed)
                self.assert_rejected()
        path.write_bytes(original + b"!")
        self.assert_rejected()
        path.unlink()
        self.assert_rejected()

    def test_record_never_overwrites_a_previous_build(self):
        folder = self.win.parent
        with self.assertRaises(ValueError):
            record(folder, folder.name, TAG, COMMIT, RUN)
        collect(self.source, self.output, TAG, COMMIT, RUN)
        self.assertEqual({p.name: p.read_bytes() for p in self.output.iterdir()}, self.expected)

    def test_refuses_existing_output_and_cleans_partial_collection(self):
        self.output.mkdir()
        keep = self.output / "keep"
        keep.write_bytes(b"existing")
        with self.assertRaises(ValueError):
            collect(self.source, self.output, TAG, COMMIT, RUN)
        self.assertEqual(keep.read_bytes(), b"existing")
        keep.unlink()
        self.output.rmdir()
        self.arm.write_bytes(b"wrong")
        self.assert_rejected()
        self.assertEqual(list(self.source.parent.iterdir()), [self.source])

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
        self.assert_rejected()
        (path.parent / RECEIPT).unlink()
        record(path.parent, path.parent.name, TAG, COMMIT, RUN)
        collect(self.source, self.output, TAG, COMMIT, RUN)
        self.assertEqual((self.output / name).read_bytes(), path.read_bytes())

    def assert_invalid_zip(self):
        # Isolate package validation from the independent build provenance check.
        for folder in (self.mac.parent, self.win.parent):
            (folder / RECEIPT).unlink()
            record(folder, folder.name, TAG, COMMIT, RUN)
        self.assert_rejected()

    def test_wrong_architecture_in_correct_build_group(self):
        for path, arm in ((self.mac, False), (self.win, True)):
            with self.subTest(package=path.name):
                write_zip(path, arm)
                self.assert_invalid_zip()
                path.write_bytes(self.expected[path.name])

    def test_rejects_missing_and_ambiguous_entry_points(self):
        with ZipFile(self.mac, "a") as archive:
            archive.writestr(MAC_ENTRY.lower(), executable(True, True))
        self.assert_invalid_zip()
        with ZipFile(self.mac, "w") as archive:
            archive.writestr("ClipboardX", executable(True, True))
        self.assert_invalid_zip()

    def test_macos_requires_complete_executable_bundle(self):
        for name in (MAC_ENTRY, MAC_INFO, MAC_ICON, MAC_SIGNATURE):
            with self.subTest(missing=name):
                write_zip(self.mac, True, omit=name)
                self.assert_invalid_zip()
        for mode in (0o100644, 0o120777):
            write_zip(self.mac, True, mode=mode)
            self.assert_invalid_zip()

    def test_macos_checks_release_identity_and_ui_flags(self):
        for key, value in INFO.items():
            with self.subTest(field=key):
                wrong = False if value is True else "incorrect"
                write_zip(self.mac, True, info=plistlib.dumps({**INFO, key: wrong}))
                self.assert_invalid_zip()
        write_zip(self.mac, True)
        with self.assertRaises(ValueError):
            collect(self.source, self.output, "v1.2.4", COMMIT, RUN)

    def test_macos_rejects_unreadable_or_ambiguous_metadata(self):
        duplicate = plistlib.dumps(INFO).replace(
            b"</dict>", b"<key>CFBundleExecutable</key><string>ClipboardX</string></dict>")
        for data in (b"bad metadata", duplicate, b"x" * ((1 << 20) + 1)):
            write_zip(self.mac, True, info=data)
            self.assert_invalid_zip()
        write_zip(self.mac, True)
        with ZipFile(self.mac, "a") as archive:
            archive.writestr(MAC_INFO.lower(), plistlib.dumps(INFO))
        self.assert_invalid_zip()

    def test_macos_reads_resource_checksums_before_collecting(self):
        data = self.mac.read_bytes()
        self.assertEqual(data.count(b"seal"), 1)
        self.mac.write_bytes(data.replace(b"seal", b"xxxx"))
        self.assert_invalid_zip()

    def test_rejects_non_regular_and_additional_windows_payloads(self):
        link = ZipInfo(WIN_ENTRY)
        link.external_attr = 0o120777 << 16
        with ZipFile(self.win, "w") as archive:
            archive.writestr(link, executable(False, False))
        self.assert_invalid_zip()
        write_zip(self.win, False)
        with ZipFile(self.win, "a") as archive:
            archive.writestr("extra.dll", b"unexpected")
        self.assert_invalid_zip()

    def test_rejects_malformed_package_and_truncated_header(self):
        self.win.write_bytes(b"invalid")
        self.assert_invalid_zip()
        with ZipFile(self.win, "w") as archive:
            archive.writestr(WIN_ENTRY, b"MZ")
        self.assert_invalid_zip()

    def test_compares_complete_executable_with_build(self):
        source = self.source.parent / "app"
        for path in (self.mac, self.win):
            data = executable(path == self.mac, path == self.mac) + bytes(70000)
            write_zip(path, path == self.mac, binary=data)
            source.write_bytes(data)
            verify_package(path, TAG, source)
            source.write_bytes(data[:-1] + b"x")
            with self.assertRaisesRegex(ValueError, "differs from build"):
                verify_package(path, TAG, source)


if __name__ == "__main__":
    unittest.main()
