"""Exercise the planner with an offline Rust workspace and temporary archives."""

import tempfile
import unittest
from pathlib import Path

from release import archive, command, digest, inputs, inventory, select, verify

TARGET = "x86_64-unknown-linux-gnu"


def manifest(name, version="1.0.0"):
    filename = archive(name, version, TARGET)
    return {"primitive": {"version": version}, "binaries": {"targets": {TARGET: filename}}}


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def test_resolved_dependencies_and_non_runtime_edits(self):
        root = self.root
        command(root, "git", "init", "-q")
        (root / "Cargo.toml").write_text(
            '[workspace]\nresolver="3"\nmembers=["primitives/core-lib","primitives/alpha","primitives/beta"]\n'
            '[workspace.package]\nversion="1.0.0"\n'
        )
        for name in ["core-lib", "alpha", "beta", "viewer"]:
            path = root / "primitives" / name
            path.mkdir(parents=True)
            if name != "core-lib":
                (path / "manifest.toml").write_text(f'[binaries]\ntargets=["{TARGET}"]\n')
            if name == "viewer":
                (path / "main.ts").write_text("console.log(1)")
                continue
            (path / "src").mkdir()
            (path / "src" / ("lib.rs" if name == "core-lib" else "main.rs")).write_text(
                "fn main() {}"
            )
            config = f'[package]\nname="{name}"\nversion.workspace=true\nedition="2024"\n'
            if name != "core-lib":
                section = "dependencies" if name == "alpha" else "dev-dependencies"
                config += f'[{section}]\ncore-lib={{path="../core-lib", version="1.0.0"}}\n'
            (path / "Cargo.toml").write_text(config)
        command(root, "git", "add", ".")
        command(root, "cargo", "generate-lockfile", "--offline")
        current = inventory(root)
        previous = {n: manifest(n) for n in current}
        old = inputs(root)
        # A release bump includes matching local path requirements.
        for path in root.rglob("Cargo.toml"):
            path.write_text(path.read_text().replace("1.0.0", "1.1.0"))
        command(root, "cargo", "generate-lockfile", "--offline")
        viewer = root / "primitives/viewer"
        (viewer / "viewer_test.ts").write_text("Deno.test('example', () => {});")
        (viewer / "README.md").write_text("New documentation")
        command(root, "git", "add", ".")
        reuse, jobs = select(current, old, inputs(root), previous)
        self.assertEqual((set(reuse), jobs), (set(current), []))
        (root / "primitives/core-lib/src/lib.rs").write_text("pub fn new_api() {}")
        (viewer / "main.ts").write_text("console.log(2)")
        reuse, jobs = select(current, old, inputs(root), previous)
        self.assertEqual(reuse, {"beta": "1.0.0"})
        self.assertEqual(len(jobs), 1)
        self.assertEqual(jobs[0]["rust"], ["alpha"])
        self.assertEqual(jobs[0]["deno"], ["viewer"])

    def test_fresh_build_and_changed_targets(self):
        current = {"a": ("rust", [TARGET]), "b": ("deno", [TARGET, "aarch64-apple-darwin"])}
        previous = {"b": manifest("b"), "removed": manifest("removed")}
        for old in [{}, {"b": 1}]:
            reuse, jobs = select(current, old, {"b": 1}, previous)
            self.assertFalse(reuse)
            self.assertEqual(len(jobs), 2)
            self.assertEqual(jobs[0]["rust"], ["a"])
            self.assertEqual(jobs[1]["deno"], ["b"])

    def test_macos_runner_preserves_both_apple_targets(self):
        targets = ["x86_64-apple-darwin", "aarch64-apple-darwin"]
        _, jobs = select({"a": ("rust", targets)}, {}, {}, {})
        self.assertEqual(
            {job["target"]: job["os"] for job in jobs},
            {target: "macos-15-intel" for target in targets},
        )

    def test_reused_checksums_and_complete_archive_set(self):
        root = self.root
        old = root / archive("a", "1.0.0", TARGET)
        new = root / archive("b", "1.2.0", TARGET)
        (root / "manifests.toml").write_text(
            'version = "1.2.0"\n[manifests.a.primitive]\nversion="1.0.0"\n'
            f'[manifests.a.binaries.targets]\n{TARGET}="{old.name}"\n'
            '[manifests.b.primitive]\nversion="1.2.0"\n'
            f'[manifests.b.binaries.targets]\n{TARGET}="{new.name}"\n'
        )
        old.write_bytes(b"reused")
        prior = {old.name: digest(old)}
        reuse = {"a": "1.0.0"}
        with self.assertRaisesRegex(ValueError, "archives"):
            verify(root, reuse, prior)
        new.write_bytes(b"fresh")
        with self.assertRaisesRegex(ValueError, "checksum"):
            verify(root, reuse, {})
        verify(root, reuse, prior)
        self.assertEqual(
            (root / "checksums.txt").read_text(),
            "".join(f"{digest(p)}  {p.name}\n" for p in [old, new]),
        )
        old.write_bytes(b"tampered")
        with self.assertRaisesRegex(ValueError, "checksum"):
            verify(root, reuse, prior)
        (root / "extra.tar.gz").touch()
        with self.assertRaisesRegex(ValueError, "archives"):
            verify(root, reuse, prior)


if __name__ == "__main__":
    unittest.main()
