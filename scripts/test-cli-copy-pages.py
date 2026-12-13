"""Reconstruct Card 06's decoded Copy output from packaged CLI pages."""

import gzip
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


SIZE = 1_400_000
PAGE_BYTES = 32_768
TEXT_SHA256 = "eec79df9d5de3d2550ecd8406bff74d4c24d68ecaacf81c359defe9bec9846a4"


def fixture_text():
    first = b'{"first":"sift-distant-hit","data":[\n' + b'"cap-token",\n' * 4097
    last = b'""],\n"last":"sift-distant-hit"}\n'
    row = b'"' + b"x" * 96 + b'",\n'
    rows, tail_bytes = divmod(SIZE - len(first) - len(last), len(row))
    tail = b'"' + b"x" * (tail_bytes - 4) + b'",\n'
    return first + row * rows + tail + last


def check_pages(binary, directory, expected, gzip_input):
    config = directory / "not-a-config-directory"
    config.write_text("local inspection must not use profiles", encoding="ascii")
    environment = dict(
        os.environ,
        SIFT_CONFIG_DIR=str(config),
        DBUS_SESSION_BUS_ADDRESS="unix:path=/sift-payload-test-vault-must-not-exist",
    )
    reconstructed = bytearray()
    pages = (len(expected) + PAGE_BYTES - 1) // PAGE_BYTES
    largest_receipt = 0
    for number in range(1, pages + 1):
        result = subprocess.run(
            [str(binary), "payload", "inspect", str(gzip_input), "--view", "text", "--page", str(number)],
            cwd=directory,
            env=environment,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            check=True,
            timeout=20,
        )
        assert not result.stderr, (number, result.stderr)
        assert 0 < len(result.stdout) < 64 * 1024, number
        largest_receipt = max(largest_receipt, len(result.stdout))
        receipt = json.loads(result.stdout)
        assert receipt["command"] == "payload.inspect"
        assert (receipt["schema_version"], receipt["status"], receipt["count"]) == (1, "ok", 1)
        page, = receipt["items"]
        assert (page["view"], page["page"], page["pages"]) == ("text", number, pages)
        assert page["representation_bytes"] == len(expected) and page["partial"] is False
        start, end = page["start_byte"], page["end_byte"]
        assert start == len(reconstructed) == (number - 1) * PAGE_BYTES, (number, start)
        assert end == min(start + PAGE_BYTES, len(expected)), (number, end)
        text = page["text"].encode("utf-8")
        assert len(text) == end - start and text == expected[start:end], number
        reconstructed.extend(text)

    assert reconstructed == expected
    assert hashlib.sha256(reconstructed).hexdigest() == TEXT_SHA256
    print(json.dumps({
        "pages": pages,
        "decoded_bytes": len(reconstructed),
        "decoded_sha256": TEXT_SHA256,
        "first_page_join_byte": PAGE_BYTES,
        "last_page_start_byte": (pages - 1) * PAGE_BYTES,
        "largest_stdout_bytes": largest_receipt,
    }))


def main():
    if not __debug__:
        raise SystemExit("Run with Python assertions enabled")
    binary = Path(os.environ["SIFT_CLI_TEST_BINARY"])
    assert binary.is_absolute() and binary.is_file(), "Use the absolute path to the verified CLI"
    expected = fixture_text()
    assert len(expected) == SIZE and hashlib.sha256(expected).hexdigest() == TEXT_SHA256
    assert len(sys.argv) <= 2, "Optional argument: retained Card 06 gzip fixture"
    with tempfile.TemporaryDirectory(prefix="sift-copy-pages-") as temporary:
        directory = Path(temporary)
        if len(sys.argv) == 2:
            gzip_input = Path(sys.argv[1]).resolve(strict=True)
            assert gzip.decompress(gzip_input.read_bytes()) == expected
        else:
            gzip_input = directory / "proof.json.gz"
            gzip_input.write_bytes(gzip.compress(expected, compresslevel=6, mtime=0))
        check_pages(binary, directory, expected, gzip_input)


if __name__ == "__main__":
    main()
