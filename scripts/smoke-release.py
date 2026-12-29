#!/usr/bin/env python3
"""Verify an archive, exercise CLI pipes and headless import, and check desktop startup."""

import argparse
from base64 import b64encode
import ctypes
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
from archive_broker import SCHEDULE, file_sha256, run_broker_fixture, verify_member
from release_archive import EXECUTABLES, PACKAGE_FORMAT, verify_and_unpack


GUARDED_TEST = "vault_free_publish::loopback_vault_free_publish_uses_the_extracted_cli"

# Extend these independent expectations in the PR that changes discovery.
# Keep the v0.9 baseline and prior additions; never infer them from the binary.
BASE_READS = ("capabilities", "profile.list", "entity.list", "entity.get",
              "message.peek", "message.validate")
BASE_WRITES = ("message.send", "message.batch", "message.replay")
EXPECTED_READS = BASE_READS + ("message.archive", "profile.get", "profile.check", "namespace.export",
                              "rule.list", "rule.show", "rule.preview",
                              "namespace.summary", "namespace.investigate", "message.export",
                              "namespace.find", "namespace.trace", "namespace.reopen",
                              "view.list", "view.apply",
                              "payload.inspect", "payload.find", "payload.diff", "payload.export",
                              "settings.get", "diagnostics", "message.preset",
                              "demo.entity.list", "demo.entity.get", "demo.message.peek",
                              "session.stdio", "demo.stdio")
EXPECTED_STDIO = (
    "message.receive", "message.receive_deferred", "message.renew", "message.settle",
    "message.replay", "session.accept", "session.receive", "session.receive_deferred",
    "session.renew", "session.settle", "session.release", "session.state_read",
    "session.state_set", "session.state_clear", "session.close",
)
PROFILE_WRITES = (
    "profile.add", "profile.update", "profile.remove", "profile.import-legacy",
)
VIEW_WRITES = ("view.save", "view.update", "view.rename", "view.remove")
SETTINGS_WRITES = ("settings.set", "settings.import", "settings.export", "settings.reset")
EXPECTED_LOCAL_APPLY = PROFILE_WRITES + VIEW_WRITES + SETTINGS_WRITES
EXPECTED_WRITES = BASE_WRITES + PROFILE_WRITES + (
    "entity.create", "entity.update", "entity.delete", "namespace.import",
    "message.schedule", "message.cancel-scheduled", "message.receive",
    "message.purge", "message.resubmit-all", "message.resend",
    "rule.create", "rule.edit", "rule.delete",
) + VIEW_WRITES + SETTINGS_WRITES + ("message.receive_and_settle", "message.bulk")


def check_guarded_discovery(item, shell):
    commands = item.get("commands")
    exits = item.get("exit_codes")
    if (item.get("access") != "guarded_writes"
            or item.get("demo") != {"offline": True, "max_events": 250, "reset": "--events 0",
                                    "stdio": "demo.stdio", "snapshot_command": "demo.message.peek"}
            or item.get("apply_flag") != "--apply"
            or item.get("stdio_apply_field") != "approval.apply"
            or item.get("stdio_commands") != list(EXPECTED_STDIO)
            or not isinstance(exits, dict) or exits.get("partial_or_unknown") != 6
            or item.get("local_apply_commands") != list(EXPECTED_LOCAL_APPLY)
            or item.get("write_commands") != list(EXPECTED_WRITES)
            or not isinstance(commands, list)
            or not all(isinstance(name, str) for name in commands)
            or sorted(commands) != sorted(EXPECTED_READS + EXPECTED_WRITES)):
        raise RuntimeError(f"{shell}: unexpected guarded CLI discovery")


# Windows PowerShell's text pipelines can recode native UTF-8. Copy bytes on
# the .NET process's three redirected streams, and propagate the child status.
POWERSHELL_PIPE = r"""
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'
$info = [System.Diagnostics.ProcessStartInfo]::new()
$info.FileName = $env:SIFT_SMOKE_CLI
$info.Arguments = $env:SIFT_SMOKE_ARGS
$info.UseShellExecute = $false
$info.CreateNoWindow = $true
$info.RedirectStandardInput = $true
$info.RedirectStandardOutput = $true
$info.RedirectStandardError = $true
$child = [System.Diagnostics.Process]::Start($info)
try {
    $out = $child.StandardOutput.BaseStream.CopyToAsync([Console]::OpenStandardOutput())
    $err = $child.StandardError.BaseStream.CopyToAsync([Console]::OpenStandardError())
    try {
        [Console]::OpenStandardInput().CopyTo($child.StandardInput.BaseStream)
        $child.StandardInput.BaseStream.Flush()
    } catch [System.IO.IOException] {
        # A command that does not read stdin can exit before the pipe is written.
    } finally {
        $child.StandardInput.BaseStream.Close()
    }
    if (-not $child.WaitForExit([int]$env:SIFT_SMOKE_TIMEOUT_MS)) {
        throw 'CLI did not exit before the timeout'
    }
    # Windows PowerShell can emit VoidTaskResult objects if left unassigned.
    $null = $out.GetAwaiter().GetResult()
    $null = $err.GetAwaiter().GetResult()
    exit $child.ExitCode
} finally {
    if (-not $child.HasExited) {
        $child.Kill()
        $child.WaitForExit()
    }
    $child.Dispose()
}
"""


def cli_pipe(binary, args, env, timeout, shell, *, stdin=b""):
    command = [str(binary), *args]
    options = {"start_new_session": True}
    if os.name == "nt":
        options = {"creationflags": subprocess.CREATE_NO_WINDOW}
        env = {**env, "SIFT_SMOKE_CLI": str(binary)}
        arguments = subprocess.list2cmdline(args)
        if shell == "PowerShell":
            env.update(SIFT_SMOKE_ARGS=arguments, SIFT_SMOKE_TIMEOUT_MS=str(int(timeout * 1000)))
            script = b64encode(POWERSHELL_PIPE.encode("utf-16-le")).decode("ascii")
            command = ["powershell.exe", "-NoLogo", "-NoProfile", "-NonInteractive",
                       "-EncodedCommand", script]
            timeout += 5  # Let PowerShell enforce and report the child deadline first.
        else:
            # cmd waits for a directly invoked console executable and returns
            # its status. START /WAIT can return its own success instead.
            prefix = subprocess.list2cmdline([os.environ["ComSpec"], "/D", "/S", "/C"])
            command = f'{prefix} ""%SIFT_SMOKE_CLI%" {arguments}"'
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, env=env, **options) as process:
        try:
            stdout, stderr = process.communicate(stdin, timeout=timeout)
        except subprocess.TimeoutExpired:
            if os.name == "nt":
                # Kill the shell and any unresponsive child holding its pipes open.
                subprocess.run(["taskkill", "/F", "/T", "/PID", str(process.pid)],
                               capture_output=True, timeout=10, check=False)
            else:
                process.kill()
            raise RuntimeError(f"{shell}: sift-cli {' '.join(args)} timed out") from None
        return subprocess.CompletedProcess(command, process.returncode, stdout, stderr)


def smoke_cli(binary, manifest, sandbox, env, timeout, *, guarded_writes=False):
    config = sandbox / "CLI profile"
    config.mkdir()
    empty = sandbox / "empty CLI profile"
    empty.mkdir()
    azure = sandbox / "empty Azure CLI config"
    azure.mkdir()
    home = sandbox / "CLI home"
    home.mkdir()
    env = {**env, "SIFT_CONFIG_DIR": str(config), "AZURE_CONFIG_DIR": str(azure), "HOME": str(home)}
    for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "MIR_SOCKET", "XAUTHORITY",
                "DBUS_SESSION_BUS_ADDRESS"):
        env.pop(key, None)

    profile = {"id": "00000000-0000-4000-8000-000000000001", "name": "staging café",
               "auth": "connection_string", "environment": "staging"}
    (config / "config.toml").write_text(
        f"""schema_version = 1
[[profiles]]
id = "{profile['id']}"
name = "{profile['name']}"
environment = "staging"
auth = {{kind = "connection_string"}}
""", encoding="utf-8",
    )
    for shell in ("PowerShell", "cmd") if os.name == "nt" else ("Linux with no display or TTY",):
        def check(args, *, code=0, config_dir=config, stdin=b""):
            result = cli_pipe(binary, args, {**env, "SIFT_CONFIG_DIR": str(config_dir)},
                              timeout, shell, stdin=stdin)
            label = f"{shell}: sift-cli {' '.join(args)}"
            stdout, stderr = result.stdout.decode("utf-8"), result.stderr.decode("utf-8")
            if result.returncode != code or (code == 0 and stderr):
                raise RuntimeError(f"{label}: expected exit {code}; got {result.returncode}, stderr={stderr!r}")
            return stdout, stderr

        help_text, _ = check(["--help"])
        if "sift-cli" not in help_text or "usage:" not in help_text.lower():
            raise RuntimeError(f"{shell}: missing CLI help on stdout")
        version, _ = check(["--version"])
        if version.splitlines() != [f"sift-cli {manifest['version']}"]:
            raise RuntimeError(f"{shell}: CLI version {version.strip()!r} disagrees with the manifest")
        stdout, stderr = check(["--not-a-sift-option"], code=2)
        diagnostic = "sift-cli: invalid arguments; use --help."
        if stdout or stderr not in (f"{diagnostic}\n", f"{diagnostic}\r\n"):
            raise RuntimeError(f"{shell}: expected only a redacted unknown-option diagnostic on stderr")

        stdout, _ = check(["capabilities", "--output", "json"])
        capabilities = json.loads(stdout)
        if (capabilities["schema_version"], capabilities["command"], capabilities["status"]) != (1, "capabilities", "ok"):
            raise RuntimeError(f"{shell}: unexpected capabilities JSON envelope")
        if not isinstance(capabilities["items"], list) or not 0 < capabilities["count"] == len(capabilities["items"]):
            raise RuntimeError(f"{shell}: unexpected capabilities item count")
        if guarded_writes:
            if capabilities["count"] != 1:
                raise RuntimeError(f"{shell}: unexpected guarded CLI discovery")
            check_guarded_discovery(capabilities["items"][0], shell)
            for verb, flags in (("receive", ["--mode", "receive-and-delete"]),
                                ("purge", []), ("resubmit-all", [])):
                args = ["message", verb, "--profile", profile["id"], "--queue", "orders", *flags]
                for limit in ([], ["--limit", "0"], ["--limit", "251"]):
                    stdout, stderr = check(args + limit, code=2)
                    if stdout or stderr.strip() != diagnostic:
                        raise RuntimeError(f"{shell}: unexpected {verb} limit diagnostic")
            template = {
                "format": "sift-message", "version": 3,
                "body": {"encoding": "utf8", "data": "東京 café"},
                "ttl": {"secs": 0, "nanos": 125000000},
                "application_properties": [{"name": "attempt", "value": {"type": "int", "value": 3}}],
            }
            stdout, _ = check(["message", "validate", "--file", "-", "--output", "jsonl"],
                              stdin=json.dumps(template, ensure_ascii=False).encode("utf-8"))
            envelope = {"schema_version": 1, "command": "message.validate"}
            expected = [
                {**envelope, "type": "item", "item": {
                    "body_encoding": "utf8", "body_bytes": 12,
                    "application_property_count": 1, "ttl_ms": 125,
                }},
                {**envelope, "type": "status", "status": "ok", "count": 1},
            ]
            if not stdout.endswith("\n") or [json.loads(line) for line in stdout.splitlines()] != expected:
                raise RuntimeError(f"{shell}: unexpected result from redirected UTF-8 template")
            print(f"{shell}: extracted sift-cli consumed and validated the 12-byte UTF-8 body on stdin.")

        for directory, items in [(config, [profile]), (empty, [])]:
            stdout, _ = check(["profile", "list", "--output", "jsonl"], config_dir=directory)
            envelope = {"schema_version": 1, "command": "profile.list"}
            expected = [{**envelope, "type": "item", "item": item} for item in items]
            expected.append({**envelope, "type": "status", "status": "ok", "count": len(items)})
            if not stdout.endswith("\n") or [json.loads(line) for line in stdout.splitlines()] != expected:
                raise RuntimeError(f"{shell}: unexpected profile JSONL items or final status")
        print(f"{shell}: extracted sift-cli {manifest['version']} passed redirected offline checks.")


def smoke_guarded_writes(binary, manifest, archive, env, target_dir):
    """Run the two vault-free broker tests against the verified archive member."""
    verify_member(binary, manifest["files"][binary.name])
    env = env.copy()
    for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "MIR_SOCKET", "XAUTHORITY",
                "DBUS_SESSION_BUS_ADDRESS", "SIFT_CLI_TEST_PRIVATE_VAULT"):
        env.pop(key, None)
    run_broker_fixture(binary, env, target_dir, GUARDED_TEST)
    run_broker_fixture(binary, env, target_dir, SCHEDULE)
    print("Guarded archive proof: " + json.dumps({
        "broker_tests": [GUARDED_TEST, SCHEDULE],
        "archive": archive.name, "archive_sha256": file_sha256(archive),
        "target": manifest["target"], "member": binary.name,
        "member_sha256": manifest["files"][binary.name],
        "preview_and_denial_deliveries": 0, "confirmed_apply_deliveries": 1,
    }, sort_keys=True))


def private_linux_session(command, env):
    # Keep keyring sockets below the Unix path limit even with a long TMPDIR.
    wrapper = Path(__file__).resolve().with_name("with-cli-test-vault.sh")
    with tempfile.TemporaryDirectory(prefix="sift-", dir="/tmp") as root:
        env = {**env, "TMPDIR": root}
        env.pop("SSH_AUTH_SOCK", None)
        subprocess.run(["bash", str(wrapper), str(Path(root) / "vault"), *command],
                       env=env, stdin=subprocess.DEVNULL, check=True)


def smoke_portable_fixtures(binary, manifest, archive, sandbox, env, target_dir, *, linux_floci_peek):
    scripts = Path(__file__).resolve().parent
    command = [sys.executable, str(scripts / "archive_broker.py"), str(binary),
               "--archive-sha256", file_sha256(archive),
               "--member-sha256", manifest["files"][binary.name]]
    if target_dir is not None:
        command += ["--cargo-target-dir", str(target_dir.resolve())]
    if linux_floci_peek:
        command.append("--linux-floci-peek")
    env = {**env, "AZURE_CONFIG_DIR": str(sandbox / "empty Azure CLI config")}
    if os.name != "nt":
        private_linux_session(command, env)
    else:
        subprocess.run(command, stdin=subprocess.DEVNULL, env=env, check=True)


def verify_signed_draft(archive, manifest, tag, certificate_identity):
    directory = archive.parent
    receipt = json.loads((directory / "draft-receipt.json").read_text(encoding="utf-8"))
    repo = Path(__file__).resolve().parents[1]
    revision, tree = subprocess.check_output(
        ["git", "show", "-s", "--format=%H%n%T", "HEAD"], cwd=repo, text=True,
    ).splitlines()
    subprocess.run(["git", "diff", "--quiet", "HEAD", "--"], cwd=repo, check=True)
    if (receipt["tag"], receipt["revision"], receipt["tree"], receipt["target"]) != (
        tag, revision, tree, manifest["target"],
    ) or (manifest.get("git_revision"), manifest.get("source_tree_dirty"), f"v{manifest['version']}") != (
        revision, False, tag,
    ):
        raise ValueError("draft download is not from the matching clean tagged source tree")

    bundle = directory / f"{archive.name}.bundle"
    members = (archive, directory / f"{archive.name}.sha256", bundle)
    assets = receipt["assets"]
    if set(assets) != {path.name for path in members}:
        raise ValueError("expected exactly the archived draft asset triplet")
    for path in members:
        asset = assets[path.name]
        if not isinstance(asset["id"], int) or asset["id"] <= 0 or file_sha256(path) != asset["sha256"]:
            raise ValueError(f"draft download receipt mismatch: {path.name}")
    signer = runpy.run_path(str(repo / "scripts/draft-release.py"))["CosignSigner"](certificate_identity)
    signer.verify_blob(archive, bundle)
    print("Signed draft download proof: " + json.dumps(receipt, sort_keys=True))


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


def smoke_gui(binary, env, duration, version):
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
                        log.seek(0)
                        if f"sift {version} starting".encode() not in log.read():
                            raise RuntimeError(f"desktop startup did not report packaged version {version}")
                        print(f"Desktop {version} window opened and remained open for the smoke check.")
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
    parser.add_argument("--guarded-writes", action="store_true",
                        help="Require the checked-out vault-free tests to qualify the extracted CLI")
    parser.add_argument("--portable-fixtures", action="store_true",
                        help="Also run the per-host process and disposable-vault broker fixtures")
    parser.add_argument("--linux-floci-peek", action="store_true",
                        help="Verify Peek, topology, removal and replay against disposable Linux Floci")
    parser.add_argument("--cargo-target-dir", type=Path,
                        help="Reuse this Cargo build directory for the guarded write fixture")
    parser.add_argument("--signed-draft-tag", help="Require and verify the matching signed draft download receipt")
    parser.add_argument("--cosign-certificate-identity", help="Expected signing workflow identity for that tag")
    parser.add_argument("--timeout", type=float, default=30)
    args = parser.parse_args()
    if args.signed_draft_tag and (not args.cosign_certificate_identity or not args.portable_fixtures):
        parser.error("--signed-draft-tag requires --cosign-certificate-identity and --portable-fixtures")
    if args.signed_draft_tag and os.name != "nt" and not args.linux_floci_peek:
        parser.error("Linux signed draft qualification requires --linux-floci-peek")
    if args.portable_fixtures and not args.guarded_writes:
        parser.error("--portable-fixtures requires --guarded-writes")
    if args.linux_floci_peek and (os.name == "nt" or not args.portable_fixtures):
        parser.error("--linux-floci-peek requires the Linux portable-fixtures path")
    with tempfile.TemporaryDirectory(prefix="sift-release-smoke-") as directory:
        sandbox = Path(directory)
        archive = args.archive.resolve()
        if args.guarded_writes:
            # Verify, extract and fingerprint the same private snapshot, even
            # if the input download or its sidecar is replaced during testing.
            snapshot = sandbox / archive.name
            shutil.copyfile(archive, snapshot)
            shutil.copyfile(archive.with_name(archive.name + ".sha256"),
                            snapshot.with_name(snapshot.name + ".sha256"))
            if args.signed_draft_tag:
                shutil.copyfile(archive.with_name(archive.name + ".bundle"),
                                snapshot.with_name(snapshot.name + ".bundle"))
                shutil.copyfile(archive.parent / "draft-receipt.json", sandbox / "draft-receipt.json")
            archive = snapshot
        binary, manifest = verify_and_unpack(archive, sandbox / "unpacked archive")
        if args.guarded_writes and manifest["package_format_version"] != PACKAGE_FORMAT:
            raise ValueError("guarded write qualification requires an archive with sift-cli")
        if args.signed_draft_tag:
            verify_signed_draft(archive, manifest, args.signed_draft_tag, args.cosign_certificate_identity)

        env = os.environ.copy()
        env.pop("GH_TOKEN", None)
        env.pop("GITHUB_TOKEN", None)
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
        if manifest["package_format_version"] == PACKAGE_FORMAT:
            target = manifest["target"]
            cli = binary.with_name(EXECUTABLES[target][1])
            smoke_cli(cli, manifest, sandbox, env, args.timeout, guarded_writes=args.guarded_writes)
            if args.guarded_writes:
                smoke_guarded_writes(cli, manifest, archive, env, args.cargo_target_dir)
            if args.portable_fixtures:
                smoke_portable_fixtures(cli, manifest, archive, sandbox, env, args.cargo_target_dir,
                                        linux_floci_peek=args.linux_floci_peek)
        if args.guarded_writes and sys.platform == "linux":
            # Start the desktop bus with a disposable HOME, not the caller's.
            # Restore X11 only to the child after the headless keyring starts.
            display = []
            if not args.headless_only and "DISPLAY" in env:
                authority = env.get("XAUTHORITY") or str(Path.home() / ".Xauthority")
                display = [f"DISPLAY={env['DISPLAY']}", f"XAUTHORITY={authority}"]
            script = Path(__file__).resolve()
            private_linux_session([
                "env", *display, sys.executable, "-c",
                "import os, runpy, sys; from pathlib import Path; "
                "sys.path.insert(0, str(Path(sys.argv[1]).parent)); "
                "runpy.run_path(sys.argv[1])['smoke_desktop']("
                "Path(sys.argv[2]), os.environ, float(sys.argv[3]), sys.argv[4], sys.argv[5] == 'True')",
                str(script), str(binary), str(args.timeout), manifest["version"], str(args.headless_only),
            ], env)
        else:
            smoke_desktop(binary, env, args.timeout, manifest["version"], args.headless_only)


def smoke_desktop(binary, env, timeout, version, headless_only):
    config_dir = Path(env["SIFT_CONFIG_DIR"])
    legacy = config_dir.parent / "empty.config"
    legacy.write_text('<configuration><serviceBusNamespaces><add key="smoke" value="invalid"/></serviceBusNamespaces></configuration>')
    result = subprocess.run([str(binary), "--import-legacy", str(legacy)],
                            env=env, capture_output=True, timeout=timeout, check=False)
    if result.returncode != 0:
        raise RuntimeError(f"headless startup failed (exit {result.returncode}): "
                           + result.stderr.decode(errors="replace"))
    saved_configs = list(config_dir.rglob("config.toml"))
    if len(saved_configs) != 1:
        raise RuntimeError("headless import did not create its isolated configuration file")
    config = tomllib.loads(saved_configs[0].read_text())
    if config.get("profiles") or config.get("schema_version") != 1:
        raise RuntimeError("safe import fixture did not produce the expected empty profile configuration")
    print(f"Archive verified; packaged {version} binary launched and saved configuration.")
    if not headless_only:
        smoke_gui(binary, {**env, "RUST_LOG": "sift=info"}, timeout, version)


if __name__ == "__main__":
    main()
