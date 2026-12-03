"""Archive integrity checks shared by the packaged desktop tests."""

import hashlib
import json
import os
import tarfile
import zipfile


def unpack(archive, destination):
    if archive.name.endswith(".zip"):
        with zipfile.ZipFile(archive) as source:
            for entry in source.infolist():
                path = (destination / entry.filename).resolve()
                if not path.is_relative_to(destination.resolve()):
                    raise ValueError("archive contains a path outside its root")
            source.extractall(destination)
    else:
        with tarfile.open(archive, "r:gz") as source:
            source.extractall(destination, filter="data")


def verify_and_unpack(archive, destination):
    checksum = archive.with_name(archive.name + ".sha256").read_text().split()
    if len(checksum) != 2 or checksum[1] != archive.name:
        raise ValueError("invalid SHA-256 sidecar")
    if hashlib.sha256(archive.read_bytes()).hexdigest() != checksum[0]:
        raise ValueError("archive checksum mismatch")

    unpack(archive, destination)
    manifests = list(destination.glob("*/RELEASE.json"))
    if len(manifests) != 1:
        raise ValueError("package must contain exactly one release manifest")
    manifest_path = manifests[0]
    manifest = json.loads(manifest_path.read_text())
    for name, digest in manifest["files"].items():
        path = (manifest_path.parent / name).resolve()
        if not path.is_relative_to(manifest_path.parent.resolve()) or not path.is_file():
            raise ValueError(f"invalid package member {name!r}")
        if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            raise ValueError(f"package member checksum mismatch: {name}")
    target = manifest["target"]
    windows_package = target == "x86_64-pc-windows-msvc"
    if windows_package != (os.name == "nt"):
        raise ValueError(f"package target {target} does not match this host")
    executable = "sift.exe" if windows_package else "sift"
    if executable not in manifest["files"]:
        raise ValueError(f"package manifest is missing the {executable} checksum")
    return manifest_path.parent / executable, manifest
