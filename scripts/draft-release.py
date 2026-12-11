#!/usr/bin/env python3
"""Verify tagged desktop artifacts and attach only missing assets to a draft."""

import argparse
from contextlib import contextmanager
from dataclasses import dataclass
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import tarfile
import tempfile
import tomllib
from urllib.error import HTTPError
from urllib.parse import quote, urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener
import zipfile

from release_archive import package_binaries, verify_binary


NOTES_PATH = "docs/release-notes.md"
OIDC_ISSUER = "https://token.actions.githubusercontent.com"
COSIGN_TIMEOUT = 120
MAX_BUNDLE_BYTES = 1024 * 1024
PLATFORMS = {
    "x86_64-unknown-linux-gnu": (".tar.gz", "sift"),
    "x86_64-pc-windows-msvc": (".zip", "sift.exe"),
}


def digest(data):
    return hashlib.sha256(data).hexdigest()


@dataclass(frozen=True)
class Asset:
    name: str
    data: bytes
    distributable: bool = False

    def matches(self, existing):
        return (
            existing.get("state") == "uploaded"
            and existing.get("name") == self.name
            and existing.get("size") == len(self.data)
            and existing.get("digest") == f"sha256:{digest(self.data)}"
        )


@contextmanager
def archive_files(path, data):
    # Read the archive in place, never extract into the runner's checkout.
    if path.suffix == ".zip":
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            entries = archive.infolist()
            if any(member.is_dir() for member in entries):
                raise ValueError(f"unexpected directory entry in {path.name}")
            yield [member.filename for member in entries], archive.read
    else:
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
            entries = archive.getmembers()
            if any(not member.isfile() for member in entries):
                raise ValueError(f"unexpected non-file entry in {path.name}")

            def read(name):
                with archive.extractfile(name) as member:
                    return member.read()

            yield [member.name for member in entries], read


def verify_archive(path, data, root, revision, version, target, executable):
    with archive_files(path, data) as (names, read):
        if len(set(names)) != len(names):
            raise ValueError(f"duplicate archive member in {path.name}")
        if any(
            not name.startswith(f"{root}/")
            or PurePosixPath(name).as_posix() != name
            or ".." in PurePosixPath(name).parts
            or "\\" in name
            for name in names
        ):
            raise ValueError(f"invalid archive member name in {path.name}")
        manifest_path = f"{root}/RELEASE.json"
        if manifest_path not in names:
            raise ValueError(f"missing release manifest in {path.name}")
        manifest = json.loads(read(manifest_path))
        if (
            manifest.get("git_revision") != revision
            or manifest.get("version") != version
            or manifest.get("target") != target
            or manifest.get("source_tree_dirty") is not False
        ):
            raise ValueError(f"manifest does not identify the clean tagged build: {path.name}")
        files = manifest.get("files")
        if not isinstance(files, dict):
            raise ValueError(f"incomplete archive manifest in {path.name}")
        binaries = package_binaries(manifest)
        if (
            {f"{root}/{name}" for name in files} != set(names) - {manifest_path}
            or not (binaries.keys() | {NOTES_PATH}) <= files.keys()
        ):
            raise ValueError(f"incomplete archive manifest in {path.name}")
        executable_bytes = notes = None
        for name, expected in files.items():
            member = read(f"{root}/{name}")
            if digest(member) != expected:
                raise ValueError(f"invalid member SHA-256 in {path.name}: {name}")
            if name in binaries:
                verify_binary(member, target, subsystem=binaries[name])
            if name == executable:
                executable_bytes = member
            elif name == NOTES_PATH:
                notes = member
        return notes, executable_bytes


def verify_candidates(directory, revision, version):
    assets = {}
    direct = {}
    notes = None
    if {entry.name for entry in directory.iterdir()} != {f"sift-{target}" for target in PLATFORMS}:
        raise ValueError("expected exactly the two platform artifact directories")
    for target, (extension, executable) in PLATFORMS.items():
        platform = directory / f"sift-{target}"
        root = f"sift-{version}-{target}"
        archive = platform / f"{root}{extension}"
        sidecar = archive.with_name(f"{archive.name}.sha256")
        if {entry.name for entry in platform.iterdir()} != {archive.name, sidecar.name}:
            raise ValueError(f"expected exactly {archive.name} and its SHA-256 sidecar")
        checksum = sidecar.read_bytes()
        data = archive.read_bytes()
        if checksum.split() != [digest(data).encode("ascii"), archive.name.encode("ascii")]:
            raise ValueError(f"invalid candidate SHA-256 sidecar: {archive.name}")
        packaged_notes, executable_bytes = verify_archive(
            archive, data, root, revision, version, target, executable,
        )
        if notes is not None and packaged_notes != notes:
            raise ValueError("packaged release notes do not match across platforms")
        notes = packaged_notes
        assets[archive.name] = Asset(archive.name, data, distributable=True)
        assets[sidecar.name] = Asset(sidecar.name, checksum)
        standalone = root + (".exe" if extension == ".zip" else "")
        direct[standalone] = Asset(standalone, executable_bytes, distributable=True)
        checksum_name = standalone + ".sha256"
        direct[checksum_name] = Asset(
            checksum_name, f"{digest(executable_bytes)}  {standalone}\n".encode("ascii"),
        )
    return assets | direct, notes


def validate_stage_dir(stage_dir, *, artifacts_dir=None):
    if stage_dir.is_symlink():
        raise ValueError(f"stage directory must not be a symlink: {stage_dir}")
    if artifacts_dir is not None:
        resolved_stage = stage_dir.resolve()
        resolved_artifacts = artifacts_dir.resolve()
        if resolved_stage == resolved_artifacts or resolved_stage.is_relative_to(resolved_artifacts):
            raise ValueError("stage directory must be outside the artifacts directory")
    if stage_dir.exists():
        if not stage_dir.is_dir():
            raise ValueError(f"stage path is not a directory: {stage_dir}")
        if any(stage_dir.iterdir()):
            raise ValueError(f"stage directory must be empty: {stage_dir}")


def stage_distributables(stage_dir, assets, *, artifacts_dir=None):
    validate_stage_dir(stage_dir, artifacts_dir=artifacts_dir)
    distributables = [asset for asset in assets.values() if asset.distributable]
    if not distributables:
        raise ValueError("no distributable assets available to stage")
    stage_dir.mkdir(parents=True, exist_ok=True)
    staged = []
    for asset in distributables:
        path = stage_dir / asset.name
        path.write_bytes(asset.data)
        staged.append(path)
    return staged


def _validate_https_url(value, label):
    if not isinstance(value, str) or not value or any(ch.isspace() for ch in value):
        raise ValueError(f"{label} must be a non-empty HTTPS URL")
    parsed = urlsplit(value)
    if (
        parsed.scheme != "https"
        or not parsed.netloc
        or not parsed.hostname
        or parsed.username is not None
        or parsed.password is not None
    ):
        raise ValueError(f"{label} must be a valid HTTPS URL: {value!r}")


def _allowed_asset_download_url(location):
    parsed = urlsplit(location)
    if (
        parsed.scheme != "https"
        or not parsed.hostname
        or parsed.username is not None
        or parsed.password is not None
    ):
        return False
    host = parsed.hostname.lower()
    return (
        host == "github.com"
        or host.endswith(".github.com")
        or host == "githubusercontent.com"
        or host.endswith(".githubusercontent.com")
    )


def _summarize_process_error(result):
    for stream in (result.stderr, result.stdout):
        text = (stream or "").strip()
        if text:
            lines = [line.strip() for line in text.splitlines() if line.strip()]
            return " | ".join(lines[-3:])[:400]
    return f"exit status {result.returncode}"


@dataclass(frozen=True)
class CosignSigner:
    certificate_identity: str
    certificate_oidc_issuer: str = OIDC_ISSUER
    executable: str = "cosign"

    def __post_init__(self):
        _validate_https_url(self.certificate_identity, "cosign certificate identity")
        _validate_https_url(self.certificate_oidc_issuer, "cosign certificate OIDC issuer")
        if not isinstance(self.executable, str) or not self.executable.strip():
            raise ValueError("cosign executable must not be empty")

    def _run(self, command, action, target_name):
        try:
            result = subprocess.run(
                command,
                capture_output=True,
                text=True,
                stdin=subprocess.DEVNULL,
                timeout=COSIGN_TIMEOUT,
                check=False,
            )
        except FileNotFoundError:
            raise ValueError(f"cosign executable not found: {self.executable}") from None
        except subprocess.TimeoutExpired:
            raise ValueError(f"cosign {action} timed out for {target_name}") from None
        if result.returncode != 0:
            detail = _summarize_process_error(result)
            raise ValueError(f"cosign {action} failed for {target_name}: {detail}")

    def verify_blob(self, artifact_path, bundle_path):
        self._run(
            [
                self.executable,
                "verify-blob",
                "--bundle",
                str(bundle_path),
                "--certificate-identity",
                self.certificate_identity,
                "--certificate-oidc-issuer",
                self.certificate_oidc_issuer,
                str(artifact_path),
            ],
            "verify-blob",
            artifact_path.name,
        )

    def sign_blob(self, artifact_path, bundle_path):
        self._run(
            [
                self.executable,
                "sign-blob",
                "--yes",
                "--bundle",
                str(bundle_path),
                str(artifact_path),
            ],
            "sign-blob",
            artifact_path.name,
        )
        if not bundle_path.is_file() or bundle_path.is_symlink():
            raise ValueError(f"cosign sign-blob did not write bundle for {artifact_path.name}")
        with bundle_path.open("rb") as handle:
            bundle_bytes = handle.read(MAX_BUNDLE_BYTES + 1)
        if not bundle_bytes or len(bundle_bytes) > MAX_BUNDLE_BYTES:
            raise ValueError(f"cosign bundle size out of bounds for {artifact_path.name}")
        self.verify_blob(artifact_path, bundle_path)
        return bundle_bytes


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class GitHub:
    """Use the job token, but never send it to a URL returned by an API response."""

    def __init__(self, repo, token):
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repo):
            raise ValueError("expected a GitHub owner/repository")
        self.path = f"/repos/{repo}"
        self.token = token
        self.client = build_opener(NoRedirect())

    def request(self, endpoint, *, method="GET", payload=None, asset=None):
        if asset is None:
            url = f"https://api.github.com{self.path}{endpoint}"
            data = None if payload is None else json.dumps(payload).encode("utf-8")
            content_type = "application/json"
        else:
            url = f"https://uploads.github.com{self.path}{endpoint}?{urlencode({'name': asset.name})}"
            data = asset.data
            content_type = "application/octet-stream"
        request = Request(url, data=data, method=method, headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {self.token}",
            "Content-Type": content_type,
            "X-GitHub-Api-Version": "2022-11-28",
        })
        try:
            with self.client.open(request, timeout=60) as response:
                return json.load(response)
        except HTTPError as error:
            with error:
                raise ValueError(f"GitHub {method} {endpoint} failed: HTTP {error.code}") from None

    def pages(self, endpoint):
        for page in range(1, 101):
            items = self.request(f"{endpoint}?per_page=100&page={page}")
            yield from items
            if len(items) < 100:
                return
        raise ValueError(f"too many GitHub pages for {endpoint}")

    def tag_commit(self, tag):
        obj = self.request(f"/git/ref/tags/{quote(tag, safe='')}")["object"]
        # A tag may itself point at an annotated tag; peel to the commit.
        for _ in range(8):
            if obj["type"] == "commit":
                return obj["sha"]
            if obj["type"] != "tag":
                break
            obj = self.request(f"/git/tags/{obj['sha']}")["object"]
        raise ValueError(f"{tag} does not resolve to a commit")

    def releases(self):
        return self.pages("/releases")

    def release(self, release_id):
        return self.request(f"/releases/{release_id}")

    def create(self, tag, revision, body):
        return self.request("/releases", method="POST", payload={
            "tag_name": tag, "target_commitish": revision, "draft": True,
            "prerelease": True, "name": f"Sift {tag} preview", "body": body,
        })

    def assets(self, release_id):
        return self.pages(f"/releases/{release_id}/assets")

    def upload(self, release_id, asset):
        return self.request(f"/releases/{release_id}/assets", method="POST", asset=asset)

    def download_asset(self, asset_id, *, max_bytes=MAX_BUNDLE_BYTES):
        if not isinstance(asset_id, int) or isinstance(asset_id, bool) or asset_id <= 0:
            raise ValueError(f"invalid GitHub release asset id: {asset_id!r}")
        endpoint = f"/releases/assets/{asset_id}"
        url = f"https://api.github.com{self.path}{endpoint}"
        request = Request(url, method="GET", headers={
            "Accept": "application/octet-stream",
            "Authorization": f"Bearer {self.token}",
            "X-GitHub-Api-Version": "2022-11-28",
        })
        redirect_url = None
        try:
            with self.client.open(request, timeout=60) as response:
                data = response.read(max_bytes + 1)
                if len(data) > max_bytes:
                    raise ValueError(f"GitHub asset {asset_id} exceeds maximum allowed size")
                return data
        except HTTPError as error:
            with error:
                if error.code in (301, 302, 303, 307, 308):
                    redirect_url = error.headers.get("Location") if error.headers else None
                else:
                    raise ValueError(f"GitHub GET {endpoint} failed: HTTP {error.code}") from None

        if not redirect_url or not _allowed_asset_download_url(redirect_url):
            raise ValueError(f"GitHub GET {endpoint} returned an unexpected download redirect")
        # Never send the GitHub token to a URL returned by an API response.
        download = Request(redirect_url, method="GET", headers={
            "Accept": "application/octet-stream",
        })
        try:
            with self.client.open(download, timeout=60) as response:
                data = response.read(max_bytes + 1)
                if len(data) > max_bytes:
                    raise ValueError(f"GitHub asset {asset_id} exceeds maximum allowed size")
                return data
        except HTTPError as error:
            with error:
                raise ValueError(
                    f"GitHub asset download failed for {asset_id}: HTTP {error.code}"
                ) from None


def _download_verified_asset(github, name, entry, *, max_bytes):
    size = entry.get("size")
    remote_digest = entry.get("digest")
    asset_id = entry.get("id")
    if (
        entry.get("state") != "uploaded"
        or entry.get("name") != name
        or not isinstance(size, int)
        or isinstance(size, bool)
        or size <= 0
        or size > max_bytes
        or not isinstance(remote_digest, str)
        or not re.fullmatch(r"sha256:[0-9a-f]{64}", remote_digest)
        or not isinstance(asset_id, int)
        or isinstance(asset_id, bool)
        or asset_id <= 0
    ):
        raise ValueError(f"conflicting or unverifiable release asset: {name}")

    data = github.download_asset(asset_id, max_bytes=max_bytes)
    if len(data) != size or f"sha256:{digest(data)}" != remote_digest:
        raise ValueError(f"conflicting or unverifiable release asset: {name}")
    return data


def _verify_existing_bundle(github, signer, distributable, entry, workdir):
    bundle_name = f"{distributable.name}.bundle"
    bundle_bytes = _download_verified_asset(
        github, bundle_name, entry, max_bytes=MAX_BUNDLE_BYTES,
    )

    artifact_path = workdir / distributable.name
    if not artifact_path.exists():
        artifact_path.write_bytes(distributable.data)
    bundle_path = workdir / f"remote-{bundle_name}"
    bundle_path.write_bytes(bundle_bytes)
    try:
        signer.verify_blob(artifact_path, bundle_path)
    except ValueError as error:
        raise ValueError(
            f"conflicting or unverifiable release asset: {bundle_name}: {error}"
        ) from None


def attach(github, tag, revision, assets, notes, *, signer=None):
    body = notes.decode("utf-8")
    if github.tag_commit(tag) != revision:
        raise ValueError("the remote tag does not identify the checked-out commit")
    releases = [release for release in github.releases() if release["tag_name"] == tag]
    if len(releases) > 1:
        raise ValueError(f"multiple releases found for {tag}")

    def require_draft(release):
        if release["tag_name"] != tag or release["draft"] is not True:
            raise ValueError(f"refusing to write to a published release or a different tag: {tag}")
        if release.get("body") != body:
            raise ValueError(f"draft release notes do not match the packaged notes: {tag}")

    existing = {}
    current = None
    if releases:
        current = releases[0]
        require_draft(current)
        for entry in github.assets(current["id"]):
            name = entry["name"]
            if name in existing:
                raise ValueError(f"duplicate release asset: {name}")
            existing[name] = entry
        # Check every existing standard candidate before verifying/signing bundles or uploading.
        for name, entry in existing.items():
            if name in assets and not assets[name].matches(entry):
                raise ValueError(f"conflicting or unverifiable release asset: {name}")

    upload_assets = dict(assets)
    verified_bundles = []
    if signer is not None:
        distributables = [asset for asset in assets.values() if asset.distributable]
        if not distributables:
            raise ValueError("no distributable assets available to sign")
        with tempfile.TemporaryDirectory(prefix="sift-cosign-") as tmp:
            workdir = Path(tmp)
            # Preflight: cryptographically verify every existing remote .bundle
            # against the exact local distributable before signing or uploading.
            missing_bundles = []
            for dist in distributables:
                bundle_name = f"{dist.name}.bundle"
                if bundle_name in existing:
                    _verify_existing_bundle(github, signer, dist, existing[bundle_name], workdir)
                    verified_bundles.append(bundle_name)
                else:
                    missing_bundles.append(dist)

            for dist in missing_bundles:
                bundle_name = f"{dist.name}.bundle"
                artifact_path = workdir / dist.name
                if not artifact_path.exists():
                    artifact_path.write_bytes(dist.data)
                bundle_path = workdir / bundle_name
                bundle_bytes = signer.sign_blob(artifact_path, bundle_path)
                upload_assets[bundle_name] = Asset(bundle_name, bundle_bytes)

    if current is None:
        current = github.create(tag, revision, body)
        require_draft(current)
    release_id = current["id"]

    for name, asset in upload_assets.items():
        if name in existing:
            print(f"Already verified: {name}")
            continue
        # GitHub has no atomic draft-only upload. Re-check immediately before
        # each add; publication must remain separate from an active draft job.
        require_draft(github.release(release_id))
        if not asset.matches(github.upload(release_id, asset)):
            raise ValueError(f"GitHub did not report the expected uploaded bytes: {name}")
        print(f"Attached: {name}")
    for bundle_name in verified_bundles:
        print(f"Already verified: {bundle_name}")
    return release_id


def stage_draft_downloads(github, release_id, tag, revision, tree, assets, signer, destination):
    """Save only bytes read back by asset ID from the matching signed draft."""
    release = github.release(release_id)
    if release["tag_name"] != tag or release["draft"] is not True or github.tag_commit(tag) != revision:
        raise ValueError("the draft or tag changed before archived-file qualification")
    entries = list(github.assets(release_id))
    by_name = {entry["name"]: entry for entry in entries}
    expected = assets.keys() | {f"{asset.name}.bundle" for asset in assets.values() if asset.distributable}
    if len(entries) != len(by_name) or by_name.keys() != expected:
        raise ValueError("expected exactly the signed release asset set on the draft")
    validate_stage_dir(destination)

    version = tag.removeprefix("v")
    for target, (extension, _) in PLATFORMS.items():
        name = f"sift-{version}-{target}{extension}"
        platform = destination / target
        platform.mkdir(parents=True)
        hashes = {}
        for asset_name in (name, f"{name}.sha256", f"{name}.bundle"):
            entry = by_name[asset_name]
            local = assets.get(asset_name)
            if local is not None and not local.matches(entry):
                raise ValueError(f"draft asset does not match the tagged build: {asset_name}")
            limit = len(local.data) if local is not None else MAX_BUNDLE_BYTES
            data = _download_verified_asset(github, asset_name, entry, max_bytes=limit)
            (platform / asset_name).write_bytes(data)
            hashes[asset_name] = {"id": entry["id"], "sha256": digest(data)}
        signer.verify_blob(platform / name, platform / f"{name}.bundle")
        receipt = {"tag": tag, "revision": revision, "tree": tree, "target": target,
                   "release_id": release_id, "assets": hashes}
        (platform / "draft-receipt.json").write_text(json.dumps(receipt, sort_keys=True) + "\n", encoding="utf-8")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path, required=True)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument(
        "--stage-dir",
        type=Path,
        help="Write the four verified distributable files into this empty directory.",
    )
    parser.add_argument(
        "--draft-download-dir",
        type=Path,
        help="Read back and verify the two signed archive triplets by draft asset ID.",
    )
    parser.add_argument(
        "--cosign-sign",
        action="store_true",
        help="Sign the four distributables with Cosign keyless OIDC and attach .bundle files.",
    )
    parser.add_argument(
        "--cosign-certificate-identity",
        help="Exact Fulcio certificate identity required with --cosign-sign.",
    )
    parser.add_argument(
        "--cosign-certificate-oidc-issuer",
        default=OIDC_ISSUER,
        help=f"Fulcio OIDC issuer URL for Cosign verification (default: {OIDC_ISSUER}).",
    )
    parser.add_argument(
        "--cosign-bin",
        default="cosign",
        help="Path or executable name for cosign (default: cosign).",
    )
    args = parser.parse_args(argv)

    if args.cosign_sign:
        if not args.cosign_certificate_identity:
            parser.error("--cosign-certificate-identity is required with --cosign-sign")
        signer = CosignSigner(
            certificate_identity=args.cosign_certificate_identity,
            certificate_oidc_issuer=args.cosign_certificate_oidc_issuer,
            executable=args.cosign_bin,
        )
    else:
        if args.cosign_certificate_identity is not None:
            parser.error("--cosign-certificate-identity requires --cosign-sign")
        signer = None

    if args.stage_dir is not None:
        validate_stage_dir(args.stage_dir, artifacts_dir=args.artifacts)
    if args.draft_download_dir is not None:
        if signer is None:
            parser.error("--draft-download-dir requires --cosign-sign")
        validate_stage_dir(args.draft_download_dir, artifacts_dir=args.artifacts)

    token = os.environ.get("GH_TOKEN")
    if not token:
        raise ValueError("GH_TOKEN environment variable is required")

    def git(*words):
        root = Path(__file__).resolve().parent.parent
        return subprocess.check_output(["git", *words], cwd=root)

    revision = git("rev-parse", "HEAD^{commit}").decode("ascii").strip()
    source = tomllib.loads(git("show", f"{revision}:Cargo.toml").decode("utf-8"))
    version = source["workspace"]["package"]["version"]
    if args.tag != f"v{version}":
        parser.error("the release tag does not match the checked-out workspace version")
    assets, notes = verify_candidates(args.artifacts, revision, version)
    github = GitHub(args.repo, token)
    release_id = attach(github, args.tag, revision, assets, notes, signer=signer)
    if args.stage_dir is not None:
        stage_distributables(args.stage_dir, assets, artifacts_dir=args.artifacts)
    if args.draft_download_dir is not None:
        tree = git("rev-parse", f"{revision}^{{tree}}").decode("ascii").strip()
        stage_draft_downloads(
            github, release_id, args.tag, revision, tree, assets, signer, args.draft_download_dir,
        )


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, tarfile.TarError, zipfile.BadZipFile) as error:
        raise SystemExit(f"Draft release refused: {error}") from None
