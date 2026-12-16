# Releasing Sift

## Prepare a release

Choose the [preview or stable gates](release-validation.md#choose-the-release-gates).
Cut `release/<version>` from green `main`. Open one qualification issue for the
version and record its owner, channel, scope since the last public release and
evidence against that checklist. After the cut, accept only reviewed release
blockers on the release branch.

Open a preparation PR into the release branch. Set `[workspace.package].version`
in `Cargo.toml`, update `Cargo.lock`, and move the selected **Unreleased**
entries in the [project changelog](https://github.com/DeandreT/sift/blob/main/CHANGELOG.md)
into one `## [<version>] - YYYY-MM-DD` section. Include user-facing changes,
known limitations, and upgrade instructions where relevant. The packager
requires exactly one `## [<version>]` heading, with or without the date suffix.
Both archives contain its generated [release notes](release-notes.md), and
those same notes become the GitHub draft body. In the checkout, that guide
points to the changelog. Keep future user-facing entries under **Unreleased**.

Run Windows and Ubuntu CI, plus the Floci, packaged desktop, and browser
checks. A manual [Desktop release workflow](https://github.com/DeandreT/sift/actions/workflows/release.yml)
dispatch on the release **branch** rehearses packaging and startup; it uploads
workflow artifacts and does not create, sign, attest, or publish a GitHub
release. Only the tagged `draft-release` job requests `contents: write`,
`id-token: write`, and `attestations: write`; pull-request and branch-rehearsal
jobs remain limited to `contents: read`.

## Tag and qualify the downloads

After review and passing checks, record the approved clean commit SHA in the
qualification issue. Make one annotated tag on that exact SHA:

```sh
version='<version>'
revision='<reviewed commit SHA>'
git tag -a "v$version" "$revision" -m "Sift $version"
git push origin "v$version"
```

The tag run builds both executables with the pinned toolchain and `--locked`:
`sift.exe` (GUI subsystem) and `sift-cli.exe` (console subsystem) in the
Windows x64 ZIP, and `sift` and `sift-cli` in the Linux x64 tarball. The builds
run on Windows Server 2022 and Ubuntu 22.04. Release manifests use package
format 2 and record a SHA-256 hash for each member, including both executables.
The signed archive covers the CLI; it is not uploaded separately. After the
archive checks pass, the tagged `draft-release` job
verifies the archive manifests, derives the standalone Windows EXE and Linux
executable from them, signs all four finalized distributables keylessly with
Sigstore Cosign via GitHub Actions OIDC, verifies every newly generated
`.bundle` locally before upload, and attaches all 12 assets to the draft
release: the 4 distributables, 4 `.sha256` sidecars, and 4 `.bundle` signature
bundles. It then stages the four verified distributables into a clean directory
and records GitHub Artifact Attestations (SLSA build provenance) over them with
`actions/attest-build-provenance`.

Both provenance attestations and Cosign `.bundle` signing use GitHub Actions
OIDC (`id-token: write` and `attestations: write`) with zero private signing
keys and zero repository secrets. Cosign certificates bind each signature to
the exact workflow identity
`https://github.com/DeandreT/sift/.github/workflows/release.yml@refs/tags/<tag>`
issued by `https://token.actions.githubusercontent.com`. Windows executables
are still not Authenticode code-signed, so SmartScreen may still warn users.

Download the actual draft files. Verify the tag, version, clean source SHA,
`RELEASE.json`, the download digests, the GitHub Artifact Attestations, the
Cosign `.bundle` signatures (see
[Verify downloads](install.md#verify-downloads)), and that the notes in both
archives match the draft. Verify both executable members in each archive.
The standalone binaries must match the `sift.exe` and `sift` member digests
in the corresponding manifests. Record the digests and workflow link in the
qualification issue.

The tagged workflow reads both archive triplets (archive, `.sha256`, and
`.bundle`) back by exact draft asset ID. The **Run signed draft archive** jobs
use the resulting workflow artifact by ID, never the build artifacts. Linux
and Windows run on their native hosted platforms with read-only permissions.
Each job verifies the tag-bound GitHub attestation and Cosign signature and
checks the recorded draft asset hashes against its clean tagged checkout.
Both native smoke jobs must pass before publication. The workflow artifact is
only a handoff between jobs; it adds no public release assets.

To rerun that entry point on a native host, use the downloaded archive triplet
and its `draft-receipt.json` from the same job artifact. Verify the attestation
as above, then run the following from the checked-out tag. Use the
`x86_64-unknown-linux-gnu` tarball on Linux or the `x86_64-pc-windows-msvc` ZIP
on Windows; the same command works in Bash or Git Bash:

```sh
python scripts/smoke-release.py "$archive" --headless-only --guarded-writes --portable-fixtures \
  --signed-draft-tag "$tag" \
  --cosign-certificate-identity "https://github.com/DeandreT/sift/.github/workflows/release.yml@refs/tags/$tag"
```

On Linux, signed draft verification also requires `--linux-floci-peek` for
the disposable broker checks. Windows uses portable peers only.

Keep the per-host process receipt alongside the draft asset IDs and archive and
member digests. The pre-tag artifacts-only rehearsal and post-public anonymous
verification are separate checks.

Follow [Release validation](release-validation.md) for interactive desktops,
mutation-enabled SAS on both systems and separate live Entra checks. These are
optional only for non-latest previews. Keep the draft unpublished while any
required evidence is missing.

Retry infrastructure failures before accepting the outputs. Draft attachment
retries leave verified identical assets in place, add missing assets only after
checks, and fail on conflicting or unverifiable assets or mismatched notes.
Because Cosign keyless signing mints a fresh ephemeral Fulcio certificate and
Rekor transparency log entry on every invocation (producing different `.bundle`
bytes), retries do not compare `.bundle` assets by raw SHA-256 against a newly
signed copy: instead, preflight downloads any existing remote `.bundle` asset,
checks its size and digest against GitHub's asset metadata, and runs
`cosign verify-blob` against the exact verified local distributable bytes,
expected certificate identity, and OIDC issuer. Valid existing remote `.bundle`
assets are kept untouched without re-signing, only missing `.bundle` assets are
signed and uploaded, and any invalid, corrupted, or wrong-identity remote
`.bundle` fails before any writes.
Wait for the draft job to finish before publishing. Never move a tag or replace
an existing asset.
If a failed upload leaves a zero-byte GitHub asset in `starter` state, a
maintainer may remove only that placeholder and retry. First confirm that the
draft is unpublished, the job has stopped, and the candidate has not been
accepted for qualification. Never delete or replace an uploaded or accepted
asset. If any condition cannot be verified, stop and investigate or cut a new
version.

Once a candidate is recorded, a source fix or different distribution bytes
requires a new version and tag.

## Review an existing signed preview draft

A maintainer may apply the current approved policy on `main` to an unchanged,
unpublished preview after review. In the qualification issue, link that policy
commit separately from the tagged source, record the decision and reconcile
all evidence against the current gates. Verify the original tag, commit,
draft ID, asset IDs, bytes, signatures, provenance, notes and receipts again.
Stop if anything changed or required evidence is missing. Don't rewrite
history, rebuild or replace files to update bundled guidance. If the archives
describe older gates, identify that difference in the disclosure and link the
policy revision that governs publication. Policy review isn't publication
approval.

## Preview disclosure

After all draft jobs and retries finish, verify the raw GitHub draft body
encoded as UTF-8 equals both archives' `docs/release-notes.md` byte for byte,
including trailing newlines. Record the exact reviewed disclosure in the issue.
With explicit permission to edit the draft, append it once to the GitHub
body only, separated by two LF bytes. Use UTF-8, LF between lines and no
newline after the end marker. Replace every placeholder:

```text
<!-- preview-qualification:start -->
## Preview qualification (GitHub only, outside the signed archives)
Non-latest pre-release. Policy: <commit URL>. Evidence: <issue URL>.

- Interactive Windows 11: <result or outstanding scope and reason>
- Interactive Ubuntu desktop: <result or outstanding scope and reason>
- Live SAS (Windows and Ubuntu): <result or outstanding scope and reason per OS>
- Live Entra management and messaging: <result or outstanding scope and reason>
- Limitations and differences from bundled guidance: <details or none>

<!-- preview-qualification:end -->
```

Read back the raw body before and after publication. Require exact equality
with the packaged bytes plus the separator and recorded block, including its
line endings. Reject duplicate markers, extra text or any other difference.
Stable bodies must equal the packaged bytes alone. The draft attachment tool
requires the original body and rejects even this suffix. Don't retry against
an annotated draft or relax the check. Stop and review any discrepancy.

## Publish and forward-port

After [final review](release-validation.md#4-publish) and explicit approval,
a maintainer manually publishes the same qualified draft. For a preview keep
**Set as a pre-release** enabled and **Set as the latest release** off.
Clear the pre-release flag only on a separately qualified stable draft.
Keep reading supported older formats, provide explicit migrations for schema
changes, and document incompatible changes.

After publication, verify the public channel, downloads against the recorded
hashes and notes as described above. Forward-port release fixes
to `main` promptly; bring back the release prep and changelog history before
retiring the branch. Record the public URL and close the qualification issue.
Keep platforms outside the support matrix until they have build and validation
coverage.

For a hotfix, branch from the affected published tag, take the smallest
reviewed fix, bump the patch version, and repeat qualification. Forward-port
the fix to `main`. If a public release is bad, mark it affected in
its release notes and point users to the last compatible download, with any
config-backup or downgrade caveats. Preserve the affected tag and files.

## Local archive checks

Python 3.12+ is required by the packaging scripts. From the repository root,
build and package both release binaries for the current host:

```sh
target=x86_64-unknown-linux-gnu
build_dir=target
cargo build --locked --release -p sift -p sift-cli --target "$target" --target-dir "$build_dir"
python3 scripts/package-release.py --binary "$build_dir/$target/release/sift" \
  --cli-binary "$build_dir/$target/release/sift-cli" --target "$target"
```

The explicit `--target-dir` takes precedence over Cargo's configured directory.
Set `build_dir` to your usual build directory to reuse it. The packager writes
archives to the repository's `target/release-artifacts/` unless you pass
`--output-dir`, regardless of `build_dir`.

On Windows, build for `x86_64-pc-windows-msvc` and pass
`<build_dir>/x86_64-pc-windows-msvc/release/sift.exe` and `sift-cli.exe` from
the same directory; the packager writes a ZIP. To check a local or downloaded
archive, keep its `.sha256` file next to it. Verify the original download's
signature, provenance, and checksum before running the smoke script. For a
guarded CLI release, use the matching source checkout and run the same check
against the local archive and each release download on its native platform:

```sh
archive='path/to/sift-<version>-<target>.tar.gz'
python3 scripts/smoke-release.py "$archive" --headless-only --guarded-writes --portable-fixtures
```

Omit `--headless-only` on a desktop to check the window too. On headless
Linux use Xvfb, `xauth`, `x11-utils` (`xwininfo` and `xprop`), and a software
graphics driver:

```sh
LIBGL_ALWAYS_SOFTWARE=1 xvfb-run -a python3 scripts/smoke-release.py "$archive" --guarded-writes --portable-fixtures
```

The smoke script verifies archive and member hashes and executable headers.
It runs the extracted CLI with redirected stdin, stdout, and stderr, without
a display or TTY on Linux and through PowerShell and cmd on Windows. It checks
help, version, unknown options, JSON, and JSONL with isolated offline fixtures.
`--guarded-writes` also verifies read/write discovery and runs the checked-out
vault-free send and schedule/cancel fixtures against the verified extracted executable. It checks
that preview and denied operations make no deliveries and that confirmed apply
delivers exactly one typed message to the expected loopback destination. Its
success receipt identifies the archive and executable member by SHA-256. Use
`--cargo-target-dir` to reuse an existing build directory for the fixture.
`--portable-fixtures` uses the same member for `process`, `payload` and
`process_settings`, including offline demo discovery and saved views. A
serial loopback run covers the private profile, topology, scoped grant,
entity, Dashboard, triage, rule, paging, mixed batch and Move fixtures.
Each suite must match the host's named inventory exactly, without skipped or
duplicate passes. Update that inventory when adding or renaming a case.
On Linux it opens a headless
private Secret Service session with a disposable home and requires
`dbus-run-session`, `gdbus`, and `gnome-keyring-daemon`. On Windows opt in with
`SIFT_CLI_TEST_PRIVATE_VAULT=1` only in a disposable account with Credential
Manager and Windows PowerShell. The portable peers require no Floci on
Windows. Use this launcher so the Windows runner restores Ctrl+C delivery
before Cargo starts. Namespace reads and Dashboard watches use Ctrl+C on
Windows and SIGTERM on Linux. Rule interruption uses Ctrl+C and SIGINT,
respectively, in addition to a deadline on both hosts.
The portable fixture flag is required for both native rehearsal and signed
draft qualification; local early checks can still run only the vault-free cases.
Add `--linux-floci-peek` on Linux to provision the existing disposable Floci
fixture for known-queue Peek, topology, resend/removal and replay. Floci lacks
strong revisions; the topology peer proves successful conditional writes.
The Linux release jobs require this separate receipt. The locked-store test
runs alone and last in the CLI's disposable Secret Service session.
Omit `--guarded-writes` for older GUI-only archives or offline-only checks;
that result does not qualify guarded writes on either platform.
All supported archives run the headless desktop import with an isolated
configuration. On Linux, `--guarded-writes` requires the Secret Service tools
above even without `--portable-fixtures`: the importer and optional window
share a fresh disposable home and keyring, separate from the CLI fixtures.
The private bus starts without a display and uses a short runtime path under
`/tmp`. In window mode the smoke checks the reported version and that the
window stays open. Use a disposable account for Windows and legacy desktop
checks. No live namespace is needed.
Archive bytes are deterministic for identical inputs; Rust builds across
toolchains may differ.

Build published Linux archives on the workflow's Ubuntu 22.04 runner to retain
its glibc baseline. A local build on a newer distribution can import newer
glibc symbols despite using the same Rust target name; label it as a developer
candidate and record its own runtime requirements.

The smoke script sets
[`SIFT_CONFIG_DIR`](install.md#configuration-and-credentials) explicitly
because Windows known-folder APIs do not honor `APPDATA` overrides.
