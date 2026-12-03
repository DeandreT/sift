#!/usr/bin/env python3
"""Run with xvfb-run to check X11 window ownership in the release smoke."""

import os
from pathlib import Path
import runpy
import subprocess
import time


def main():
    smoke = runpy.run_path(str(Path(__file__).with_name("smoke-release.py")))
    # Deliberately give a different process the expected application title.
    with subprocess.Popen(
        ["xmessage", "-title", "sift", "Unrelated test window"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    ) as unrelated:
        try:
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                result = subprocess.run(
                    ["xwininfo", "-name", "sift"], capture_output=True, timeout=2,
                )
                if result.returncode == 0:
                    break
                time.sleep(0.1)
            else:
                raise AssertionError("could not open the unrelated X11 test window")

            if smoke["visible_window"](os.getpid()):
                raise AssertionError("an unrelated window satisfied the release smoke")
        finally:
            if unrelated.poll() is None:
                unrelated.terminate()
                try:
                    unrelated.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    unrelated.kill()
    print("An unrelated window titled sift did not satisfy the release smoke.")


if __name__ == "__main__":
    main()
