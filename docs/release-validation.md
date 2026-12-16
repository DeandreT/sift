# Release validation

Use this procedure for each preview and stable candidate. Keep the
release-specific checklist in the qualification issue: record the version, tag,
source revision, distribution SHA-256 values, workflow links, test results, and links
to blockers and their rechecks. Record the OS version, graphics/session type,
and archive hash for each desktop run. Leave skipped or unverified checks open
and omit credentials and tokens from the evidence.

## 1. Verify the candidate archives

1. Start from a clean revision with a version and tag that match. Use the
   repository's pinned Rust toolchain and checked-in lockfile.
2. Verify the Windows and Ubuntu CI results for that revision: format, strict
   Clippy, tests, and workspace builds. The
   [Desktop release workflow](https://github.com/DeandreT/sift/actions/workflows/release.yml)
   must pass on Windows Server 2022 and Ubuntu 22.04. It verifies archive and
   member hashes, headless configuration/save, and a visible window from the
   extracted binaries.
3. Download the Windows ZIP and Linux tarball with their `.sha256` files from
   the matching draft. Follow the [Windows](install.md#windows) and
   [Linux](install.md#linux) checksum instructions. Record the hashes and check
   that `RELEASE.json` identifies the clean candidate revision, version, and
   architecture. To reproduce the automated startup checks, see
   [Local archive checks](releasing.md#local-archive-checks).

## 2. Validate against Azure Service Bus

Use an authorized **disposable Azure Service Bus namespace** with SAS rights
for management, send, and receive. Configure `SIFT_TEST_SB_CONNECTION_STRING`
in GitHub's `live-validation` environment and run
[Live Service Bus validation](https://github.com/DeandreT/sift/actions/workflows/live-validation.yml)
on the candidate revision with `allow_mutation` enabled. Require passing
Windows and Ubuntu results with no credential-skipped SAS cases. Inspect for
leftover `sift-test-*` resources after an interrupted run.

### Read-only Entra namespace check

On an approved shared namespace, run **only** the focused Entra check below.
It reads `$namespaceinfo` directly and again through the backend's namespace
connection. Keep all SAS tests, messaging and other data-plane operations,
session access, and resource creation, edits and deletion on disposable
namespaces. This exception does not cover desktop workflows or the full suite.

Use a separate shell with an authorized Azure CLI session. Set
`SIFT_TEST_ENTRA_NAMESPACE` to the approved namespace host and, if needed,
`SIFT_TEST_ENTRA_TENANT` to the intended tenant. From the repository root,
override any inherited mutation opt-in for this command (POSIX shell):

```sh
SIFT_TEST_SB_MUTATE=0 cargo test --locked -p sift-backend --test entra_live -- --exact live_entra_management_and_messaging --nocapture
```

Require one passing test and the message `read-only Entra management passed;
AMQP mutation skipped: SIFT_TEST_SB_MUTATE != 1`. Skipping AMQP is intentional.
A missing namespace can print `skipped: SIFT_TEST_ENTRA_NAMESPACE not set`
and still report success. That and zero matching tests are not evidence.

Record the exact candidate revision and result for this check only. A separate
request to the endpoint or a run from a different revision is diagnostic only.
Neither replaces the disposable namespace tests or downloaded build checks.

### Run Azure tests from a checkout

For the full suite, use a separate shell targeting only authorized disposable
namespaces. Clear any shared Entra target before enabling mutation.

From the repository root, set `SIFT_TEST_SB_CONNECTION_STRING` securely and
set `SIFT_TEST_SB_MUTATE=1`, then run:

```sh
cargo test --locked -p sift-mgmt --test live -- --test-threads=1 --nocapture
cargo test --locked -p sift-backend --tests -- --test-threads=1 --nocapture
```

These are the workflow's test suites. With the mutation flag enabled they
create and clean up uniquely named `sift-test-*` resources while exercising
entity edits, rule recovery, messaging, and session behavior. Tests may
self-skip if their required settings are absent; a skip is not evidence.

The hosted SAS job does not validate Entra. Sign in separately through Azure
CLI with access to a disposable namespace, set `SIFT_TEST_ENTRA_NAMESPACE` to
the Azure namespace host and, if needed, `SIFT_TEST_ENTRA_TENANT` to its tenant,
then run:

```sh
cargo test --locked -p sift-backend --test entra_live -- --nocapture
```

Set `SIFT_TEST_SB_MUTATE=1` to include Entra messaging in addition to read-only
management. Only real Azure results qualify broker behavior, authorization,
transport reconnects, and session ownership loss. Local emulators and the
browser demo do not satisfy these gates.

## 3. Exercise the downloaded desktop builds

Run each check on x86_64 **Windows 11** and **Ubuntu 22.04 or 24.04 desktop**.
Use the usual OS credential store; Linux needs a user D-Bus session and
Secret Service keyring. For Entra, use Azure CLI 2.54+ and the intended tenant
with Azure Service Bus data roles (Data Owner for full workflows).

- Extract and launch the portable executable without Rust installed.
- Save a SAS profile, restart, retrieve its credential, and auto-connect.
  Check unavailable or locked credential-store feedback and re-entry.
- Sign in with Entra, select the tenant, connect, disconnect, and reuse the
  profile at startup. Check token renewal and revoked or insufficient access.
- Connect over TCP and WebSockets and recover from a network interruption.
- Create, list, edit, and delete a queue, topic, subscription, and rule.
  Verify mutable and create-only fields, preservation of unedited fields,
  validation and service errors, and recovery from failed rule replacement.
- Send, peek, receive, complete, abandon, defer, retrieve deferred messages,
  and dead-letter. Schedule and cancel a message, resubmit a dead letter,
  and cancel a background operation.
- Accept named and next available sessions; receive and settle messages.
  Renew locks and confirm broker expiry or ownership loss. Verify explicit
  release and reacquisition after closing the entity view, disconnecting,
  and exiting Sift.
- Import a 1.4 MB JSON payload and inspect an equally large received body.
  Exercise paging, editing, paste, send, copy, and export; verify full bytes.
- Export and re-import namespace definitions and binary templates; compare
  properties, metadata, and exact payload bytes. Open version-1 fixtures and
  previous-preview data and verify unsupported versions are rejected without
  overwriting the files or applying namespace changes.
- Import a legacy Service Bus Explorer configuration from the File menu or
  with `sift --import-legacy <path-to-config>` (`sift.exe` on Windows). Check
  profile migration, secret persistence, repeat import, and skipped entries.

Use synthetic data and an absolute `SIFT_CONFIG_DIR` for local configuration
checks. This override does not isolate the credential store; use an isolated
user session when testing changes to it. The packaged startup check and
headless fixtures do not satisfy the interactive checks above.

## 4. Publish

For a preview, resolve release blockers and rerun affected checks. Confirm
release notes, installation instructions, support, and compatibility against
the tested candidate. Manually publish the same draft as a pre-release with
both archives and sidecars, then record its public URL.

For 1.0, gather preview-use evidence and resolve stable blockers. Qualify
previous-preview data against the current formats on the supported platforms.
Build fresh `v1.0.0` archives, repeat the candidate checks, update stable
release notes, and publish as stable only after review.
