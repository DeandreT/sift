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
import tomllib
from urllib.error import HTTPError
from urllib.parse import quote, urlencode
from urllib.request import HTTPRedirectHandler, Request, build_opener
import zipfile

from release_archive import verify_binary


NOTES_PATH = "docs/release-notes.md"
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
            manifest.get("package_format_version") != 1
            or manifest.get("git_revision") != revision
            or manifest.get("version") != version
            or manifest.get("target") != target
            or manifest.get("source_tree_dirty") is not False
        ):
            raise ValueError(f"manifest does not identify the clean tagged build: {path.name}")
        files = manifest.get("files")
        if (
            not isinstance(files, dict)
            or {f"{root}/{name}" for name in files} != set(names) - {manifest_path}
            or not {executable, NOTES_PATH} <= files.keys()
        ):
            raise ValueError(f"incomplete archive manifest in {path.name}")
        executable_bytes = notes = None
        for name, expected in files.items():
            member = read(f"{root}/{name}")
            if digest(member) != expected:
                raise ValueError(f"invalid member SHA-256 in {path.name}: {name}")
            if name == executable:
                verify_binary(member, target)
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
        assets[archive.name] = Asset(archive.name, data)
        assets[sidecar.name] = Asset(sidecar.name, checksum)
        standalone = root + (".exe" if extension == ".zip" else "")
        direct[standalone] = Asset(standalone, executable_bytes)
        checksum_name = standalone + ".sha256"
        direct[checksum_name] = Asset(
            checksum_name, f"{digest(executable_bytes)}  {standalone}\n".encode("ascii"),
        )
    return assets | direct, notes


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


def attach(github, tag, revision, assets, notes):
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

    if releases:
        current = releases[0]
        require_draft(current)
    else:
        current = github.create(tag, revision, body)
        require_draft(current)
    release_id = current["id"]

    existing = {}
    for entry in github.assets(release_id):
        name = entry["name"]
        if name in existing:
            raise ValueError(f"duplicate release asset: {name}")
        existing[name] = entry
    # Check every existing candidate before uploading even one missing asset.
    for name, entry in existing.items():
        if name in assets and not assets[name].matches(entry):
            raise ValueError(f"conflicting or unverifiable release asset: {name}")

    for name, asset in assets.items():
        if name in existing:
            print(f"Already verified: {name}")
            continue
        # GitHub has no atomic draft-only upload. Re-check immediately before
        # each add; publication must remain separate from an active draft job.
        require_draft(github.release(release_id))
        if not asset.matches(github.upload(release_id, asset)):
            raise ValueError(f"GitHub did not report the expected uploaded bytes: {name}")
        print(f"Attached: {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path, required=True)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--tag", required=True)
    args = parser.parse_args()

    def git(*words):
        root = Path(__file__).resolve().parent.parent
        return subprocess.check_output(["git", *words], cwd=root)

    revision = git("rev-parse", "HEAD^{commit}").decode("ascii").strip()
    source = tomllib.loads(git("show", f"{revision}:Cargo.toml").decode("utf-8"))
    version = source["workspace"]["package"]["version"]
    if args.tag != f"v{version}":
        parser.error("the release tag does not match the checked-out workspace version")
    assets, notes = verify_candidates(args.artifacts, revision, version)
    attach(GitHub(args.repo, os.environ["GH_TOKEN"]), args.tag, revision, assets, notes)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, tarfile.TarError, zipfile.BadZipFile) as error:
        raise SystemExit(f"Draft release refused: {error}") from None
