# Release validation

Use this procedure for each preview and stable candidate. Keep a
release-specific checklist with the draft: record the version, tag, source
revision, distribution SHA-256 values, workflow links, test results, and links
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
   the matching draft. On Windows, compare `Get-FileHash -Algorithm SHA256
   <archive.zip>` with the sidecar. On Linux, run
   `sha256sum --check <archive.tar.gz.sha256>`. Record the distribution hashes
   and check that `RELEASE.json` identifies the clean candidate revision,
   intended version, and architecture.

To reproduce a package check, use Python 3.12+ with the archive and sidecar in
the same directory. Set `archive` to the downloaded archive path:

```sh
python3 scripts/smoke-release.py "$archive" --headless-only
LIBGL_ALWAYS_SOFTWARE=1 xvfb-run -a python3 scripts/smoke-release.py "$archive"
```

The first command verifies the archive and runs the offline configuration
check. Omit `--headless-only` on a desktop to check the window too. The second
command checks the window on headless Linux; it needs Xvfb, xauth, xwininfo, and
software graphics. Use an Ubuntu 22.04 workflow build for distribution (glibc
2.35+); newer Linux developer builds may have newer runtime requirements.

## 2. Validate against Azure Service Bus

Use an authorized **disposable Azure Service Bus namespace** with SAS rights
for management, send, and receive. Configure `SIFT_TEST_SB_CONNECTION_STRING`
in GitHub's `live-validation` environment and run
[Live Service Bus validation](https://github.com/DeandreT/sift/actions/workflows/live-validation.yml)
on the candidate revision with `allow_mutation` enabled. Require passing
Windows and Ubuntu results with no credential-skipped SAS cases. Inspect for
leftover `sift-test-*` resources after an interrupted run.

The workflow sets `SIFT_TEST_SB_MUTATE=1` and runs these commands. Running them
directly requires supplying the same test variables securely:

```sh
cargo test --locked -p sift-mgmt --test live -- --test-threads=1
cargo test --locked -p sift-backend --tests -- --test-threads=1
```

The SAS job does not validate Entra; that test requires separate Azure CLI
sign-in and namespace access. Offline tests, the simulated browser demo, and a
local Service Bus emulator can check behavior in their own environments.
Only real Azure results qualify broker behavior, authorization, transport
reconnects, and session ownership loss for release.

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
the tested candidate. Publish the draft as a pre-release with both archives
and sidecars, then record its public URL.

For 1.0, gather preview-use evidence and resolve stable blockers. Qualify
previous-preview data against the current formats on the supported platforms.
Build fresh `v1.0.0` archives, repeat the candidate checks, update stable
release notes, and publish as stable only after review.

The [v0.1.1 Desktop release run](https://github.com/DeandreT/sift/actions/runs/37082184197)
is a reference for successful packaging and draft creation. The attached
distribution archives matched their sidecars. That run covers the automated
archive and startup gates.
