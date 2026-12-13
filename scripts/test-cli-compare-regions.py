"""Test ordered local Compare regions against an extracted sift-cli executable."""

import itertools
import json
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    if not __debug__:
        raise SystemExit("Run with Python assertions enabled")
    binary = Path(os.environ["SIFT_CLI_TEST_BINARY"])
    assert binary.is_absolute() and binary.is_file(), "Use the absolute path to the verified CLI"

    with tempfile.TemporaryDirectory(prefix="sift-compare-regions-") as directory:
        fixtures = Path(directory)
        (fixtures / "before.txt").write_bytes(
            b"start\nold first\nshared one\nshared two\nshared three\nold last\nend\n"
        )
        (fixtures / "after.txt").write_bytes(
            b"start\nnew first\nshared one\nshared two\nshared three\nnew last\nend\n"
        )
        config = fixtures / "not-a-config-directory"
        config.write_bytes(b"local Compare must not use profiles")
        environment = dict(
            os.environ,
            SIFT_CONFIG_DIR=str(config),
            DBUS_SESSION_BUS_ADDRESS="unix:path=/sift-payload-test-vault-must-not-exist",
        )
        result = subprocess.run(
            [str(binary), "payload", "diff", "before.txt", "after.txt"],
            cwd=fixtures,
            env=environment,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            check=True,
            timeout=20,
        )

    assert result.stderr == b""
    assert 0 < len(result.stdout) < 4096
    receipt = json.loads(result.stdout)
    assert (receipt["schema_version"], receipt["status"], receipt["count"]) == (1, "ok", 1)
    payload = receipt["items"][0]["payload"]
    assert payload["status"] == "changed"
    groups = [
        [(line["change"], line["text"]) for line in region]
        for changed, region in itertools.groupby(
            payload["lines"], key=lambda line: line["change"] != "context"
        )
        if changed
    ]
    assert groups == [
        [("removed", "old first"), ("added", "new first")],
        [("removed", "old last"), ("added", "new last")],
    ], groups
    print(json.dumps({"stdout_bytes": len(result.stdout), "ordered_change_regions": groups}))


if __name__ == "__main__":
    main()
