"""Executable and archive checks shared by release tooling."""

import hashlib
import json
import os
import re
import tarfile
import zipfile


WINDOWS = "x86_64-pc-windows-msvc"
LINUX = "x86_64-unknown-linux-gnu"
EXECUTABLES = {WINDOWS: ("sift.exe", "sift-cli.exe"), LINUX: ("sift", "sift-cli")}
PE_GUI = 2
PE_CONSOLE = 3
PACKAGE_FORMAT = 2


def verify_binary(data, target, *, subsystem=None):
    if target == WINDOWS:
        if data[:2] != b"MZ" or len(data) < 64:
            raise ValueError("Windows package requires a PE executable")
        header = int.from_bytes(data[60:64], "little")
        if header < 64 or data[header : header + 6] != b"PE\x00\x00\x64\x86":
            raise ValueError("Windows package requires an x86_64 PE executable")
        if subsystem is not None:
            optional = header + 24
            size = int.from_bytes(data[header + 20 : header + 22], "little")
            if size < 70 or optional + size > len(data) or data[optional : optional + 2] != b"\x0b\x02":
                raise ValueError("Windows package requires a PE32+ optional header")
            if int.from_bytes(data[optional + 68 : optional + 70], "little") != subsystem:
                expected = {PE_GUI: "GUI", PE_CONSOLE: "console"}[subsystem]
                raise ValueError(f"Windows package requires the {expected} PE subsystem")
    elif target == LINUX:
        if data[:6] != b"\x7fELF\x02\x01" or data[18:20] != b"\x3e\x00":
            raise ValueError("Linux package requires an x86_64 little-endian ELF executable")
        if data[16:18] not in (b"\x02\x00", b"\x03\x00"):
            raise ValueError("Linux package requires an executable or position-independent ELF")
    else:
        raise ValueError(f"unknown desktop release target: {target}")


def package_binaries(manifest):
    """Return the required executable members and PE subsystems in desktop/CLI order."""
    target = manifest["target"]
    if target not in EXECUTABLES:
        raise ValueError(f"unknown desktop release target: {target}")
    desktop, cli = EXECUTABLES[target]
    format_version = manifest.get("package_format_version")
    if format_version == PACKAGE_FORMAT:
        return {desktop: PE_GUI, cli: PE_CONSOLE} if target == WINDOWS else {desktop: None, cli: None}
    if format_version == 1:
        version = re.match(r"^(\d+)\.(\d+)\.(\d+)(?:[-+]|$)", manifest["version"])
        if version and tuple(map(int, version.groups())) < (0, 9, 0):
            if cli in manifest["files"]:
                raise ValueError("GUI-only package format cannot include the CLI")
            return {desktop: None}
    raise ValueError("unsupported release package format for this version")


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
    root = manifest_path.parent.resolve()
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    target = manifest["target"]
    if (target == WINDOWS) != (os.name == "nt"):
        raise ValueError(f"package target {target} does not match this host")
    binaries = package_binaries(manifest)
    files = manifest["files"]
    missing = binaries.keys() - files.keys()
    if missing:
        raise ValueError(f"package manifest is missing executable checksums: {', '.join(sorted(missing))}")
    for name, digest in files.items():
        path = root / name
        if not path.resolve().is_relative_to(root) or not path.is_file() or path.is_symlink():
            raise ValueError(f"invalid package member {name!r}")
        with path.open("rb") as member:
            actual = hashlib.file_digest(member, "sha256").hexdigest()
        if actual != digest:
            raise ValueError(f"package member checksum mismatch: {name}")
        if name in binaries:
            verify_binary(path.read_bytes(), target, subsystem=binaries[name])
    return root / EXECUTABLES[target][0], manifest
