"""Exercise release collection with synthetic, platform-specific assets."""

import tempfile
import unittest
from pathlib import Path

from collect_release import collect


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
                self.expected[path.name] = member.encode()
                path.write_bytes(self.expected[path.name])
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
        (self.source / "release-windows-x86_64" / name).write_bytes(b"optional")
        collect(self.source, self.output)
        self.assertEqual((self.output / name).read_bytes(), b"optional")


if __name__ == "__main__":
    unittest.main()
