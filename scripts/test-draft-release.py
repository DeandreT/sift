#!/usr/bin/env python3
"""Exercise the draft release publisher without contacting GitHub."""

from contextlib import redirect_stdout
from contextlib import contextmanager
import io
import json
from pathlib import Path
import runpy
import tarfile
import tempfile
import unittest
import zipfile


helper = runpy.run_path(str(Path(__file__).with_name("draft-release.py")))
GitHub = helper["GitHub"]
attach = helper["attach"]
digest = helper["digest"]
verify_candidates = helper["verify_candidates"]
PLATFORMS = helper["PLATFORMS"]
NOTES_PATH = helper["NOTES_PATH"]
VERSION = "0.2.0"
TAG = f"v{VERSION}"
REVISION = "a" * 40
ANNOTATED = "b" * 40
NOTES = "# Preview\n\nPackage révision notes.\n\n".encode()
WINDOWS_DOWNLOAD = f"sift-{VERSION}-x86_64-pc-windows-msvc.exe"
LINUX_DOWNLOAD = f"sift-{VERSION}-x86_64-unknown-linux-gnu"


def executable_fixture(target):
    if target.endswith("windows-msvc"):
        data = bytearray(70)
        data[:2], data[60:64], data[64:] = b"MZ", (64).to_bytes(4, "little"), b"PE\0\0\x64\x86"
    else:
        data = bytearray(64)
        data[:6], data[18:20] = b"\x7fELF\x02\x01", b"\x3e\x00"
    return bytes(data) + target.encode()


class FakeGitHub(GitHub):
    def __init__(self):
        self.commit = REVISION
        self.draft = None
        self.uploaded = {}
        self.writes = []
        self.interrupt_after = None
        self.duplicate = False
        self.publish_after = None

    def request(self, endpoint, *, method="GET", payload=None, asset=None):
        if endpoint == f"/git/ref/tags/{TAG}":
            return {"object": {"type": "tag", "sha": ANNOTATED}}
        if endpoint == f"/git/tags/{ANNOTATED}":
            return {"object": {"type": "commit", "sha": self.commit}}
        if endpoint == "/releases?per_page=100&page=1":
            return [self.draft.copy()] if self.draft else []
        if endpoint == "/releases" and method == "POST":
            assert payload["draft"] and payload["prerelease"]
            assert self.draft is None
            self.writes.append(("create", payload))
            self.draft = {"id": 123, **payload}
            return self.draft.copy()
        if endpoint == "/releases/123":
            if self.publish_after == len(self.uploaded):
                self.draft["draft"] = False
            return self.draft.copy()
        if endpoint == "/releases/123/assets?per_page=100&page=1":
            entries = list(self.uploaded.values())
            return entries + entries[:1] if self.duplicate else entries
        if endpoint == "/releases/123/assets" and method == "POST":
            assert self.draft["draft"] and asset.name not in self.uploaded
            if self.interrupt_after == len(self.uploaded):
                raise ValueError("simulated interrupted upload")
            self.writes.append(("attach", asset))
            self.uploaded[asset.name] = {
                "name": asset.name, "size": len(asset.data), "state": "uploaded",
                "digest": f"sha256:{digest(asset.data)}",
            }
            return self.uploaded[asset.name].copy()
        raise AssertionError(f"unexpected API call: {method} {endpoint}")


class DraftSafety(unittest.TestCase):
    def setUp(self):
        self.directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(redirect_stdout(io.StringIO()))
        self.github = FakeGitHub()
        self.write_artifacts()

    def write_artifacts(self, *, override=None, windows_notes=NOTES, duplicate=False,
                        corrupt=False, wrong_binary=False):
        for target, (extension, exe) in PLATFORMS.items():
            directory = self.directory / f"sift-{target}"
            directory.mkdir(exist_ok=True)
            root = f"sift-{VERSION}-{target}"
            archive = directory / f"{root}{extension}"
            members = {
                exe: executable_fixture(target) if not wrong_binary else b"wrong architecture",
                NOTES_PATH: windows_notes if extension == ".zip" else NOTES,
            }
            manifest = {
                "package_format_version": 1, "version": VERSION, "target": target,
                "git_revision": REVISION, "source_tree_dirty": False,
                "files": {name: digest(data) for name, data in members.items()},
                **(override or {}),
            }
            members["RELEASE.json"] = json.dumps(manifest).encode()
            if extension == ".zip":
                with zipfile.ZipFile(archive, "w") as output:
                    for name, data in members.items():
                        output.writestr(f"{root}/{name}", data)
            else:
                with tarfile.open(archive, "w:gz") as output:
                    for name, data in list(members.items()) + ([(exe, members[exe])] if duplicate else []):
                        info = tarfile.TarInfo(f"{root}/{name}")
                        info.size = len(data)
                        output.addfile(info, io.BytesIO(data))
            checksum = "0" * 64 if corrupt else digest(archive.read_bytes())
            archive.with_name(archive.name + ".sha256").write_bytes(
                f"{checksum}  {archive.name}\n".encode(),
            )

    def run_release(self):
        candidate, notes = verify_candidates(self.directory, REVISION, VERSION)
        attach(self.github, TAG, REVISION, candidate, notes)

    def test_new_draft_and_identical_retry(self):
        self.run_release()
        self.assertEqual(self.github.draft["body"].encode(), NOTES)
        self.assertEqual(self.github.draft["target_commitish"], REVISION)
        self.assertEqual(len(self.github.writes), 9)
        self.github.writes.clear()
        self.run_release()
        self.assertEqual(self.github.writes, [])

    def test_resumes_partial_draft_without_touching_existing_bytes(self):
        # A draft with the original four archive assets can resume by adding
        # only the four new assets, then retry without writing anything.
        self.github.interrupt_after = 4
        with self.assertRaisesRegex(ValueError, "interrupted"):
            self.run_release()
        verified = self.github.uploaded.copy()
        self.github.interrupt_after = None
        self.github.writes.clear()
        self.run_release()
        extras = {name for basename in (WINDOWS_DOWNLOAD, LINUX_DOWNLOAD)
                  for name in (basename, basename + ".sha256")}
        self.assertTrue(extras.isdisjoint(verified))
        self.assertEqual([operation for operation, _ in self.github.writes], ["attach"] * 4)
        self.assertEqual({asset.name for _, asset in self.github.writes}, extras)
        self.assertEqual(len(self.github.uploaded), 8)
        self.assertEqual({name: self.github.uploaded[name] for name in verified}, verified)
        self.assertEqual(self.github.draft["body"].encode(), NOTES)

    def test_standalone_bytes_and_sidecars_match_archive_members(self):
        assets, notes = verify_candidates(self.directory, REVISION, VERSION)
        self.assertEqual(notes, NOTES)
        for name, target in [(WINDOWS_DOWNLOAD, "x86_64-pc-windows-msvc"),
                             (LINUX_DOWNLOAD, "x86_64-unknown-linux-gnu")]:
            extension, exe = PLATFORMS[target]
            root = f"sift-{VERSION}-{target}"
            archive_name = root + extension
            original = self.directory / f"sift-{target}" / archive_name
            self.assertEqual(assets[archive_name].data, original.read_bytes())
            self.assertEqual(assets[archive_name + ".sha256"].data,
                             original.with_name(archive_name + ".sha256").read_bytes())
            if extension == ".zip":
                with zipfile.ZipFile(original) as archive:
                    data = archive.read(f"{root}/{exe}")
            else:
                with tarfile.open(original) as archive:
                    data = archive.extractfile(f"{root}/{exe}").read()
            self.assertEqual(assets[name].data, data)
            self.assertEqual(assets[name + ".sha256"].data, f"{digest(data)}  {name}\n".encode())

    def test_conflicting_direct_download_blocks_all_missing_assets(self):
        self.run_release()
        expected = self.github.uploaded[WINDOWS_DOWNLOAD]
        self.github.uploaded = {WINDOWS_DOWNLOAD: expected.copy()}
        self.github.writes.clear()
        for update in [{"size": expected["size"] + 1}, {"digest": "sha256:" + "0" * 64}]:
            with self.subTest(update=update):
                self.github.uploaded[WINDOWS_DOWNLOAD] = {**expected, **update}
                with self.assertRaisesRegex(ValueError, "conflicting or unverifiable"):
                    self.run_release()
                self.assertEqual(self.github.writes, [])

    def test_refuses_conflict_duplicate_or_unverified_asset_before_uploading_missing_assets(self):
        self.run_release()
        name, original = self.github.uploaded.popitem()
        self.github.writes.clear()
        other = next(iter(self.github.uploaded))
        original_other = self.github.uploaded[other]
        for changes in ({"size": -1}, {"digest": "sha256:" + "0" * 64},
                        {"digest": None}):
            with self.subTest(changes=changes):
                self.github.uploaded[other] = {**original_other, **changes}
                with self.assertRaisesRegex(ValueError, "conflicting or unverifiable"):
                    self.run_release()
                self.assertEqual(self.github.writes, [])
                self.assertNotIn(name, self.github.uploaded)
        self.github.uploaded[other] = original_other
        self.github.duplicate = True
        with self.assertRaisesRegex(ValueError, "duplicate release asset"):
            self.run_release()
        self.assertEqual(self.github.writes, [])
        self.assertNotIn(original, self.github.uploaded.values())

    def test_zero_byte_starter_blocks_all_uploads_without_being_deleted(self):
        self.run_release()
        self.github.uploaded.clear()
        self.github.writes.clear()
        # Pick the last candidate: if preflight were interleaved with uploading,
        # earlier missing files would be added before this conflict was found.
        assets, _ = verify_candidates(self.directory, REVISION, VERSION)
        name = next(reversed(assets))
        placeholder = {"name": name, "size": 0, "state": "starter", "digest": None}
        self.github.uploaded[name] = placeholder.copy()
        with self.assertRaisesRegex(ValueError, "conflicting or unverifiable"):
            self.run_release()
        self.assertEqual(self.github.writes, [])
        self.assertEqual(self.github.uploaded, {name: placeholder})

    def test_refuses_published_or_different_notes_even_with_no_assets(self):
        self.run_release()
        self.github.uploaded.clear()
        self.github.writes.clear()
        self.github.draft["draft"] = False
        with self.assertRaisesRegex(ValueError, "published release"):
            self.run_release()
        self.github.draft["draft"] = True
        self.github.draft["body"] = NOTES.decode().rstrip()
        with self.assertRaisesRegex(ValueError, "draft release notes"):
            self.run_release()
        self.assertEqual(self.github.writes, [])

    def test_refuses_invalid_candidates_before_creating_draft(self):
        for kwargs, error in [
            ({"corrupt": True}, "invalid candidate SHA-256"),
            ({"duplicate": True}, "duplicate archive member"),
            ({"windows_notes": NOTES.rstrip()}, "notes do not match"),
            ({"override": {"source_tree_dirty": True}}, "clean tagged build"),
            ({"override": {"git_revision": ANNOTATED}}, "clean tagged build"),
            ({"override": {"version": "0.2.1"}}, "clean tagged build"),
            ({"override": {"target": "wrong"}}, "clean tagged build"),
            ({"override": {"files": None}}, "incomplete archive manifest"),
            ({"wrong_binary": True}, "x86_64 little-endian ELF"),
            ({"override": {"files": {"sift": "0" * 64, NOTES_PATH: digest(NOTES)}}}, "invalid member SHA-256"),
        ]:
            with self.subTest(kwargs=kwargs):
                self.write_artifacts(**kwargs)
                with self.assertRaisesRegex(ValueError, error):
                    self.run_release()
                self.assertEqual(self.github.writes, [])

    def test_refuses_moved_remote_tag_before_writing(self):
        self.github.commit = "c" * 40
        with self.assertRaisesRegex(ValueError, "remote tag"):
            self.run_release()
        self.assertEqual(self.github.writes, [])

    def test_stops_when_draft_was_published_between_uploads(self):
        self.github.publish_after = 1
        with self.assertRaisesRegex(ValueError, "published release"):
            self.run_release()
        self.assertEqual([operation for operation, _ in self.github.writes], ["create", "attach"])
        self.assertEqual(len(self.github.uploaded), 1)

    def test_rest_create_body_preserves_trailing_newlines(self):
        github = GitHub("example/sift", "synthetic-test-token")

        @contextmanager
        def respond(request, *, timeout):
            self.assertEqual(request.full_url, "https://api.github.com/repos/example/sift/releases")
            self.assertEqual(request.method, "POST")
            payload = json.loads(request.data)
            self.assertEqual(payload["body"].encode(), NOTES)
            self.assertIs(payload["draft"], True)
            yield io.BytesIO(request.data)

        github.client.open = respond
        self.assertEqual(github.create(TAG, REVISION, NOTES.decode())["body"].encode(), NOTES)


if __name__ == "__main__":
    unittest.main()
