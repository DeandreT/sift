"""Executable and archive checks shared by release tooling."""

import hashlib
import json
import os
import tarfile
import zipfile


def verify_binary(data, target):
    if target == "x86_64-pc-windows-msvc":
        if data[:2] != b"MZ" or len(data) < 64:
            raise ValueError("Windows package requires a PE executable")
        header = int.from_bytes(data[60:64], "little")
        if data[header : header + 6] != b"PE\x00\x00\x64\x86":
            raise ValueError("Windows package requires an x86_64 PE executable")
    elif target == "x86_64-unknown-linux-gnu":
        if data[:6] != b"\x7fELF\x02\x01" or data[18:20] != b"\x3e\x00":
            raise ValueError("Linux package requires an x86_64 little-endian ELF executable")
    else:
        raise ValueError(f"unknown desktop release target: {target}")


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
