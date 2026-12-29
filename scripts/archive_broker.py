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
import sys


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
SCHEDULE = "stateless::stateless_loopback_schedules_and_cancels_without_vault"
LOCKED_STORE = "headless_vault_leaves_config_and_item_when_collection_is_locked"
PROCESS_TARGETS = {
    "process": (
        "discovery_ignores_invalid_config_vault_display_and_stdin",
        "profiles_are_local_and_jsonl_always_has_a_terminal_record",
        "validate_template_accepts_legacy_files_and_typed_binary_stdin_offline",
        "invalid_templates_have_a_redacted_terminal_error",
        "bulk_review_is_offline_and_changed_jobs_cannot_apply",
        "archive_and_preset_have_distinct_offline_command_surfaces",
        "investigation_previews_exact_dead_letters_and_reports_missing_profiles_offline",
        "saved_investigations_round_trip_offline_and_refuse_stale_sources",
        "search_and_trace_preview_private_ids_and_report_missing_sources",
        "preset_preview_is_offline_and_values_require_opt_in",
        "preset_defaults_before_wire_validation_without_the_batch_row_limit",
        "offline_preset_rejects_scope_conflicts_invalid_inputs_and_protected_whitespace",
        "batch_preflight_is_offline_atomic_and_only_includes_message_contents_on_request",
        "batch_preflight_and_publish_reject_csv_names_and_bound_diagnostics",
        "write_previews_and_production_rejections_do_not_load_credentials",
        "replay_preview_rejects_a_subscription_written_as_a_queue",
        "unsafe_arguments_and_invalid_limits_never_echo_values",
        "ambiguous_selection_refuses_before_reading_the_vault",
        "profile_edits_preserve_v1_preferences_and_never_launch_sign_in",
        "profile_sovereign_cli_checks_saved_tenant_and_authority",
        "management_preview_and_invalid_input_never_open_the_broker",
        "legacy_import_checks_the_whole_input_and_ambiguous_ids_before_vault_access",
        "stateless_write_previews_and_production_guards_are_offline",
        "destructive_message_commands_require_an_explicit_bounded_limit",
        "stateless_replay_rejects_ambiguous_selection_and_destructive_transfer_scope",
        "rule_preview_uses_typed_metadata_and_works_with_an_unreadable_profile_config",
        "rule_write_preflights_refuse_before_loading_credentials",
        "saved_triage_view_round_trips_without_opening_the_vault",
        "demo_discovery_is_additive_and_offline",
        "demo_pages_and_explicit_events_reproduce_without_a_profile",
        "demo_rejects_profiles_and_large_steps_and_distinguishes_empty_from_missing",
    ),
    "payload": (
        "payload_compares_exact_decoded_gzip_and_preserves_the_container_on_export",
        "payload_commands_reject_apply_without_creating_a_file",
        "payload_inspects_json_and_selects_a_tree_path",
        "payload_inspects_xml_binary_and_malformed_stdin",
        "payload_gzip_pages_find_and_export_keep_original_bytes",
        "payload_exports_typed_templates_and_one_multipart_peek_capture",
        "payload_diff_distinguishes_typed_properties_without_readable_bodies",
        "payload_rejects_structured_views_of_incomplete_gzip",
        "payload_diff_compares_instants_and_rejects_ambiguous_property_sets",
        "payload_diff_uses_a_per_body_limit_and_bounded_output",
    ),
    "process_settings": (
        "local_commands_are_discoverable_without_loading_config",
        "settings_process_previews_applies_and_resets_only_editable_fields",
        "settings_process_round_trips_desktop_theme_and_preferences",
        "diagnostics_process_has_only_support_metadata_in_pipes_and_file",
    ),
    "demo_workflows": (
        "copy_and_move_follow_public_topic_rules_and_reset",
        "held_actions_refuse_foreign_handles_and_track_deferred_and_dead_letter_state",
        "sessions_keep_local_ownership_and_reset_on_release_and_expiry",
    ),
}
LINUX_PROCESS = (
    "failed_sas_profile_save_never_keeps_a_dangling_config_or_echoes_the_secret",
    "saved_sas_without_a_session_has_a_terminal_authorization_error",
    "entra_token_failure_never_starts_sign_in_or_echoes_tool_output",
)
LOCK_PEER = "lock_session::lock_session_peer::"
LOCK_FIXTURES = (
    "lock_session::loopback_stdio_bounds_idle_lifetime_and_rejects_incomplete_input",
    LOCK_PEER + "loopback_scoped_stdio_owns_only_the_saved_receiver_and_closes_on_eof",
    LOCK_PEER + "loopback_session_inspection_argv_peeks_main_metadata_without_owning_a_lease",
    LOCK_PEER + "loopback_subscription_inspection_argv_peeks_main_metadata_without_owning_a_lease",
    LOCK_PEER + "loopback_stdio_owns_delivery_across_requests_and_releases_on_eof",
    LOCK_PEER + "loopback_stdio_broken_settlement_pipe_requires_reconciliation",
    LOCK_PEER + "loopback_stdio_timeout_keeps_confirmed_and_unattempted_settlements",
    LOCK_PEER + "loopback_stdio_replays_only_the_selected_held_dlq_delivery",
    LOCK_PEER + "loopback_replay_refuses_when_the_owning_receiver_closes_before_publish",
    LOCK_PEER + "loopback_expiry_refusal_and_detached_settlement_are_reported_by_the_process",
    LOCK_PEER + "loopback_broker_session_owns_deliveries_and_distinguishes_state_results",
)
LOOPBACK = READ_FIXTURES + WRITE_FIXTURES + LOCK_FIXTURES + (
    "loopback_apply_rejects_a_replaced_credential_before_connecting",
    "loopback_scoped_binding_rotates_and_retires_with_the_profile",
    "loopback_legacy_refresh_requires_production_confirmation_before_any_save",
    "scoped_writes::loopback_scoped_stateless_writes_use_only_the_saved_grant",
    "loopback_headless_vault_creates_reads_and_deletes_desktop_compatible_credentials",
    "loopback_principal_profile_uses_its_saved_cloud_and_versioned_secret",
    "loopback_profile_snapshot_never_pairs_old_approval_with_a_rotated_secret",
    "loopback_profile_rejects_a_different_emulator_management_destination",
    "loopback_profile_rejects_a_different_persisted_credential_destination",
    "loopback_delete_checks_the_entity_kind_and_refuses_weak_revisions",
    "loopback_stale_update_does_not_reapply_over_a_concurrent_edit",
    "loopback_import_refuses_rule_replacement_before_other_writes",
    "loopback_import_blocks_a_new_subscription_with_a_custom_default_rule",
    "loopback_import_never_recreates_a_disappeared_subscription_with_a_custom_default",
    "loopback_import_reports_a_known_missing_revision_without_attempting_a_write",
    "loopback_import_rejects_misspelled_fields_before_connecting",
    "loopback_import_review_prints_a_read_only_per_entity_plan",
    "loopback_import_denied_lookup_after_review_blocks_all_creates",
    "loopback_import_reports_definite_partial_apply_and_unattempted_rows",
    "loopback_import_deadline_keeps_confirmed_and_unattempted_rows",
    "loopback_import_rejects_invalid_fields_and_noncanonical_names_before_connecting",
    "loopback_scoped_profile_rejects_unrelated_targets_before_connecting",
    "peek_peer::loopback_profile_check_verifies_exact_scoped_subscription_without_namespace_management",
    "topology_peer::loopback_topology_lifecycle_and_namespace_round_trip",
    "stateless::stateless_loopback_schedules_and_cancels_exactly_once",
    "stateless_wire::loopback_stateless_resend_uses_only_the_exact_peeked_row",
    "stateless_wire::loopback_stateless_receive_delete_and_purge_respect_the_limit",
    "stateless_wire::loopback_stateless_replay_selects_rows_and_bounds_default_resubmit",
    "replay_receipt_review::loopback_review_ambiguous_move_receipt_with_read_only_peeks",
    "rule_peer::loopback_rule_reads_and_applies_use_the_expected_broker_route",
    "rule_peer::loopback_rule_edit_reports_restore_and_failed_restore_separately",
    "rule_peer::loopback_rule_edit_distinguishes_unreadable_snapshot_from_unknown_rollback",
    "rule_peer::loopback_rule_edit_rejects_stale_original_before_delete",
    "rule_peer::loopback_interrupted_rule_edit_never_claims_restoration",
    "rule_peer::loopback_rule_production_requires_typed_target_before_contacting_broker",
    "rule_peer::loopback_rule_scoped_credential_cannot_read_or_write_rules",
)
WINDOWS_LOOPBACK = (
    "rule_peer::loopback_interrupted_rule_edit_windows_ctrl_c_never_claims_restoration",
    LOCK_PEER + "loopback_windows_console_cancellation_releases_an_owned_delivery",
)
LINUX_LOOPBACK = (
    LINUX_CANCELLATION,
    "lock_session::loopback_stdio_closes_on_sigterm",
    "loopback_headless_vault_leaves_config_and_item_when_service_is_unavailable",
)
FLOCI_REPLAY = "lock_session::floci_stdio_replay_uses_selected_dlq_handle_and_the_shared_receipt"
FLOCI = (
    FLOCI_PEEK, "floci_profile_and_topology_lifecycle_use_the_cli_process",
    "lock_session::floci_stdio_owns_delivery_across_requests_and_releases_on_eof",
    FLOCI_REPLAY,
    "stateless::stateless_floci_resends_an_exact_row_and_bounds_removal",
    "stateless::stateless_floci_replay_selection_and_default_drain_are_bounded",
)


def file_sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def run_archive_tests(binary, env, target_dir, suite, args, label, required, *, floci=False):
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
        lines = set(output.splitlines())
        failed = [name for name in required if f"test {name} ... FAILED".encode() in lines]
        if failed:
            label += ": " + ", ".join(failed)
        if suite == "broker":
            stages = re.findall(rb"^sift-cancel: (request|attach|isolation|handler|generate|shutdown|helper|response)\r?$",
                                output, re.MULTILINE)
            if stages:
                label += f" (stage: {stages[-1].decode('ascii')})"
            if floci and FLOCI_REPLAY in failed:
                stages = re.findall(
                    rb"^sift-replay: (seed|dead-letter|receive|preview|routed-copy|changed-profile|"
                    rb"confirmation|copy|move|consumed|destination)\r?$", output, re.MULTILINE)
                if stages:
                    label += f" (replay stage: {stages[-1].decode('ascii')})"
        raise RuntimeError(f"archive fixture failed: {label} (exit {fixture.returncode}); fixture output withheld")
    names = passed_names(output.splitlines(), required, label)
    print(f"Archived {suite} passes: " + json.dumps(names), flush=True)
    return names


def run_broker_fixture(binary, env, target_dir, selector, *, ignored=False):
    args = ["--exact", selector]
    if ignored:
        args += ["--ignored", "--test-threads=1"]
    run_archive_tests(binary, env, target_dir, "broker", args, selector, (selector,))


def passed_names(lines, required, suite):
    names = [m[1].decode("ascii") for line in lines
             if (m := re.fullmatch(rb"test ([\w:]+) \.\.\. ok", line))]
    summaries = [int(m[1]) for line in lines if (m := re.match(
        rb"test result: ok\. (\d+) passed; 0 failed; 0 ignored; 0 measured;", line))]
    starts = [int(m[1]) for line in lines if (m := re.fullmatch(rb"running (\d+) tests?", line))]
    if (not names or starts != [len(names)] or summaries != starts or len(set(names)) != len(names)
            or len(set(required)) != len(required) or set(required) != set(names)):
        raise RuntimeError(f"incomplete archive proof: {suite}; fixture output withheld")
    return names


def verify_member(binary, member_sha256):
    expected = "sift-cli.exe" if os.name == "nt" else "sift-cli"
    if (not binary.is_absolute() or binary.name != expected or binary.is_symlink()
            or not binary.is_file() or (os.name != "nt" and not os.access(binary, os.X_OK))
            or file_sha256(binary) != member_sha256):
        raise ValueError("portable fixtures require the absolute, digest-verified archive member")


def run_payload_fixture(binary, env, filename):
    script = Path(__file__).resolve().with_name(filename)
    # Ignore inherited Python optimization flags: these fixtures require assertions.
    result = subprocess.run(
        [sys.executable, "-I", str(script)], stdin=subprocess.DEVNULL,
        env={**env, "SIFT_CLI_TEST_BINARY": str(binary)}, capture_output=True,
        timeout=180, check=True,
    )
    return json.loads(result.stdout)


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
    binary, env, target_dir = args.binary, os.environ, args.cargo_target_dir
    archive_sha256, member_sha256 = args.archive_sha256, args.member_sha256
    verify_member(binary, member_sha256)
    if env.get("SIFT_CLI_TEST_PRIVATE_VAULT") != "1":
        raise ValueError("portable fixtures require the opted-in disposable credential-store fixture")
    if os.name != "nt" and (not env.get("DBUS_SESSION_BUS_ADDRESS")
                            or env.get("SIFT_TEST_PRIVATE_BUS") != env["DBUS_SESSION_BUS_ADDRESS"]):
        raise ValueError("Linux portable fixtures require an isolated Secret Service bus")
    if os.name == "nt":
        # A CI shell can pass down the console's ignore-Ctrl+C attribute.
        # Installing a handler in the CLI does not clear that inherited bit.
        # Restore normal delivery in this dedicated fixture process before
        # spawning Cargo, without changing the calling shell or sending a signal.
        if not ctypes.windll.kernel32.SetConsoleCtrlHandler(None, False):
            raise ctypes.WinError()

    copy_pages = run_payload_fixture(binary, env, "test-cli-copy-pages.py")
    compare_regions = run_payload_fixture(binary, env, "test-cli-compare-regions.py")
    processes = {}
    for suite, required in PROCESS_TARGETS.items():
        if suite == "process" and os.name != "nt":
            required += LINUX_PROCESS
        processes[suite] = run_archive_tests(binary, env, target_dir, suite, ["--test-threads=1"],
                                             suite, required)

    required = LOOPBACK + (WINDOWS_LOOPBACK if os.name == "nt" else LINUX_LOOPBACK)
    selectors = run_archive_tests(binary, env, target_dir, "broker",
                                  ["loopback_", "--ignored", "--test-threads=1"],
                                  "private loopbacks", required)
    if args.linux_floci_peek:
        floci_names = run_archive_tests(binary, env, target_dir, "broker",
                                        ["--exact", *FLOCI, "--ignored", "--test-threads=1"],
                                        "Linux Floci", FLOCI, floci=True)
        selectors.extend(floci_names)
        print("Linux Floci archive proof: " + json.dumps({
            "archive_sha256": archive_sha256, "member_sha256": member_sha256,
            "broker_test": FLOCI_PEEK, "broker_tests": floci_names,
        }, sort_keys=True))
    # This changes the disposable collection. Nothing else may use it afterwards.
    if os.name != "nt":
        run_broker_fixture(binary, env, target_dir, LOCKED_STORE, ignored=True)
        selectors.append(LOCKED_STORE)
    if len(set(selectors)) != len(selectors):
        raise RuntimeError("duplicate archive broker proof")
    print("Portable archive proof: " + json.dumps({
        "archive_sha256": archive_sha256, "member": binary.name, "member_sha256": member_sha256,
        "process_tests": sum(map(len, processes.values())), "process_suites": processes,
        "copy_pages": copy_pages,
        "compare_regions": compare_regions,
        "broker_tests": selectors,
        "credential_fixture": "disposable Windows account" if os.name == "nt" else "isolated Secret Service",
        "namespace_read_cancellation": "Windows Ctrl+C" if os.name == "nt" else "Linux SIGTERM",
        "dashboard_watch_cancellation": "Windows Ctrl+C" if os.name == "nt" else "Linux SIGTERM",
    }, sort_keys=True))


if __name__ == "__main__":
    main()
