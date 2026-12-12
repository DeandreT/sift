#!/usr/bin/env python3
"""Exercise the draft release publisher without contacting GitHub."""

from contextlib import contextmanager, redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import runpy
import sys
import tarfile
import tempfile
import unittest
from urllib.error import HTTPError
import zipfile


helper = runpy.run_path(str(Path(__file__).with_name("draft-release.py")))
CosignSigner = helper["CosignSigner"]
GitHub = helper["GitHub"]
OIDC_ISSUER = helper["OIDC_ISSUER"]
attach = helper["attach"]
digest = helper["digest"]
main = helper["main"]
stage_distributables = helper["stage_distributables"]
stage_draft_downloads = helper["stage_draft_downloads"]
verify_candidates = helper["verify_candidates"]
PLATFORMS = helper["PLATFORMS"]
NOTES_PATH = helper["NOTES_PATH"]
VERSION = "0.2.0"
TAG = f"v{VERSION}"
REVISION = "a" * 40
ANNOTATED = "b" * 40
NOTES = "# Preview\n\nPackage révision notes.\n\n".encode()
WINDOWS_ARCHIVE = f"sift-{VERSION}-x86_64-pc-windows-msvc.zip"
LINUX_ARCHIVE = f"sift-{VERSION}-x86_64-unknown-linux-gnu.tar.gz"
WINDOWS_DOWNLOAD = f"sift-{VERSION}-x86_64-pc-windows-msvc.exe"
LINUX_DOWNLOAD = f"sift-{VERSION}-x86_64-unknown-linux-gnu"
DISTRIBUTABLES = (LINUX_ARCHIVE, WINDOWS_ARCHIVE, LINUX_DOWNLOAD, WINDOWS_DOWNLOAD)
CERT_IDENTITY = f"https://github.com/DeandreT/sift/.github/workflows/release.yml@refs/tags/{TAG}"


STUB_COSIGN_SOURCE = """\
import hashlib
import json
import os
from pathlib import Path
import sys

config = json.loads(Path(os.environ["STUB_COSIGN_CONFIG"]).read_text(encoding="utf-8"))
log_path = Path(config["log_path"])
counter_path = Path(config["counter_path"])
argv = sys.argv[1:]

with log_path.open("a", encoding="utf-8") as log:
    log.write(json.dumps(argv) + "\\n")

if not argv:
    sys.stderr.write("missing subcommand\\n")
    raise SystemExit(2)

cmd = argv[0]
if cmd == "sign-blob":
    if "--yes" not in argv:
        sys.stderr.write("missing --yes\\n")
        raise SystemExit(2)
    bundle_idx = argv.index("--bundle") + 1
    bundle_path = Path(argv[bundle_idx])
    artifact_path = Path(argv[-1])
    if config.get("fail_sign_for") == artifact_path.name:
        sys.stderr.write(f"simulated sign failure for {artifact_path.name}\\n")
        raise SystemExit(1)
    count = int(counter_path.read_text(encoding="utf-8")) + 1 if counter_path.exists() else 1
    counter_path.write_text(str(count), encoding="utf-8")
    if config.get("corrupt_sign_for") == artifact_path.name:
        bundle_path.write_bytes(b"not-valid-bundle-json")
        raise SystemExit(0)
    payload = {
        "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
        "artifact_sha256": hashlib.sha256(artifact_path.read_bytes()).hexdigest(),
        "certificate_identity": config.get("sign_identity", config["expected_identity"]),
        "certificate_oidc_issuer": config.get("sign_issuer", config["expected_issuer"]),
        "nonce": f"rekor-entry-{count}",
    }
    bundle_path.write_text(json.dumps(payload, sort_keys=True) + "\\n", encoding="utf-8")
    raise SystemExit(0)

if cmd == "verify-blob":
    bundle_path = Path(argv[argv.index("--bundle") + 1])
    identity = argv[argv.index("--certificate-identity") + 1]
    issuer = argv[argv.index("--certificate-oidc-issuer") + 1]
    artifact_path = Path(argv[-1])
    try:
        payload = json.loads(bundle_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        sys.stderr.write(f"malformed bundle: {exc}\\n")
        raise SystemExit(1)
    actual_sha = hashlib.sha256(artifact_path.read_bytes()).hexdigest()
    if payload.get("artifact_sha256") != actual_sha:
        sys.stderr.write("signature digest mismatch\\n")
        raise SystemExit(1)
    if payload.get("certificate_identity") != identity:
        sys.stderr.write("certificate identity mismatch\\n")
        raise SystemExit(1)
    if payload.get("certificate_oidc_issuer") != issuer:
        sys.stderr.write("certificate OIDC issuer mismatch\\n")
        raise SystemExit(1)
    raise SystemExit(0)

sys.stderr.write(f"unexpected subcommand: {cmd}\\n")
raise SystemExit(2)
"""


def executable_fixture(target, subsystem=2):
    if target.endswith("windows-msvc"):
        data = bytearray(158)
        data[:2], data[60:64], data[64:70] = b"MZ", (64).to_bytes(4, "little"), b"PE\0\0\x64\x86"
        data[84:86], data[88:90] = (70).to_bytes(2, "little"), b"\x0b\x02"
        data[156] = subsystem
    else:
        data = bytearray(64)
        data[:6], data[16:20] = b"\x7fELF\x02\x01", b"\x03\x00\x3e\x00"
    return bytes(data) + target.encode()


class FakeGitHub(GitHub):
    def __init__(self):
        self.commit = REVISION
        self.draft = None
        self.uploaded = {}
        self.asset_bytes = {}
        self.next_asset_id = 1000
        self.writes = []
        self.downloads = []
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
            self.next_asset_id += 1
            asset_id = self.next_asset_id
            self.asset_bytes[asset_id] = asset.data
            self.uploaded[asset.name] = {
                "id": asset_id, "name": asset.name, "size": len(asset.data),
                "state": "uploaded", "digest": f"sha256:{digest(asset.data)}",
            }
            return self.uploaded[asset.name].copy()
        raise AssertionError(f"unexpected API call: {method} {endpoint}")

    def download_asset(self, asset_id, *, max_bytes=1024 * 1024):
        self.downloads.append(asset_id)
        data = self.asset_bytes[asset_id]
        if len(data) > max_bytes:
            raise ValueError(f"GitHub asset {asset_id} exceeds maximum allowed size")
        return data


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

    def run_release(self, *, signer=None):
        candidate, notes = verify_candidates(self.directory, REVISION, VERSION)
        attach(self.github, TAG, REVISION, candidate, notes, signer=signer)

    def test_signed_archive_handoff_reads_back_exact_asset_ids(self):
        signer, _ = self.make_cosign_stub()
        self.run_release(signer=signer)
        candidate, _ = verify_candidates(self.directory, REVISION, VERSION)
        writes = list(self.github.writes)
        tree = "c" * 40
        destination = self.directory / "signed-downloads"
        stage_draft_downloads(self.github, 123, TAG, REVISION, tree, candidate, signer, destination)
        expected_ids = []
        for target, (extension, _) in PLATFORMS.items():
            receipt = json.loads((destination / target / "draft-receipt.json").read_text())
            self.assertEqual((receipt["tag"], receipt["revision"], receipt["tree"], receipt["target"]),
                             (TAG, REVISION, tree, target))
            archive = f"sift-{VERSION}-{target}{extension}"
            for name in (archive, f"{archive}.sha256", f"{archive}.bundle"):
                entry = self.github.uploaded[name]
                expected_ids.append(entry["id"])
                data = self.github.asset_bytes[entry["id"]]
                self.assertEqual((destination / target / name).read_bytes(), data)
                self.assertEqual(receipt["assets"][name], {"id": entry["id"], "sha256": digest(data)})
        self.assertEqual(self.github.downloads, expected_ids)
        self.assertEqual(self.github.writes, writes)
        self.assertEqual(len(self.github.uploaded), 12)

    def test_signed_archive_handoff_never_substitutes_local_build_bytes(self):
        signer, _ = self.make_cosign_stub()
        self.run_release(signer=signer)
        candidate, _ = verify_candidates(self.directory, REVISION, VERSION)
        asset_id = self.github.uploaded[LINUX_ARCHIVE]["id"]
        original = self.github.asset_bytes[asset_id]
        self.github.asset_bytes[asset_id] = bytes([original[0] ^ 1]) + original[1:]
        with self.assertRaisesRegex(ValueError, "conflicting or unverifiable release asset"):
            stage_draft_downloads(
                self.github, 123, TAG, REVISION, "c" * 40, candidate, signer,
                self.directory / "signed-downloads",
            )
        self.assertEqual(self.github.downloads, [asset_id])

    def make_cosign_stub(self, **overrides):
        stub_dir = Path(self.enterContext(tempfile.TemporaryDirectory()))
        stub_path = stub_dir / "cosign"
        log_path = stub_dir / "calls.jsonl"
        counter_path = stub_dir / "counter.txt"
        config_path = stub_dir / "config.json"
        config = {
            "log_path": str(log_path),
            "counter_path": str(counter_path),
            "expected_identity": CERT_IDENTITY,
            "expected_issuer": OIDC_ISSUER,
            **overrides,
        }
        config_path.write_text(json.dumps(config), encoding="utf-8")
        stub_path.write_text(f"#!{sys.executable}\n{STUB_COSIGN_SOURCE}", encoding="utf-8")
        stub_path.chmod(0o755)
        old_env = os.environ.get("STUB_COSIGN_CONFIG")
        os.environ["STUB_COSIGN_CONFIG"] = str(config_path)

        def restore_env():
            if old_env is None:
                os.environ.pop("STUB_COSIGN_CONFIG", None)
            else:
                os.environ["STUB_COSIGN_CONFIG"] = old_env

        self.addCleanup(restore_env)
        signer = CosignSigner(
            certificate_identity=CERT_IDENTITY,
            certificate_oidc_issuer=OIDC_ISSUER,
            executable=str(stub_path),
        )
        return signer, log_path

    def read_cosign_calls(self, log_path):
        if not log_path.exists():
            return []
        return [json.loads(line) for line in log_path.read_text(encoding="utf-8").splitlines() if line]

    def clear_cosign_calls(self, log_path):
        if log_path.exists():
            log_path.unlink()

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

    def test_cosign_signs_verifies_and_uploads_twelve_assets(self):
        signer, log_path = self.make_cosign_stub()
        self.run_release(signer=signer)

        expected_bundles = {f"{name}.bundle" for name in DISTRIBUTABLES}
        self.assertEqual(len(self.github.writes), 13)
        self.assertEqual(self.github.writes[0][0], "create")
        self.assertEqual(len(self.github.uploaded), 12)
        self.assertTrue(expected_bundles <= self.github.uploaded.keys())

        calls = self.read_cosign_calls(log_path)
        sign_calls = [call for call in calls if call[0] == "sign-blob"]
        verify_calls = [call for call in calls if call[0] == "verify-blob"]
        self.assertEqual(len(sign_calls), 4)
        self.assertEqual(len(verify_calls), 4)
        for call in sign_calls:
            self.assertIn("--yes", call)
            self.assertIn("--bundle", call)
        for call in verify_calls:
            self.assertEqual(call[call.index("--certificate-identity") + 1], CERT_IDENTITY)
            self.assertEqual(call[call.index("--certificate-oidc-issuer") + 1], OIDC_ISSUER)

        # Every uploaded .bundle must cryptographically verify against the exact distributable.
        assets, _ = verify_candidates(self.directory, REVISION, VERSION)
        with tempfile.TemporaryDirectory() as tmp:
            for name in DISTRIBUTABLES:
                bundle_name = f"{name}.bundle"
                artifact_path = Path(tmp) / name
                bundle_path = Path(tmp) / bundle_name
                artifact_path.write_bytes(assets[name].data)
                bundle_path.write_bytes(self.github.asset_bytes[self.github.uploaded[bundle_name]["id"]])
                signer.verify_blob(artifact_path, bundle_path)

    def test_cosign_retry_idempotence_and_partial_bundle_resume(self):
        signer, log_path = self.make_cosign_stub()
        # Simulate an interrupted upload after 8 standard assets + 2 bundles.
        self.github.interrupt_after = 10
        with self.assertRaisesRegex(ValueError, "interrupted"):
            self.run_release(signer=signer)
        self.assertEqual(len(self.github.uploaded), 10)
        initial_uploaded = {name: entry.copy() for name, entry in self.github.uploaded.items()}
        initial_bytes = dict(self.github.asset_bytes)
        existing_bundles = {name for name in initial_uploaded if name.endswith(".bundle")}
        missing_bundles = {f"{name}.bundle" for name in DISTRIBUTABLES} - existing_bundles
        self.assertEqual(len(existing_bundles), 2)
        self.assertEqual(len(missing_bundles), 2)

        # Resume: verify the 2 existing remote bundles (do not re-sign them),
        # sign + verify + attach ONLY the 2 missing bundles.
        self.github.interrupt_after = None
        self.github.writes.clear()
        self.github.downloads.clear()
        self.clear_cosign_calls(log_path)
        self.run_release(signer=signer)

        self.assertEqual([op for op, _ in self.github.writes], ["attach", "attach"])
        self.assertEqual({asset.name for _, asset in self.github.writes}, missing_bundles)
        self.assertEqual(len(self.github.downloads), 2)
        calls = self.read_cosign_calls(log_path)
        self.assertEqual(len([call for call in calls if call[0] == "sign-blob"]), 2)
        self.assertEqual(len([call for call in calls if call[0] == "verify-blob"]), 4)
        for name in existing_bundles:
            self.assertEqual(self.github.uploaded[name], initial_uploaded[name])
            self.assertEqual(self.github.asset_bytes[self.github.uploaded[name]["id"]], initial_bytes[initial_uploaded[name]["id"]])

        # Full retry after all 12 assets exist (even with earlier distinct nonces/timestamps):
        # 0 writes and 0 sign-blob calls.
        all_before = {name: entry.copy() for name, entry in self.github.uploaded.items()}
        self.github.writes.clear()
        self.github.downloads.clear()
        self.clear_cosign_calls(log_path)
        self.run_release(signer=signer)

        self.assertEqual(self.github.writes, [])
        self.assertEqual(len(self.github.downloads), 4)
        calls = self.read_cosign_calls(log_path)
        self.assertEqual([call for call in calls if call[0] == "sign-blob"], [])
        self.assertEqual(len([call for call in calls if call[0] == "verify-blob"]), 4)
        self.assertEqual(self.github.uploaded, all_before)

    def test_cosign_preexisting_different_nonce_bundles_accepted_without_resigning(self):
        signer, log_path = self.make_cosign_stub()
        self.run_release(signer=signer)
        # Replace every remote bundle with valid bundles minted with completely different
        # timestamps/nonces (simulating an earlier run's Fulcio cert + Rekor entry).
        assets, _ = verify_candidates(self.directory, REVISION, VERSION)
        for index, name in enumerate(DISTRIBUTABLES, start=100):
            bundle_name = f"{name}.bundle"
            earlier_bundle = (json.dumps({
                "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
                "artifact_sha256": digest(assets[name].data),
                "certificate_identity": CERT_IDENTITY,
                "certificate_oidc_issuer": OIDC_ISSUER,
                "nonce": f"earlier-run-timestamp-{index}",
            }, sort_keys=True) + "\n").encode("utf-8")
            asset_id = self.github.uploaded[bundle_name]["id"]
            self.github.asset_bytes[asset_id] = earlier_bundle
            self.github.uploaded[bundle_name] = {
                "id": asset_id,
                "name": bundle_name,
                "size": len(earlier_bundle),
                "state": "uploaded",
                "digest": f"sha256:{digest(earlier_bundle)}",
            }

        self.github.writes.clear()
        self.clear_cosign_calls(log_path)
        self.run_release(signer=signer)
        self.assertEqual(self.github.writes, [])
        calls = self.read_cosign_calls(log_path)
        self.assertEqual([call for call in calls if call[0] == "sign-blob"], [])
        self.assertEqual(len([call for call in calls if call[0] == "verify-blob"]), 4)

    def test_cosign_rejects_invalid_remote_bundle_before_any_writes_or_signing(self):
        signer, log_path = self.make_cosign_stub()
        self.run_release(signer=signer)
        assets, _ = verify_candidates(self.directory, REVISION, VERSION)
        # Drop the last bundle so a real write would happen if preflight did not stop first.
        missing_bundle = f"{DISTRIBUTABLES[-1]}.bundle"
        target_dist = DISTRIBUTABLES[0]
        target_bundle = f"{target_dist}.bundle"
        self.github.uploaded.pop(missing_bundle)
        original_entry = self.github.uploaded[target_bundle].copy()
        asset_id = original_entry["id"]
        original_bytes = self.github.asset_bytes[asset_id]

        def make_bundle(*, sha=digest(assets[target_dist].data), identity=CERT_IDENTITY, issuer=OIDC_ISSUER):
            return (json.dumps({
                "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
                "artifact_sha256": sha,
                "certificate_identity": identity,
                "certificate_oidc_issuer": issuer,
                "nonce": "tampered",
            }) + "\n").encode("utf-8")

        cases = [
            ("wrong_artifact_bytes", make_bundle(sha="0" * 64), None),
            ("wrong_identity", make_bundle(identity="https://github.com/DeandreT/sift/.github/workflows/release.yml@refs/tags/v0.1.9"), None),
            ("wrong_issuer", make_bundle(issuer="https://accounts.google.com"), None),
            ("corrupt_json", b"{corrupted-bundle", None),
            ("starter_placeholder", b"", {"state": "starter", "size": 0, "digest": None}),
            ("metadata_digest_mismatch", original_bytes, {"digest": "sha256:" + "f" * 64}),
        ]
        for label, bad_bytes, entry_override in cases:
            with self.subTest(case=label):
                self.github.writes.clear()
                self.clear_cosign_calls(log_path)
                self.github.asset_bytes[asset_id] = bad_bytes
                if entry_override is not None:
                    self.github.uploaded[target_bundle] = {**original_entry, **entry_override}
                else:
                    self.github.uploaded[target_bundle] = {
                        "id": asset_id,
                        "name": target_bundle,
                        "size": len(bad_bytes),
                        "state": "uploaded",
                        "digest": f"sha256:{digest(bad_bytes)}",
                    }
                with self.assertRaisesRegex(ValueError, "conflicting or unverifiable"):
                    self.run_release(signer=signer)
                self.assertEqual(self.github.writes, [])
                self.assertNotIn(missing_bundle, self.github.uploaded)
                calls = self.read_cosign_calls(log_path)
                self.assertEqual([call for call in calls if call[0] == "sign-blob"], [])

    def test_cosign_sign_or_local_verify_failure_makes_zero_writes(self):
        signer, _ = self.make_cosign_stub(fail_sign_for=WINDOWS_ARCHIVE)
        with self.assertRaisesRegex(ValueError, "cosign sign-blob failed"):
            self.run_release(signer=signer)
        self.assertEqual(self.github.writes, [])
        self.assertIsNone(self.github.draft)

        bad_identity_signer, _ = self.make_cosign_stub(
            sign_identity="https://github.com/evil/fork/.github/workflows/release.yml@refs/tags/v0.2.0",
        )
        with self.assertRaisesRegex(ValueError, "cosign verify-blob failed"):
            self.run_release(signer=bad_identity_signer)
        self.assertEqual(self.github.writes, [])
        self.assertIsNone(self.github.draft)

    def test_stage_distributables_writes_only_four_files_without_mutating_artifacts(self):
        assets, _ = verify_candidates(self.directory, REVISION, VERSION)
        before_artifacts = {
            str(path.relative_to(self.directory)): path.read_bytes()
            for path in sorted(self.directory.rglob("*"))
            if path.is_file()
        }
        stage_root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        stage_dir = stage_root / "staged"
        staged = stage_distributables(stage_dir, assets, artifacts_dir=self.directory)

        self.assertEqual([path.name for path in staged], list(DISTRIBUTABLES))
        self.assertEqual({entry.name for entry in stage_dir.iterdir()}, set(DISTRIBUTABLES))
        for name in DISTRIBUTABLES:
            self.assertEqual((stage_dir / name).read_bytes(), assets[name].data)

        after_artifacts = {
            str(path.relative_to(self.directory)): path.read_bytes()
            for path in sorted(self.directory.rglob("*"))
            if path.is_file()
        }
        self.assertEqual(after_artifacts, before_artifacts)

        with self.assertRaisesRegex(ValueError, "must be empty"):
            stage_distributables(stage_dir, assets, artifacts_dir=self.directory)
        with self.assertRaisesRegex(ValueError, "outside the artifacts directory"):
            stage_distributables(self.directory / "staged", assets, artifacts_dir=self.directory)
        symlink_dir = stage_root / "link"
        symlink_dir.symlink_to(stage_root / "other")
        with self.assertRaisesRegex(ValueError, "symlink"):
            stage_distributables(symlink_dir, assets, artifacts_dir=self.directory)

    def test_github_download_asset_strips_auth_on_redirect_and_rejects_untrusted_hosts(self):
        github = GitHub("example/sift", "synthetic-test-token")
        seen = []

        @contextmanager
        def redirect_ok(request, *, timeout):
            seen.append(request)
            if len(seen) == 1:
                self.assertEqual(
                    request.full_url,
                    "https://api.github.com/repos/example/sift/releases/assets/42",
                )
                self.assertEqual(request.get_header("Authorization"), "Bearer synthetic-test-token")
                self.assertEqual(request.get_header("Accept"), "application/octet-stream")
                raise HTTPError(
                    request.full_url,
                    302,
                    "Found",
                    {"Location": "https://release-assets.githubusercontent.com/bundle?sig=1"},
                    io.BytesIO(b""),
                )
            self.assertEqual(
                request.full_url,
                "https://release-assets.githubusercontent.com/bundle?sig=1",
            )
            self.assertIsNone(request.get_header("Authorization"))
            self.assertNotIn("Authorization", request.headers)
            self.assertNotIn("Authorization", request.unredirected_hdrs)
            yield io.BytesIO(b'{"bundle":true}')

        github.client.open = redirect_ok
        self.assertEqual(github.download_asset(42), b'{"bundle":true}')
        self.assertEqual(len(seen), 2)

        for bad_location in [
            "https://evil.example.com/bundle",
            "http://release-assets.githubusercontent.com/bundle",
            "https://user@release-assets.githubusercontent.com/bundle",
        ]:
            with self.subTest(location=bad_location):
                @contextmanager
                def redirect_bad(request, *, timeout, target=bad_location):
                    raise HTTPError(
                        request.full_url, 302, "Found", {"Location": target}, io.BytesIO(b""),
                    )
                    yield  # pragma: no cover

                github.client.open = redirect_bad
                with self.assertRaisesRegex(ValueError, "unexpected download redirect"):
                    github.download_asset(42)

        @contextmanager
        def too_large(request, *, timeout):
            yield io.BytesIO(b"x" * 101)

        github.client.open = too_large
        with self.assertRaisesRegex(ValueError, "exceeds maximum allowed size"):
            github.download_asset(42, max_bytes=100)

    def test_cosign_cli_flag_validation(self):
        stderr = io.StringIO()
        with redirect_stderr(stderr), self.assertRaises(SystemExit) as missing_id:
            main(["--artifacts", str(self.directory), "--repo", "DeandreT/sift", "--tag", TAG, "--cosign-sign"])
        self.assertEqual(missing_id.exception.code, 2)
        self.assertIn("--cosign-certificate-identity is required", stderr.getvalue())

        stderr = io.StringIO()
        with redirect_stderr(stderr), self.assertRaises(SystemExit) as unexpected_id:
            main([
                "--artifacts", str(self.directory), "--repo", "DeandreT/sift", "--tag", TAG,
                "--cosign-certificate-identity", CERT_IDENTITY,
            ])
        self.assertEqual(unexpected_id.exception.code, 2)
        self.assertIn("requires --cosign-sign", stderr.getvalue())

        with self.assertRaisesRegex(ValueError, "HTTPS URL"):
            CosignSigner(certificate_identity="http://github.com/DeandreT/sift/.github/workflows/release.yml@refs/tags/v0.2.0")
        with self.assertRaisesRegex(ValueError, "HTTPS URL"):
            CosignSigner(certificate_identity=CERT_IDENTITY, certificate_oidc_issuer="not-a-url")

    def test_main_wires_cosign_bin_and_stage_dir_end_to_end(self):
        root = Path(__file__).resolve().parent.parent
        import subprocess
        import tomllib

        real_revision = subprocess.check_output(
            ["git", "rev-parse", "HEAD^{commit}"], cwd=root, text=True,
        ).strip()
        real_version = tomllib.loads(
            subprocess.check_output(["git", "show", f"{real_revision}:Cargo.toml"], cwd=root, text=True)
        )["workspace"]["package"]["version"]
        real_tag = f"v{real_version}"
        real_identity = f"https://github.com/DeandreT/sift/.github/workflows/release.yml@refs/tags/{real_tag}"

        artifacts_dir = Path(self.enterContext(tempfile.TemporaryDirectory()))
        for target, (extension, exe) in PLATFORMS.items():
            platform_dir = artifacts_dir / f"sift-{target}"
            platform_dir.mkdir()
            stem = f"sift-{real_version}-{target}"
            archive = platform_dir / f"{stem}{extension}"
            cli = "sift-cli.exe" if extension == ".zip" else "sift-cli"
            members = {exe: executable_fixture(target), cli: executable_fixture(target, 3) + b"CLI",
                       NOTES_PATH: NOTES}
            manifest = {
                "package_format_version": 2, "version": real_version, "target": target,
                "git_revision": real_revision, "source_tree_dirty": False,
                "files": {name: digest(data) for name, data in members.items()},
            }
            members["RELEASE.json"] = json.dumps(manifest).encode()
            if extension == ".zip":
                with zipfile.ZipFile(archive, "w") as output:
                    for name, data in members.items():
                        output.writestr(f"{stem}/{name}", data)
            else:
                with tarfile.open(archive, "w:gz") as output:
                    for name, data in members.items():
                        info = tarfile.TarInfo(f"{stem}/{name}")
                        info.size = len(data)
                        output.addfile(info, io.BytesIO(data))
            archive.with_name(archive.name + ".sha256").write_bytes(
                f"{digest(archive.read_bytes())}  {archive.name}\n".encode(),
            )

        signer, log_path = self.make_cosign_stub(expected_identity=real_identity)
        stage_dir = Path(self.enterContext(tempfile.TemporaryDirectory())) / "staged"

        class RealTagFakeGitHub(FakeGitHub):
            def __init__(self):
                super().__init__()
                self.commit = real_revision

            def request(self, endpoint, *, method="GET", payload=None, asset=None):
                if endpoint == f"/git/ref/tags/{real_tag}":
                    return {"object": {"type": "commit", "sha": self.commit}}
                return super().request(endpoint, method=method, payload=payload, asset=asset)

        fake_github = RealTagFakeGitHub()
        main_globals = main.__globals__
        orig_github = main_globals["GitHub"]
        main_globals["GitHub"] = lambda repo, token: fake_github
        self.addCleanup(main_globals.__setitem__, "GitHub", orig_github)

        old_token = os.environ.get("GH_TOKEN")
        os.environ["GH_TOKEN"] = "synthetic-test-token"
        self.addCleanup(
            lambda: os.environ.pop("GH_TOKEN", None) if old_token is None else os.environ.__setitem__("GH_TOKEN", old_token)
        )

        main([
            "--artifacts", str(artifacts_dir),
            "--repo", "DeandreT/sift",
            "--tag", real_tag,
            "--stage-dir", str(stage_dir),
            "--cosign-sign",
            "--cosign-certificate-identity", real_identity,
            "--cosign-certificate-oidc-issuer", OIDC_ISSUER,
            "--cosign-bin", signer.executable,
        ])

        self.assertEqual(len(fake_github.uploaded), 12)
        staged_names = {entry.name for entry in stage_dir.iterdir()}
        self.assertEqual(staged_names, {
            f"sift-{real_version}-x86_64-unknown-linux-gnu.tar.gz",
            f"sift-{real_version}-x86_64-pc-windows-msvc.zip",
            f"sift-{real_version}-x86_64-unknown-linux-gnu",
            f"sift-{real_version}-x86_64-pc-windows-msvc.exe",
        })
        calls = self.read_cosign_calls(log_path)
        self.assertEqual(len([call for call in calls if call[0] == "sign-blob"]), 4)
        self.assertEqual(len([call for call in calls if call[0] == "verify-blob"]), 4)


if __name__ == "__main__":
    unittest.main()
