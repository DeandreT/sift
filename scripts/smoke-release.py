#!/usr/bin/env python3
"""Verify an archive, run a safe headless import, and confirm a visible desktop window."""

import argparse
import ctypes
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import tomllib
from release_archive import verify_and_unpack


def visible_window(pid):
    if os.name != "nt":
        env = {**os.environ, "LC_ALL": "C"}
        windows = subprocess.run(
            ["xwininfo", "-root", "-tree"], capture_output=True, text=True,
            errors="replace", env=env, check=True,
        ).stdout
        # The X11 title is not unique. Enumerate matching windows and verify
        # both the owning PID and the map state of each candidate.
        for window in re.findall(r'^\s*(0x[0-9a-f]+) "sift":', windows, re.MULTILINE):
            # The window can close between enumeration and either query.
            owner = subprocess.run(
                ["xprop", "-id", window, "_NET_WM_PID"], capture_output=True,
                text=True, env=env, check=False,
            )
            if owner.returncode != 0 or owner.stdout.strip() != f"_NET_WM_PID(CARDINAL) = {pid}":
                continue
            state = subprocess.run(
                ["xwininfo", "-id", window], capture_output=True, text=True, env=env, check=False,
            )
            if state.returncode == 0 and "Map State: IsViewable" in state.stdout:
                return True
        return False
    user32 = ctypes.windll.user32
    found = False
    callback_type = ctypes.WINFUNCTYPE(ctypes.c_bool, ctypes.c_void_p, ctypes.c_void_p)

    def visit(handle, _):
        nonlocal found
        window_pid = ctypes.c_ulong()
        user32.GetWindowThreadProcessId(ctypes.c_void_p(handle), ctypes.byref(window_pid))
        if window_pid.value == pid and user32.IsWindowVisible(ctypes.c_void_p(handle)):
            found = True
        return True

    user32.EnumWindows(callback_type(visit), 0)
    return found


def smoke_gui(binary, env, duration):
    # Capture to a file: a blocked pipe must not make a GUI appear to be healthy.
    with tempfile.TemporaryFile() as log:
        process = subprocess.Popen([str(binary)], env=env, stdout=log, stderr=log)
        try:
            deadline = time.monotonic() + duration
            visible_since = None
            while visible_since is not None or time.monotonic() < deadline:
                if process.poll() is not None:
                    raise RuntimeError(f"desktop exited during the window check (exit {process.returncode})")
                if visible_window(process.pid):
                    now = time.monotonic()
                    if visible_since is None:
                        visible_since = now
                    elif now - visible_since >= 2:
                        print("Desktop window opened and remained open for the smoke check.")
                        return
                else:
                    visible_since = None
                time.sleep(0.25)
            raise RuntimeError(f"desktop window did not appear and remain visible (startup timeout: {duration:g} seconds)")
        except Exception:
            log.seek(0)
            print(log.read().decode(errors="replace"))
            raise
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=10)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--headless-only", action="store_true", help="Skip the GUI check on hosts without a desktop")
    parser.add_argument("--timeout", type=float, default=30)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="sift-release-smoke-") as directory:
        sandbox = Path(directory)
        binary, manifest = verify_and_unpack(args.archive.resolve(), sandbox)

        env = os.environ.copy()
        config_dir = sandbox / "config"
        data_dir = sandbox / "data"
        config_dir.mkdir()
        data_dir.mkdir()
        runtime_dir = sandbox / "runtime"
        runtime_dir.mkdir(mode=0o700)
        # Isolate saved profiles so this check never uses the operator's namespaces.
        env.update({"SIFT_CONFIG_DIR": str(config_dir),
                    "XDG_CONFIG_HOME": str(config_dir), "XDG_DATA_HOME": str(data_dir),
                    "XDG_RUNTIME_DIR": str(runtime_dir),
                    "APPDATA": str(config_dir), "LOCALAPPDATA": str(data_dir)})
        if os.name != "nt":
            # Window verification uses X11; winit otherwise prefers an inherited
            # Wayland session whose socket is outside this isolated runtime dir.
            env.pop("WAYLAND_DISPLAY", None)
            env.pop("WAYLAND_SOCKET", None)
        legacy = sandbox / "empty.config"
        legacy.write_text('<configuration><serviceBusNamespaces><add key="smoke" value="invalid"/></serviceBusNamespaces></configuration>')
        result = subprocess.run([str(binary), "--import-legacy", str(legacy)],
                                env=env, capture_output=True, timeout=args.timeout, check=False)
        if result.returncode != 0:
            raise RuntimeError(f"headless startup failed (exit {result.returncode}): "
                               + result.stderr.decode(errors="replace"))
        saved_configs = list(config_dir.rglob("config.toml"))
        if len(saved_configs) != 1:
            raise RuntimeError("headless import did not create its isolated configuration file")
        config = tomllib.loads(saved_configs[0].read_text())
        if config.get("profiles") or config.get("schema_version") != 1:
            raise RuntimeError("safe import fixture did not produce the expected empty profile configuration")
        print(f"Archive verified; packaged {manifest['version']} binary launched and saved configuration.")
        if not args.headless_only:
            smoke_gui(binary, env, args.timeout)


if __name__ == "__main__":
    main()
