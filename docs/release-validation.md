# Release validation

## Choose the release gates

A **preview** must be a GitHub pre-release and must not be marked latest.
Use the **stable** gates for every other release, including hotfixes outside
that preview channel. A version number or draft flag alone doesn't qualify a
release. Never promote a published preview in place. Qualify a new stable
version, tag and draft separately and get explicit approval for that release.

| Evidence | Non-latest preview | Stable |
| --- | --- | --- |
| All automated checks, rehearsal and signed draft verification (1) | Required | Required |
| Live mutation-enabled SAS on Windows and Ubuntu (2) | Optional | Required |
| Separate live Entra management and messaging (2) | Optional | Required |
| Interactive downloaded builds on both supported desktops (3) | Optional | Required |
| Notes, disclosure, blocker review and publication approval (4) | Required | Required |

Keep one [qualification issue](https://github.com/DeandreT/sift/issues/new?template=release-qualification.md)
per version. Record the channel, approved policy commit on `main`, exact
candidate identity, hashes, workflow links, results and blocker rechecks.
For each desktop run include OS version, graphics/session type and archive
hash. Omit credentials and tokens. Keep incomplete checks unchecked. Record
what ran and what remains outstanding, including partial or skipped cases.
Known material failures block both channels, even in optional checks.
Neither automated desktop tests nor mocks, Floci or read-only checks count
as full interactive or live evidence. The same safety rules apply whenever
these checks run, even for a preview.

## 1. Verify the candidate archives

1. Start from a clean revision with a version and tag that match. Use the
   repository's pinned Rust toolchain and checked-in lockfile.
2. Verify the Windows and Ubuntu CI results for that revision: format, strict
   Clippy, all test shards, doctests and workspace builds. Require the PR-only
   Windows credential and packaged checks, automated packaged desktop against
   Floci, broker smoke, browser and all other applicable project checks.
   Keep normal pre-merge checks. For supplemental source checks only, accept
   a passing PR run on a different commit only after recording its tested
   SHA (including any synthetic merge), reviewed head and candidate SHA and
   verifying all three have the same full Git tree ID. Link the runs and
   record that ID. A missing trigger isn't a pass. Tree equality cannot
   replace candidate-SHA CI, rehearsal, tag or actual download evidence.
3. Require the release-branch rehearsal on the exact candidate SHA and tagged
   [Desktop release workflow](https://github.com/DeandreT/sift/actions/workflows/release.yml)
   to pass on Windows Server 2022 and Ubuntu 22.04. Check packaging, draft
   retry safety, archive and member hashes, headless configuration/save,
   visible window startup and guarded CLI and portable fixtures.
4. [Verify the actual tagged draft](releasing.md#tag-and-qualify-the-downloads),
   including all 12 assets, signatures, attestations and exact notes. Confirm
   `RELEASE.json` identifies the clean revision, version and architecture.
   Require both native signed draft jobs. Match draft asset IDs and digests
   to the same run's receipts and verify archive and executable hashes in
   the process results, including Linux Floci. Rehearsal or rebuilt files
   cannot substitute for those downloads.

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

Resolve blockers, rerun affected checks and review release notes, installation,
support and compatibility against the tested candidate. Check every required
result against the issue before requesting explicit maintainer approval.

- **Preview:** Record the results and outstanding desktop, SAS and Entra work
  in both the issue and the [GitHub disclosure](releasing.md#preview-disclosure).
  Mark anything not run as outstanding, never passed. Verify both channel flags.
- **Stable:** Require section 1, the full mutation-enabled SAS and separate
  Entra suites in section 2 without skips, and every section 3 check on both
  interactive desktops. The shared read-only diagnostic isn't a substitute.
  For 1.0 also gather preview-use evidence, resolve stable blockers and
  qualify previous-preview data against current formats on supported platforms.
  Build fresh `v1.0.0` archives with stable notes and repeat qualification.

[Manually publish and verify](releasing.md#publish-and-forward-port) only the
approved draft and channel. Record the public URL and preserve the evidence.
