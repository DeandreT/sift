"""Run release fixtures against the exact executable verified by archive smoke."""

import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess


READ_FIXTURES = (
    "loopback_denial_and_deadline_use_real_processes",
    "loopback_entity_list_and_get_use_exact_management_routes",
    "loopback_entity_list_and_get_preserve_missing_counts",
    "peek_peer::loopback_listen_only_scope_peeks_exact_queue_without_namespace_management",
    "peek_peer::loopback_reports_budget_and_amqp_authorization_failures",
    "peek_peer::loopback_transfer_peek_continues_without_duplicates_and_ends_empty",
    "peek_peer::loopback_transfer_subscription_keeps_sequence_bytes_and_types",
    "loopback_cancellation_during_namespace_read_uses_real_process",
    "dashboard::loopback_dashboard_distinguishes_unknown_from_confirmed_zero_in_watch",
    "dashboard::loopback_dashboard_reports_filtered_counts_and_a_bounded_partial_watch",
    "dashboard::loopback_dashboard_preserves_missing_metrics_across_filters_and_watch",
    "dashboard::loopback_dashboard_namespace_profile_reads_exact_queue_and_full_summary",
    "dashboard::loopback_dashboard_rejects_messaging_only_profiles_without_management_traffic",
    "dashboard::loopback_dashboard_watch_can_cancel_after_its_first_flushed_sample",
    "peek_peer::loopback_triage_exports_each_exact_scope_as_typed_templates_and_display_csv",
)
WRITE_FIXTURES = (
    "publish_peer::loopback_writes_keep_exact_effects_across_rejection_and_disconnect",
    "replay_wire::loopback_replay_move_only_completes_the_confirmed_source_delivery",
)
LINUX_CANCELLATION = "peek_peer::loopback_cancellation_during_link_teardown_is_reported"
FLOCI_PEEK = "floci_peek_is_bounded_and_preserves_payload_and_values"


def file_sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def run_archive_tests(binary, env, target_dir, suite, args, label, *, floci=False):
    command = ["cargo", "test", "--locked", "-p", "sift-cli", "--test", suite]
    if target_dir is not None:
        command += ["--target-dir", str(target_dir.resolve())]
    command += ["--", "--color", "never", *args]
    if floci:
        # Bound the test inside the wrapper, so startup uses its own deadlines
        # and the wrapper can still remove its Docker fixture on test timeout.
        wrapper = Path(__file__).resolve().with_name("with-floci.sh")
        command = ["bash", str(wrapper), "timeout", "--kill-after=10s", "600s", *command]
    env = {**env, "SIFT_CLI_TEST_BINARY": str(binary.resolve(strict=True)),
           "NO_PROXY": "127.0.0.1,localhost", "no_proxy": "127.0.0.1,localhost"}
    options = ({"creationflags": subprocess.CREATE_NO_WINDOW} if os.name == "nt"
               else {"start_new_session": True})
    with subprocess.Popen(command, cwd=Path(__file__).resolve().parents[1], env=env,
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, **options) as fixture:
        try:
            output, _ = fixture.communicate(timeout=None if floci else 600)
        except subprocess.TimeoutExpired:
            if os.name == "nt":
                subprocess.run(["taskkill", "/F", "/T", "/PID", str(fixture.pid)],
                               capture_output=True, timeout=10, check=False)
                if fixture.poll() is None:
                    fixture.kill()
            else:
                try:
                    os.killpg(fixture.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            raise RuntimeError(f"archive fixture timed out: {label}; fixture output withheld") from None
    # Broker assertion failures may include raw synthetic authentication bytes.
    if fixture.returncode != 0:
        if label == "loopback_cancellation_during_namespace_read_uses_real_process":
            stages = re.findall(rb"^sift-cancel: (request|attach|isolation|handler|generate|shutdown|helper|response)\r?$",
                                output, re.MULTILINE)
            if stages:
                label += f" (stage: {stages[-1].decode('ascii')})"
        raise RuntimeError(f"archive fixture failed: {label} (exit {fixture.returncode}); fixture output withheld")
    return output.splitlines()


def run_broker_fixture(binary, env, target_dir, selector, *, ignored=False, floci=False):
    args = ["--exact", selector]
    if ignored:
        args += ["--ignored", "--test-threads=1"]
    lines = run_archive_tests(binary, env, target_dir, "broker", args, selector, floci=floci)
    if lines.count(b"running 1 test") != 1 or lines.count(f"test {selector} ... ok".encode()) != 1:
        raise RuntimeError(f"archive fixture did not pass exactly once: {selector}; fixture output withheld")


def run_portable_fixtures(binary, env, target_dir, archive_sha256, member_sha256):
    if not binary.is_absolute() or file_sha256(binary) != member_sha256:
        raise ValueError("portable fixtures require the absolute, digest-verified archive member")
    if env.get("SIFT_CLI_TEST_PRIVATE_VAULT") != "1":
        raise ValueError("portable fixtures require the opted-in disposable credential-store fixture")
    if os.name != "nt" and not env.get("DBUS_SESSION_BUS_ADDRESS"):
        raise ValueError("Linux portable fixtures require an isolated Secret Service bus")

    processes = run_archive_tests(binary, env, target_dir, "process", [], "offline processes")
    if processes.count(b"test saved_triage_view_round_trips_without_opening_the_vault ... ok") != 1:
        raise RuntimeError("saved-view archive process proof missing or duplicated")
    counts = [int(match[1]) for line in processes
              if (match := re.match(rb"test result: ok\. (\d+) passed; 0 failed;", line))]
    if len(counts) != 1 or counts[0] < (4 if os.name == "nt" else 6):
        raise RuntimeError("too few archive process tests passed; fixture output withheld")

    selectors = READ_FIXTURES + WRITE_FIXTURES
    if os.name != "nt":
        selectors += (LINUX_CANCELLATION,)
    for selector in selectors:
        run_broker_fixture(binary, env, target_dir, selector, ignored=True)
        print(f"Archived broker fixture passed once: {selector}", flush=True)
    print("Portable archive proof: " + json.dumps({
        "archive_sha256": archive_sha256, "member": binary.name, "member_sha256": member_sha256,
        "process_tests": counts[0], "broker_tests": selectors,
        "credential_fixture": "disposable Windows account" if os.name == "nt" else "isolated Secret Service",
        "namespace_read_cancellation": "Windows Ctrl+C" if os.name == "nt" else "Linux SIGTERM",
    }, sort_keys=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--archive-sha256", required=True)
    parser.add_argument("--member-sha256", required=True)
    parser.add_argument("--cargo-target-dir", type=Path)
    parser.add_argument("--linux-floci-peek", action="store_true")
    args = parser.parse_args()
    if args.linux_floci_peek and os.name == "nt":
        parser.error("the disposable Floci fixture is Linux-only")
    if os.name == "nt":
        # A CI shell can pass down the console's ignore-Ctrl+C attribute.
        # Installing a handler in the CLI does not clear that inherited bit.
        # Restore normal delivery in this dedicated fixture process before
        # spawning Cargo, without changing the calling shell or sending a signal.
        if not ctypes.windll.kernel32.SetConsoleCtrlHandler(None, False):
            raise ctypes.WinError()
    run_portable_fixtures(args.binary, os.environ, args.cargo_target_dir,
                          args.archive_sha256, args.member_sha256)
    if args.linux_floci_peek:
        run_broker_fixture(args.binary, os.environ, args.cargo_target_dir, FLOCI_PEEK,
                           ignored=True, floci=True)
        print("Linux Floci archive proof: " + json.dumps({
            "archive_sha256": args.archive_sha256, "member_sha256": args.member_sha256,
            "broker_test": FLOCI_PEEK,
        }, sort_keys=True))


if __name__ == "__main__":
    main()
