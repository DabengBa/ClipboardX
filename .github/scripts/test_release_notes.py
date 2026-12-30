"""Check changelog boundaries and updater note budgets before packaging."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from generate_release_notes import (
    MAX_MANIFEST_NOTES_BYTES,
    build_manifest_summary,
    extract_from_changelog,
)


class ReleaseNotes(unittest.TestCase):
    def extract(self, text):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "CHANGELOG.md"
            path.write_text(text, encoding="utf-8")
            return extract_from_changelog(path, "v1.2.3")

    def test_heading_without_date_keeps_first_line(self):
        for heading in ("## [v1.2.3]", "## 1.2.3", "## [1.2.3] - 2026-01-01"):
            with self.subTest(heading=heading):
                self.assertEqual(
                    self.extract(f"## [v1.2.30]\nOther\n{heading}\nFirst\nSecond\n## [v1.2.2]\nOld"),
                    "First\nSecond",
                )

    def test_empty_section_cannot_borrow_previous_release_notes(self):
        self.assertEqual(self.extract("## [v1.2.3]\n## [v1.2.2]\nOld"), "")

    def test_bilingual_content_and_compare_link(self):
        body = "### 修复\n- 搜索\n\n---\n\n### Fixes\n- Search"
        self.assertEqual(
            build_manifest_summary(body + "\n\n**Full Changelog**: link", "v1.2.3"), body
        )

    def test_uneven_languages_fit_without_truncation(self):
        body = "### A\n" + "- abcdefghij\n" * 900 + "\n---\n\n### B\n- Short"
        self.assertEqual(build_manifest_summary(body, "v1.2.3"), body)

    def test_cli_writes_lf_and_counts_the_final_newline(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            changelog = directory / "CHANGELOG.md"
            body = "a" * (MAX_MANIFEST_NOTES_BYTES - 3) + "\nb"
            changelog.write_text("## [v1.2.3]\n\n" + body, encoding="utf-8")
            subprocess.run(
                [sys.executable, "-B", str(Path(__file__).resolve().with_name("generate_release_notes.py")),
                 "v1.2.3", "example/test", "notes.md", "summary.txt"],
                cwd=directory, check=True,
            )
            expected = (body + "\n").encode("utf-8")
            self.assertEqual((directory / "notes.md").read_bytes(), expected)
            self.assertEqual((directory / "summary.txt").read_bytes(), expected)
            self.assertEqual(len(expected), MAX_MANIFEST_NOTES_BYTES)

    def test_many_sections_share_one_utf8_budget(self):
        body = "\n---\n".join(f"### {i}\n" + "- 搜索\n" * 260 for i in range(20))
        result = build_manifest_summary(body, "v1.2.3")
        self.assertLessEqual(len(result.encode("utf-8")), MAX_MANIFEST_NOTES_BYTES)
        self.assertIn("### 19\n", result)
        self.assertTrue(result.endswith("- 搜索"))


if __name__ == "__main__":
    unittest.main()
