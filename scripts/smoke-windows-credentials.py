#!/usr/bin/env python3
"""Verify an extracted Windows Sift ZIP against a disposable native credential store."""

import argparse
from copy import deepcopy
import ctypes
from ctypes import wintypes
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
import uuid
import xml.etree.ElementTree as ET

from release_archive import verify_and_unpack


class CheckFailure(Exception):
    """A safe, fixed diagnostic that does not include fixture content."""


def require(condition, message):
    if not condition:
        raise CheckFailure(message)


class Credential(ctypes.Structure):
    # CREDENTIALW (wincred.h). Generic credential blobs are arbitrary bytes.
    _fields_ = [
        ("flags", wintypes.DWORD), ("type", wintypes.DWORD),
        ("target", wintypes.LPWSTR), ("comment", wintypes.LPWSTR),
        ("written", wintypes.FILETIME), ("size", wintypes.DWORD),
        ("blob", ctypes.c_void_p), ("persist", wintypes.DWORD),
        ("count", wintypes.DWORD), ("attributes", ctypes.c_void_p),
        ("alias", wintypes.LPWSTR), ("user", wintypes.LPWSTR),
    ]


class CredentialManager:
    generic = 1
    session = 1
    not_found = 1168

    def __init__(self):
        api = ctypes.WinDLL("advapi32", use_last_error=True)
        self.read = api.CredReadW
        self.read.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD,
                              ctypes.POINTER(ctypes.POINTER(Credential))]
        self.read.restype = wintypes.BOOL
        self.free = api.CredFree
        self.free.argtypes = [ctypes.c_void_p]
        self.free.restype = None
        self.write = api.CredWriteW
        self.write.argtypes = [ctypes.POINTER(Credential), wintypes.DWORD]
        self.write.restype = wintypes.BOOL
        self.delete = api.CredDeleteW
        self.delete.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD]
        self.delete.restype = wintypes.BOOL

    def get(self, target):
        entry = ctypes.POINTER(Credential)()
        if not self.read(target, self.generic, 0, ctypes.byref(entry)):
            if ctypes.get_last_error() == self.not_found:
                return None
            raise CheckFailure("Credential Manager read failed")
        try:
            return ctypes.string_at(entry.contents.blob, entry.contents.size).decode("utf-16-le")
        finally:
            self.free(entry)

    def set_fixture(self, target, secret):
        require(self.get(target) is None, "synthetic credential target already exists")
        blob = ctypes.create_string_buffer(secret.encode("utf-16-le"))
        entry = Credential(type=self.generic, target=target, size=len(blob) - 1,
                           blob=ctypes.addressof(blob), persist=self.session)
        require(self.write(ctypes.byref(entry), 0), "could not seed the unrelated synthetic credential")

    def remove(self, target):
        require(self.delete(target, self.generic, 0) or ctypes.get_last_error() == self.not_found,
                "could not delete an owned synthetic credential")


def target(profile, kind="connection_string"):
    # keyring 4 uses the native store's default "{user}.{service}" target.
    return f"{profile}:{kind}.sift"


def require_secret_free(data, secrets, surface):
    needles = (*secrets, "SharedAccessKey=", "SharedAccessSignature ")
    require(not any(needle.encode(encoding) in data for needle in needles
                    for encoding in ("utf-8", "utf-16-le")),
            f"synthetic credential material leaked into {surface}")


def require_rotation(before, after, profile_id):
    # A successful refresh invalidates old approvals. Only this SAS profile's
    # revision may change; compare the complete configuration, including order.
    def profile(config):
        matches = [item for item in config["profiles"] if item["id"] == str(profile_id)]
        require(len(matches) == 1, "rotation lost or duplicated the saved SAS profile")
        return matches[0]

    def revision(item):
        value = item.get("credential_revision")
        try:
            parsed = uuid.UUID(value) if isinstance(value, str) else None
        except ValueError:
            parsed = None
        require(parsed is not None and parsed.version == 4, "invalid SAS credential revision")
        return parsed

    expected = deepcopy(before)
    saved = profile(expected)
    rotated = profile(after)
    require(revision(saved) != revision(rotated), "rotation reused the SAS credential revision")
    saved["credential_revision"] = rotated["credential_revision"]
    require(after == expected, "rotation changed other saved profile metadata")


def smoke(binary, sandbox, timeout):
    credentials = CredentialManager()
    nonce = uuid.uuid4().hex
    owner = f"release-fixture-{nonce}"
    entra_id = uuid.uuid4()
    entra_name = f"{owner}-entra"
    entra_endpoint = f"sb://{nonce}-entra.invalid/"
    sas_endpoint = f"sb://{nonce}.invalid/"
    canary = f"unrelated-fixture-{uuid.uuid4().hex}"
    initial, rotated, rejected, malformed = [uuid.uuid4().hex for _ in range(4)]
    owned = set()
    secrets = (canary, initial, rotated, rejected, malformed)

    def connection(key, policy="fixture", endpoint=sas_endpoint):
        return f"Endpoint={endpoint};SharedAccessKeyName={policy};SharedAccessKey={key}"

    config_dir = sandbox / "config"
    data_dir = sandbox / "data"
    config_dir.mkdir()
    data_dir.mkdir()
    config_file = config_dir / "config.toml"
    config_file.write_text(
        f'''schema_version = 1
[[profiles]]
id = "{entra_id}"
name = "{entra_name}"
endpoint = "{entra_endpoint}"
auto_connect = true
[profiles.auth]
kind = "azure_ad"
tenant_id = "fixture-tenant"
''', encoding="utf-8",
    )
    env = {**os.environ, "SIFT_CONFIG_DIR": str(config_dir), "APPDATA": str(config_dir),
           "LOCALAPPDATA": str(data_dir), "RUST_LOG": "info"}
    original_entra = tomllib.loads(config_file.read_text(encoding="utf-8"))["profiles"][0]

    def read_config():
        contents = config_file.read_bytes()
        require_secret_free(contents, secrets, "configuration")
        config = tomllib.loads(contents.decode())
        require(config["schema_version"] == 1, "unexpected saved configuration schema")
        return config

    def migrate(name, value, summary, *, invalid_xml=False, reason=None):
        root = ET.Element("configuration")
        namespaces = ET.SubElement(root, "serviceBusNamespaces")
        ET.SubElement(namespaces, "add", key=name, value=value)
        xml = ET.tostring(root, encoding="utf-8")
        if invalid_xml:
            xml += b"<"
        legacy = sandbox / "input.config"
        legacy.write_bytes(xml)
        result = subprocess.run([str(binary), "--import-legacy", str(legacy)],
                                cwd=sandbox, env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=timeout, check=False)
        diagnostics = result.stdout + result.stderr
        require_secret_free(diagnostics, secrets, "import diagnostics")
        require(result.returncode == int(invalid_xml), "packaged import returned an unexpected exit code")
        require(summary.encode() in diagnostics, "packaged import did not report the expected outcome")
        if reason is not None:
            require(reason.encode() in diagnostics, "guarded migration did not report the expected reason")
        if not invalid_xml:
            require(b"secrets stored in Windows Credential Manager" in diagnostics,
                    "packaged process did not pass its native store probe")

    sentinel = target(entra_id, "client_secret")
    absent = target(entra_id)
    try:
        require(credentials.get(absent) is None, "synthetic Entra SAS target already exists")
        owned.add(absent)
        require(credentials.get(sentinel) is None, "synthetic Entra sentinel already exists")
        owned.add(sentinel)
        credentials.set_fixture(sentinel, canary)

        # The importer allocates the SAS UUID. Read only the entry identified by
        # the unique profile saved in this private configuration, never list the vault.
        migrate(owner, connection(initial) + ";TransportType=NetMessaging",
                "1 imported, 0 updated, 0 skipped")
        config = read_config()
        matches = [profile for profile in config["profiles"] if profile["name"] == owner]
        require(len(matches) == 1, "packaged import did not save exactly one SAS profile")
        sas = matches[0]
        profile_id = uuid.UUID(sas["id"])
        require(profile_id.version == 4 and profile_id != entra_id, "invalid synthetic SAS profile ID")
        saved = target(profile_id)
        owned.add(saved)
        require(sas["endpoint"] == sas_endpoint and sas["auth"]["kind"] == "connection_string",
                "saved SAS profile has the wrong identity")
        require(credentials.get(saved) == connection(initial),
                "separate process could not read the migrated and sanitized SAS")

        migrate(owner, connection(rotated), "0 imported, 1 updated, 0 skipped")
        require(credentials.get(saved) == connection(rotated),
                "compatible key rotation did not update the original credential")
        rotated_config = read_config()
        require_rotation(config, rotated_config, profile_id)

        migrate(owner, connection(rejected, "incompatible"), "0 imported, 0 updated, 1 skipped")
        require(read_config() == rotated_config, "incompatible policy changed saved profile metadata")
        migrate(entra_name, connection(rejected, endpoint=entra_endpoint),
                "0 imported, 0 updated, 1 skipped", reason="uses a different authentication method")
        require(read_config() == rotated_config, "Entra collision changed saved profile metadata")
        migrate(owner, connection(malformed), "import failed:", invalid_xml=True)

        final = read_config()
        entra = next((profile for profile in final["profiles"] if profile["id"] == str(entra_id)), {})
        require(all(entra.get(field) == value for field, value in original_entra.items()),
                "guarded migration changed the pre-existing Entra profile")
        require(final == rotated_config, "malformed import changed saved profile metadata")
        require(credentials.get(saved) == connection(rotated), "rejected migration changed the saved SAS")
        require(credentials.get(absent) is None, "guarded migration wrote SAS under the Entra profile")
        require(credentials.get(sentinel) == canary, "an unrelated synthetic credential changed")
        require(not any(data_dir.iterdir()), "unexpected use of the isolated fallback data directory")
    finally:
        # A bad import can create an extra fixture profile before a later
        # assertion fails. Recover its exact target from the private config.
        # If it died after a credential write but before saving the new UUID,
        # the disposable hosted VM teardown owns the unrecoverable entry.
        try:
            for profile in tomllib.loads(config_file.read_text(encoding="utf-8"))["profiles"]:
                if profile.get("name") in (owner, entra_name):
                    profile_id = uuid.UUID(profile["id"])
                    if profile_id.version == 4 and profile_id != entra_id:
                        owned.add(target(profile_id))
        except (KeyError, ValueError, OSError, TypeError):
            pass  # Still remove the already-known targets on parse or save failure.
        failed = False
        for entry in owned:
            try:
                credentials.remove(entry)
                require(credentials.get(entry) is None, "fixture credential remains after cleanup")
            except CheckFailure:
                failed = True
        require(not failed, "Credential Manager fixture cleanup failed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    args = parser.parse_args()
    require(os.name == "nt" and os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted",
            "requires a disposable GitHub-hosted Windows runner")
    require(args.archive.suffix.lower() == ".zip", "expected a Windows release ZIP")
    with tempfile.TemporaryDirectory(prefix="sift-windows-credentials-") as directory:
        sandbox = Path(directory).resolve()
        binary, _ = verify_and_unpack(args.archive.resolve(), sandbox)
        smoke(binary, sandbox, timeout=20)
    print("Verified packaged Windows Credential Manager persistence, rotation, migration guards, and cleanup.")


if __name__ == "__main__":
    try:
        main()
    except CheckFailure as error:
        raise SystemExit(str(error)) from None
    except Exception:
        # Never emit arbitrary subprocess output, file contents, or parser errors.
        raise SystemExit("Windows archive credential smoke failed during archive verification or fixture execution.") from None
