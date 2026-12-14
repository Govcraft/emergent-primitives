"""Check drift detection and installation layout without network access."""

import hashlib
import tempfile
import unittest
import zipfile
from pathlib import Path

from skill import REFERENCE, check, package


class SkillTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.source = self.root / "emergent"
        self.guide = self.source / "references/primitives.md"
        self.guide.parent.mkdir(parents=True)
        self.guide.write_text("## echo (Handler)\n\nEcho one event.\n")
        (self.source / "SKILL.md").write_text(
            "---\nname: emergent\n---\n[Flags](references/marketplace.md)\n"
        )
        self.manifest = self.root / "primitives/echo/manifest.toml"
        self.manifest.parent.mkdir(parents=True)
        self.manifest.write_text(
            '[primitive]\nname="echo"\nkind="handler"\ndescription="Echo"\n'
            '[messages]\nsubscribes=["request"]\npublishes=["reply"]\n'
            '[[args]]\nlong="subscribe"\nshort="s"\nrequired=true\ndescription="Input"\n'
        )
        check(self.root, self.source, update=True)

    def test_catalog_changes_require_updated_flags_and_topics(self):
        original = self.manifest.read_text()
        for old, new in [
            ('subscribe"', 'listen"'),
            ("reply", "answer"),
            ("true", "false"),
        ]:
            with self.subTest(old=old):
                self.manifest.write_text(original.replace(old, new))
                with self.assertRaisesRegex(ValueError, "Stale"):
                    check(self.root, self.source)

    def test_regeneration_cannot_hide_missing_guidance(self):
        another = self.root / "primitives/second/manifest.toml"
        another.parent.mkdir()
        another.write_text(self.manifest.read_text().replace("echo", "second"))
        with self.assertRaisesRegex(ValueError, "Missing usage section"):
            check(self.root, self.source, update=True)

    def test_empty_usage_section_fails(self):
        self.guide.write_text("## echo (Handler)\n\n## Next\n\nOther content.\n")
        with self.assertRaisesRegex(ValueError, "Missing usage section"):
            check(self.root, self.source)

    def test_broken_links_fail(self):
        self.guide.write_text(self.guide.read_text() + "[Missing](other.md)")
        with self.assertRaisesRegex(ValueError, "Unpackaged"):
            check(self.root, self.source)

    def test_archive_round_trip(self):
        (self.source / ".env").write_text("excluded")
        dest = self.root / "dist"
        files = check(self.root, self.source)
        package(self.source, files, dest)
        path = dest / "emergent-skill.zip"
        first = path.read_bytes()
        package(self.source, files, dest)
        self.assertEqual(first, path.read_bytes())
        self.assertEqual(
            (dest / "emergent-skill.zip.sha256").read_text(),
            f"{hashlib.sha256(first).hexdigest()}  {path.name}\n",
        )
        with zipfile.ZipFile(path) as archive:
            self.assertEqual(
                set(archive.namelist()),
                {
                    "emergent/SKILL.md",
                    "emergent/references/primitives.md",
                    "emergent/" + REFERENCE,
                },
            )
            archive.extractall(dest)
        check(self.root, dest / "emergent")


if __name__ == "__main__":
    unittest.main()
