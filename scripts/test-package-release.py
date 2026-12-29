#!/usr/bin/env python3
"""Exercise the release packager with tiny Windows and Linux executable headers."""

import hashlib
from copy import deepcopy
import io
import json
import os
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
from types import SimpleNamespace
from unittest.mock import patch
from urllib.parse import urlsplit
import zipfile

import archive_broker as broker
from release_archive import verify_and_unpack


ROOT = Path(__file__).resolve().parent.parent
WINDOWS = "x86_64-pc-windows-msvc"
LINUX = "x86_64-unknown-linux-gnu"
VERSION = "1.2.3-rc.1+build.2"
DOCS = {"install.md", "releasing.md", "release-notes.md", "release-validation.md"}


class WindowsMigrationTest(unittest.TestCase):
    def test_only_the_imported_sas_revision_may_rotate(self):
        smoke = runpy.run_path(str(ROOT / "scripts/smoke-windows-credentials.py"))
        check = smoke["require_rotation"]
        old = "00000000-0000-4000-8000-000000000001"
        new = "00000000-0000-4000-8000-000000000002"
        before = {"profiles": [{"id": "entra"}, {"id": "sas", "credential_revision": old}]}
        after = deepcopy(before)
        after["profiles"][1]["credential_revision"] = new
        check(before, after, "sas")
        for value in (None, "invalid", old, new.replace("4000", "1000")):
            invalid = deepcopy(after)
            invalid["profiles"][1]["credential_revision"] = value
            with self.subTest(value=value), self.assertRaises(smoke["CheckFailure"]):
                check(before, invalid, "sas")
        for index, field, value in [(0, "credential_revision", new), (1, "endpoint", "changed"),
                                    (1, "id", "other")]:
            invalid = deepcopy(after)
            invalid["profiles"][index][field] = value
            with self.subTest(field=field), self.assertRaises(smoke["CheckFailure"]):
                check(before, invalid, "sas")


class DiscoveryTest(unittest.TestCase):
    def test_guarded_inventory_is_exact_and_additive(self):
        smoke = runpy.run_path(str(ROOT / "scripts/smoke-release.py"))
        check = smoke["check_guarded_discovery"]
        writes = list(smoke["EXPECTED_WRITES"])
        local = list(smoke["EXPECTED_LOCAL_APPLY"])
        commands = list(smoke["EXPECTED_READS"]) + writes
        self.assertEqual(local[:4], ["profile.add", "profile.update", "profile.remove", "profile.import-legacy"])
        self.assertEqual([name for name in writes if name in local], local)
        self.assertNotIn("namespace.export", local)
        self.assertNotIn("entity.delete", local)
        self.assertEqual(writes[:3], ["message.send", "message.batch", "message.replay"])
        self.assertEqual(writes[17:20], ["rule.create", "rule.edit", "rule.delete"])
        views = ["view.save", "view.update", "view.rename", "view.remove"]
        settings = ["settings.set", "settings.import", "settings.export", "settings.reset"]
        self.assertEqual(writes[20:], views + settings + ["message.receive_and_settle", "message.bulk"])
        self.assertIn("session.stdio", commands)
        self.assertEqual(local[4:], views + settings)
        self.assertTrue({"namespace.summary", "message.export", "view.list", "view.apply"}
                        .issubset(smoke["EXPECTED_READS"]))
        self.assertTrue({"rule.list", "rule.show", "rule.preview"}.issubset(smoke["EXPECTED_READS"]))
        self.assertEqual(writes[7:17], [
            "entity.create", "entity.update", "entity.delete", "namespace.import",
            "message.schedule", "message.cancel-scheduled", "message.receive",
            "message.purge", "message.resubmit-all", "message.resend",
        ])
        self.assertTrue({"capabilities", "profile.list", "entity.list", "entity.get",
                         "message.peek", "message.validate", "message.preset",
                         "message.archive", "namespace.investigate", "namespace.find",
                         "namespace.trace", "namespace.reopen"}.issubset(smoke["EXPECTED_READS"]))
        self.assertEqual(len(commands), len(set(commands)))
        valid = {"access": "guarded_writes", "apply_flag": "--apply",
                 "stdio_apply_field": "approval.apply", "stdio_commands": list(smoke["EXPECTED_STDIO"]),
                 "demo": {"offline": True, "max_events": 250, "reset": "--events 0",
                          "stdio": "demo.stdio", "snapshot_command": "demo.message.peek"},
                 "commands": commands, "write_commands": writes, "local_apply_commands": local,
                 "exit_codes": {"partial_or_unknown": 6}}
        check(valid, "fixture")
        for name in ("payload.inspect", "payload.find", "payload.diff", "payload.export",
                     "settings.get", "diagnostics",
                     "demo.entity.list", "demo.entity.get", "demo.message.peek", "demo.stdio"):
            self.assertIn(name, smoke["EXPECTED_READS"])
            for field in ("commands", "write_commands", "local_apply_commands"):
                with self.subTest(field=field, extra=name), self.assertRaises(RuntimeError):
                    check({**valid, field: [*valid[field], name]}, "fixture")
        for field in ("commands", "write_commands", "local_apply_commands", "stdio_commands"):
            names = valid[field]
            with self.assertRaises(RuntimeError):
                check({k: v for k, v in valid.items() if k != field}, "fixture")
            for replacement in ([name for name in names if name != dropped] for dropped in names):
                with self.subTest(field=field, missing=set(names) - set(replacement)):
                    with self.assertRaises(RuntimeError):
                        check({**valid, field: replacement}, "fixture")
            for extra in (names[0], "settings.export", "future.unreviewed"):
                with self.assertRaises(RuntimeError):
                    check({**valid, field: names + [extra]}, "fixture")
        for change in ({"demo": None}, {"demo": {**valid["demo"], "offline": False}},
                       {"access": "read_write"}, {"apply_flag": None},
                       {"stdio_apply_field": "--apply"},
                       {"write_commands": writes[:-5] + settings[::-1] + writes[-1:]},
                       {"local_apply_commands": local[:-4] + settings[::-1]},
                       {"exit_codes": {}}, {"exit_codes": {"partial_or_unknown": 4}},
                       {"write_commands": writes[::-1]}, {"local_apply_commands": local[::-1]},
                       {"local_apply_commands": [*local[:-1], "entity.delete"]},
                       {"local_apply_commands": [*local, "namespace.export"]}):
            with self.assertRaises(RuntimeError):
                check({**valid, **change}, "fixture")


class ArchiveFixtureTest(unittest.TestCase):
    def test_requires_each_named_pass_and_one_complete_summary(self):
        names = ("first", "peer::second")
        lines = [b"running 2 tests", b"test first ... ok", b"test peer::second ... ok",
                 b"test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out"]
        self.assertEqual(broker.passed_names(lines, names, "test"), list(names))
        for bad in ([], lines[:-1], lines * 2, [*lines[:2], lines[1], lines[3]],
                    [*lines[:2], b"test peer::other ... ok", lines[3]],
                    [*lines[:2], b"test peer::second ... ignored", lines[3]],
                    [*lines[:-1], lines[-1].replace(b"0 ignored", b"1 ignored")]):
            with self.subTest(lines=bad), self.assertRaises(RuntimeError):
                broker.passed_names(bad, names, "test")

    def test_guarded_entry_routes_each_host(self):
        with tempfile.TemporaryDirectory() as directory:
            for windows in (False, True):
                with self.subTest(windows=windows):
                    self.check_host(Path(directory).resolve(), windows)

    def check_host(self, root, windows):
        member = root / ("sift-cli.exe" if windows else "sift-cli")
        member.write_bytes(b"synthetic member")
        member.chmod(0o700)
        env = {"SIFT_CLI_TEST_PRIVATE_VAULT": "1"}
        argv = ["archive_broker.py", str(member), "--archive-sha256", "a" * 64,
                "--member-sha256", broker.file_sha256(member)]
        if not windows:
            env.update(DBUS_SESSION_BUS_ADDRESS="private", SIFT_TEST_PRIVATE_BUS="private")
            argv.append("--linux-floci-peek")
        host = SimpleNamespace(name="nt" if windows else "posix", environ=env,
                               access=os.access, X_OK=os.X_OK)
        calls = []

        def reset(handler, ignore):
            self.assertEqual((handler, ignore), (None, False))
            calls.append("reset")
            return True

        def simulate(binary, environment, target, suite, args, label, required, *, floci=False):
            self.assertEqual(binary, member)
            self.assertEqual(environment, env)
            self.assertEqual(floci, label == "Linux Floci")
            if suite == "broker":
                self.assertEqual(args[-2:], ["--ignored", "--test-threads=1"])
                if label == "private loopbacks":
                    self.assertEqual(args[0], "loopback_")
                    self.assertTrue(all("loopback_" in name for name in required))
                else:
                    self.assertEqual(args[:-2], ["--exact", *required])
            calls.append(label)
            return list(required)

        def payload_fixture(command, *, env, stdin, **options):
            self.assertEqual(command[:2], [sys.executable, "-I"])
            self.assertEqual(len(command), 3)
            self.assertEqual(env["SIFT_CLI_TEST_BINARY"], str(member))
            self.assertEqual(stdin, subprocess.DEVNULL)
            self.assertTrue(options["check"])
            if command[2] == str(ROOT / "scripts/test-cli-compare-regions.py"):
                calls.append("compare regions")
                return SimpleNamespace(stdout=b'{"stdout_bytes": 624}')
            self.assertEqual(command[2], str(ROOT / "scripts/test-cli-copy-pages.py"))
            calls.append("copy pages")
            return SimpleNamespace(stdout=b'{"pages": 43}')

        kernel = SimpleNamespace(SetConsoleCtrlHandler=reset)
        api = SimpleNamespace(windll=SimpleNamespace(kernel32=kernel), WinError=OSError)
        with patch.object(sys, "argv", argv), patch.object(broker, "os", host), \
                patch.object(subprocess, "run", payload_fixture), \
                patch.object(broker, "ctypes", api), patch.object(broker, "run_archive_tests", simulate), \
                patch.object(sys, "stdout", io.StringIO()) as log:
            for invalid in (member.name, str(root / "missing" / member.name)):
                with patch.object(sys, "argv", [argv[0], invalid, *argv[2:]]), self.assertRaises(ValueError):
                    broker.main()
            with patch.dict(env, SIFT_CLI_TEST_PRIVATE_VAULT=""), self.assertRaises(ValueError):
                broker.main()
            if windows:
                with patch.object(kernel, "SetConsoleCtrlHandler", return_value=False), self.assertRaises(OSError):
                    broker.main()
            else:
                with patch.dict(env, DBUS_SESSION_BUS_ADDRESS="other"), self.assertRaises(ValueError):
                    broker.main()
            self.assertEqual(calls, [])
            broker.main()
            member.write_bytes(b"replaced")
            with self.assertRaises(ValueError):
                broker.main()
        expected = ["copy pages", "compare regions", "process", "payload", "process_settings",
                    "demo_workflows", "private loopbacks"]
        self.assertEqual(calls, ["reset", *expected] if windows else [*expected, "Linux Floci", broker.LOCKED_STORE])
        receipt = json.loads(log.getvalue().splitlines()[-1].split(": ", 1)[1])
        self.assertEqual(receipt["copy_pages"], {"pages": 43})
        self.assertEqual(receipt["compare_regions"], {"stdout_bytes": 624})
        self.assertEqual(receipt["process_suites"]["demo_workflows"], [
            "copy_and_move_follow_public_topic_rules_and_reset",
            "held_actions_refuse_foreign_handles_and_track_deferred_and_dead_letter_state",
            "sessions_keep_local_ownership_and_reset_on_release_and_expiry",
        ])
        peers = receipt["broker_tests"]
        self.assertEqual(len(peers), len(set(peers)))
        self.assertEqual(sum(name.startswith("dashboard::") for name in peers), 6)
        self.assertEqual("rule_peer::loopback_interrupted_rule_edit_windows_ctrl_c_never_claims_restoration" in peers,
                         windows)
        self.assertEqual(broker.LINUX_CANCELLATION in peers, not windows)
        self.assertTrue(set(broker.LOCK_FIXTURES).issubset(peers))
        self.assertEqual(broker.LOCK_PEER + "loopback_windows_console_cancellation_releases_an_owned_delivery"
                         in peers, windows)
        self.assertEqual("lock_session::loopback_stdio_closes_on_sigterm" in peers, not windows)
        self.assertEqual(sum(name.startswith("lock_session::floci_") for name in peers), 0 if windows else 2)
        self.assertNotIn(broker.SCHEDULE, peers)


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
        pe = bytearray(158)
        pe[:2], pe[60:64], pe[64:70] = b"MZ", (64).to_bytes(4, "little"), b"PE\0\0\x64\x86"
        pe[84:86], pe[88:90] = (70).to_bytes(2, "little"), b"\x0b\x02"
        pe[156] = 2
        (self.root / "sift.exe").write_bytes(pe)
        pe[156] = 3
        (self.root / "sift-cli.exe").write_bytes(pe)
        elf = bytearray(64)
        elf[:6], elf[16:20] = b"\x7fELF\x02\x01", b"\x03\x00\x3e\x00"
        (self.root / "sift").write_bytes(elf)
        (self.root / "sift-cli").write_bytes(elf + b"CLI")
        self.git("init", "--quiet")
        self.git("add", ".")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "-c", "commit.gpgSign=false", "commit", "--quiet", "-m", "Fixture")

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, text=True).strip()

    def changelog(self, text):
        (self.root / "CHANGELOG.md").write_text(text, encoding="utf-8")

    def package(self, target=LINUX, *, tag=None, output=None):
        ext = ".exe" if target == WINDOWS else ""
        command = [sys.executable, "scripts/package-release.py", "--binary", f"sift{ext}",
                   "--cli-binary", f"sift-cli{ext}",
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
        for target, suffix, ext in [(WINDOWS, ".zip", ".exe"), (LINUX, ".tar.gz", "")]:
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
                binaries = [f"sift{ext}", f"sift-cli{ext}"]
                self.assertEqual(set(members), {*binaries, "LICENSE", "THIRD_PARTY_NOTICES.md",
                                               "README.txt", "RELEASE.json", *(f"docs/{doc}" for doc in DOCS)})
                for name in binaries:
                    self.assertEqual(members[name], (self.root / name).read_bytes())
                manifest = json.loads(members.pop("RELEASE.json"))
                self.assertEqual(manifest["package_format_version"], 2)
                self.assertEqual(manifest["version"], VERSION)
                self.assertEqual(manifest["target"], target)
                self.assertEqual(manifest["git_revision"], self.git("rev-parse", "HEAD"))
                self.assertTrue(manifest["source_tree_dirty"])
                self.assertEqual(manifest["files"], {
                    path: hashlib.sha256(data).hexdigest() for path, data in members.items()
                })
                self.assert_packaged_links(members)

    def test_packager_rejects_wrong_cli_subsystem_or_machine(self):
        self.changelog(f"## [{VERSION}]\n\nFixture notes.\n")
        arm_elf = bytearray((self.root / "sift-cli").read_bytes())
        arm_elf[18:20] = b"\xb7\x00"
        for target, name, data, diagnostic in [
            (WINDOWS, "sift-cli.exe", (self.root / "sift.exe").read_bytes(), "console PE subsystem"),
            (LINUX, "sift-cli", arm_elf, "x86_64 little-endian ELF"),
        ]:
            with self.subTest(target=target):
                (self.root / name).write_bytes(data)
                result = self.package(target)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(diagnostic, result.stderr)
                self.assertFalse(self.output.exists())

    def test_extracted_archive_requires_the_hashed_cli_member(self):
        self.changelog(f"## [{VERSION}]\n\nFixture notes.\n")
        target = WINDOWS if os.name == "nt" else LINUX
        cli = "sift-cli.exe" if os.name == "nt" else "sift-cli"
        result = self.package(target)
        self.assertEqual(result.returncode, 0, result.stderr)
        archive, sidecar = map(Path, result.stdout.splitlines())
        destination = self.root / "unpacked"
        desktop, _ = verify_and_unpack(archive, destination)
        if target == LINUX:
            self.assertTrue(os.access(desktop, os.X_OK))
            self.assertTrue(os.access(desktop.with_name(cli), os.X_OK))
        files = self.read_members(archive)

        # Update the outer checksum as though a build stage produced this archive.
        manifest = json.loads(files["RELEASE.json"])
        del manifest["files"][cli]
        files["RELEASE.json"] = json.dumps(manifest).encode()
        if target == WINDOWS:
            with zipfile.ZipFile(archive, "w") as output:
                for name, data in files.items():
                    output.writestr(f"{desktop.parent.name}/{name}", data)
        else:
            with tarfile.open(archive, "w:gz") as output:
                for name, data in files.items():
                    member = tarfile.TarInfo(f"{desktop.parent.name}/{name}")
                    member.size = len(data)
                    output.addfile(member, io.BytesIO(data))
        sidecar.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
        with self.assertRaisesRegex(ValueError, "missing executable checksums"):
            verify_and_unpack(archive, self.root / "incomplete")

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
        self.assertEqual(sum(asset.distributable for asset in assets.values()), 4)
        for target, member, suffix in [(LINUX, "sift", ""), (WINDOWS, "sift.exe", ".exe")]:
            name = f"sift-{VERSION}-{target}{suffix}"
            data = (self.root / member).read_bytes()
            self.assertEqual(assets[name].data, data)
            self.assertEqual(assets[name + ".sha256"].data,
                             f"{hashlib.sha256(data).hexdigest()}  {name}\n".encode())


if __name__ == "__main__":
    unittest.main()
