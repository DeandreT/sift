#!/usr/bin/env python3
"""Exercise the release packager with tiny Windows and Linux executable headers."""

import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
from urllib.parse import urlsplit
import zipfile


ROOT = Path(__file__).resolve().parent.parent
WINDOWS = "x86_64-pc-windows-msvc"
LINUX = "x86_64-unknown-linux-gnu"
VERSION = "1.2.3-rc.1+build.2"
DOCS = {"install.md", "releasing.md", "release-notes.md", "release-validation.md"}


class PackageReleaseTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.output = self.root / "target" / "release-artifacts"
        for name in ["scripts/package-release.py", "scripts/release_archive.py",
                     ".gitignore", "LICENSE", "THIRD_PARTY_NOTICES.md", "CHANGELOG.md",
                     *(f"docs/{doc}" for doc in DOCS)]:
            destination = self.root / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, destination)
        (self.root / "Cargo.toml").write_text(
            f'[workspace.package]\nversion = "{VERSION}"\n', encoding="utf-8"
        )
        pe = bytearray(70)
        pe[:2], pe[60:64], pe[64:] = b"MZ", (64).to_bytes(4, "little"), b"PE\0\0\x64\x86"
        elf = bytearray(64)
        elf[:6], elf[18:20] = b"\x7fELF\x02\x01", b"\x3e\x00"
        (self.root / "sift.exe").write_bytes(pe)
        (self.root / "sift").write_bytes(elf)
        self.git("init", "--quiet")
        self.git("add", ".")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "-c", "commit.gpgSign=false", "commit", "--quiet", "-m", "Fixture")

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, text=True).strip()

    def changelog(self, text):
        (self.root / "CHANGELOG.md").write_text(text, encoding="utf-8")

    def package(self, target=LINUX, *, tag=None, output=None):
        executable = "sift.exe" if target == WINDOWS else "sift"
        command = [sys.executable, "scripts/package-release.py", "--binary", executable,
                   "--target", target, "--output-dir", str(output or self.output)]
        if tag:
            command.extend(["--tag", tag])
        return subprocess.run(command, cwd=self.root, capture_output=True, text=True,
                              check=False)

    def test_missing_version_rejected(self):
        self.changelog(f"## [Unreleased]\n\nUpcoming.\n\n## [{VERSION}0]\n\nNot exact.\n")
        result = self.package()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"missing section for {VERSION}", result.stderr)
        self.assertFalse(self.output.exists())

    def test_duplicate_version_rejected(self):
        self.changelog(f"## [{VERSION}]\n\nFirst.\n\n## [{VERSION}] - 2026-12-03\n\nSecond.\n")
        result = self.package()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"duplicate sections for {VERSION}", result.stderr)
        self.assertFalse(self.output.exists())

    def test_exact_version_in_both_archives(self):
        self.changelog(
            f"# Changelog\n\n## [Unreleased]\n\nUpcoming.\n\n## [{VERSION}0]\n\nNot exact.\n\n"
            f"## [{VERSION}] - 2026-12-03\n\n### Fixes\n\nKeep café text.\n\n"
            "## [1.2.2]\n\nOlder.\n"
        )
        expected = f"# [{VERSION}] - 2026-12-03\n\n### Fixes\n\nKeep café text.\n".encode()
        for target, suffix, exe in [(WINDOWS, ".zip", "sift.exe"), (LINUX, ".tar.gz", "sift")]:
            with self.subTest(target=target):
                result = self.package(target, tag=f"v{VERSION}")
                self.assertEqual(result.returncode, 0, result.stderr)
                archive, sidecar = map(Path, result.stdout.splitlines())
                self.assertEqual(archive.name, f"sift-{VERSION}-{target}{suffix}")
                self.assertEqual(
                    sidecar.read_text().split(),
                    [hashlib.sha256(archive.read_bytes()).hexdigest(), archive.name],
                )
                members = self.read_members(archive)
                self.assertEqual(members["docs/release-notes.md"], expected)
                self.assertEqual(set(members), {exe, "LICENSE", "THIRD_PARTY_NOTICES.md", "README.txt", "RELEASE.json",
                                               *(f"docs/{doc}" for doc in DOCS)})
                manifest = json.loads(members.pop("RELEASE.json"))
                self.assertEqual(manifest["version"], VERSION)
                self.assertEqual(manifest["target"], target)
                self.assertEqual(manifest["git_revision"], self.git("rev-parse", "HEAD"))
                self.assertTrue(manifest["source_tree_dirty"])
                self.assertEqual(manifest["files"], {
                    path: hashlib.sha256(data).hexdigest() for path, data in members.items()
                })
                self.assert_packaged_links(members)

    def read_members(self, path):
        if path.suffix == ".zip":
            with zipfile.ZipFile(path) as archive:
                return {name.split("/", 1)[1]: archive.read(name) for name in archive.namelist()}
        with tarfile.open(path) as archive:
            return {member.name.split("/", 1)[1]: archive.extractfile(member).read()
                    for member in archive}

    def assert_packaged_links(self, members):
        for link in re.findall(r"docs/[\w-]+\.md", members["README.txt"].decode()):
            self.assertIn(link, members)
        for doc in DOCS:
            path = PurePosixPath("docs", doc)
            for link in re.findall(r"\]\(([^)\s]+)\)", members[str(path)].decode()):
                url = urlsplit(link)
                if url.scheme or url.netloc:
                    continue
                dest = path.parent / url.path if url.path else path
                self.assertIn(str(dest), members, (doc, link))
                if url.fragment:
                    headings = re.findall(r"^#{1,6} +(.+)$", members[str(dest)].decode(), re.M)
                    slugs = {re.sub(r"[^\w -]", "", title.lower()).replace(" ", "-")
                             for title in headings}
                    self.assertIn(url.fragment, slugs, (doc, link))

    def test_source_notes_pointer(self):
        self.assertIn(b"../CHANGELOG.md", (ROOT / "docs/release-notes.md").read_bytes())
        self.assertTrue((ROOT / "CHANGELOG.md").is_file())

    def test_checked_in_workspace_version_packages_without_tag(self):
        source = ROOT / "Cargo.toml"
        shutil.copyfile(source, self.root / source.name)
        version = tomllib.loads(source.read_text(encoding="utf-8"))["workspace"]["package"]["version"]
        result = self.package()
        self.assertEqual(result.returncode, 0, result.stderr)
        archive = Path(result.stdout.splitlines()[0])
        members = self.read_members(archive)
        self.assertTrue(members["docs/release-notes.md"].startswith(f"# [{version}]".encode()))
        self.assert_packaged_links(members)

    def test_real_archives_supply_verified_standalone_downloads(self):
        verify = runpy.run_path(str(ROOT / "scripts/draft-release.py"))["verify_candidates"]
        notes = f"## [{VERSION}]\n\nFixture notes.\n"
        self.changelog(notes)
        self.git("add", "CHANGELOG.md")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "-c", "commit.gpgSign=false", "commit", "--quiet", "-m", "Version notes")
        for target in (LINUX, WINDOWS):
            result = self.package(target, tag=f"v{VERSION}", output=self.output / f"sift-{target}")
            self.assertEqual(result.returncode, 0, result.stderr)

        assets, packaged = verify(self.output, self.git("rev-parse", "HEAD"), VERSION)
        self.assertEqual(packaged, notes.replace("## ", "# ", 1).encode())
        self.assertEqual(len(assets), 8)
        for target, member, suffix in [(LINUX, "sift", ""), (WINDOWS, "sift.exe", ".exe")]:
            name = f"sift-{VERSION}-{target}{suffix}"
            data = (self.root / member).read_bytes()
            self.assertEqual(assets[name].data, data)
            self.assertEqual(assets[name + ".sha256"].data,
                             f"{hashlib.sha256(data).hexdigest()}  {name}\n".encode())


if __name__ == "__main__":
    unittest.main()
