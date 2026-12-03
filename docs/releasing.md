# Releasing Sift

Two workflows separate ordinary distribution checks from access to a disposable
Azure namespace:

- **Desktop release** builds and verifies Windows and Linux archives. Manual
  runs upload preview artifacts. A matching version tag also creates or refreshes
  a draft pre-release, with write permission confined to that final job.
- **Live Service Bus validation** runs mutation-enabled integration tests on
  Windows and Linux only when manually requested with a configured namespace.
  A missing secret or unset mutation opt-in fails the job instead of silently
  reporting success from self-skipped tests.

Actions are pinned to immutable commits, checkout does not persist credentials,
and ordinary jobs have read-only repository access. This follows
[GitHub's workflow security guidance](https://docs.github.com/en/actions/reference/security/secure-use).

## Prepare and validate a preview

1. Update the user guide and [release notes](release-notes.md) for the
   candidate. The tagged file becomes the draft release description; include
   user-visible changes, platform or prerequisite changes, and migration notes.
2. Run the normal format, Clippy, test, and build checks using the pin in
   `rust-toolchain.toml` and the checked-in lockfile.
   Commit the candidate so the archive manifest identifies its source
   revision. Local archives record uncommitted changes; use a clean committed
   tree for publication.
3. Run **Desktop release** on the candidate revision. A manual run can produce
   archives for testing before you tag the release.
4. Follow [Release validation](release-validation.md) for archive verification,
   the gated Azure suite, and interactive Windows and Ubuntu checks. Record the
   candidate's evidence with the draft and rerun affected checks after fixes.

## Create the downloadable preview

Set `[workspace.package].version` in `Cargo.toml` to the intended release
version, update `Cargo.lock`, and commit. Substitute the candidate version for
`<version>`:

```sh
version='<version>'
git tag -a "v$version" -m "Sift $version preview"
git push origin "v$version"
```

The package job rejects mismatched tags, builds with `--locked`, checks the
actual executable format and architecture, and tests the extracted archive.
On success, the draft job attaches the archives and checksum sidecars to a
draft pre-release using the release notes in the tagged source. Re-running the
workflow can refresh a draft; it refuses to replace already published assets.

If a tagged candidate needs a source or workflow fix, preserve that tag and
commit history. Increment the preview patch version and create a new matching
tag for the corrected candidate.

Review the draft's notes and recorded validation, then publish that pre-release
in GitHub. Creating the workflow files locally does not create a release;
repository push rights, working GitHub authentication, and a successful hosted
run are required. A workflow-dispatch run on a branch provides artifacts without
creating a GitHub release.

## Local archive checks

Python 3.12+ is required by the packaging scripts. Build a release binary for
the current host, then package and inspect it:

```sh
version='<version>'  # Use the version in Cargo.toml.
cargo build --locked --release -p sift
python3 scripts/package-release.py --binary target/release/sift \
  --target x86_64-unknown-linux-gnu
python3 scripts/smoke-release.py \
  "target/release-artifacts/sift-$version-x86_64-unknown-linux-gnu.tar.gz" \
  --headless-only
```

On Windows use `target/release/sift.exe` and target
`x86_64-pc-windows-msvc`; the archive is a ZIP. Run without `--headless-only`
from a desktop to check the window too. A Linux CI host can use
`xvfb-run -a python3 scripts/smoke-release.py <archive>` with Xvfb,
`x11-utils`, and a software graphics driver installed.

The smoke check verifies both archive and member hashes, executes a harmless
legacy-import fixture, and checks an isolated empty configuration. It then
opens a desktop window, waits for it to remain open, and terminates the test
process. It does not connect to user namespaces or assert that a hosted keyring
is functioning. The package records the Git revision; archive bytes are
deterministic for identical inputs, but reproducible Rust builds across
toolchains are not claimed.

Build published Linux archives on the workflow's Ubuntu 22.04 runner to retain
its glibc baseline. A local build on a newer distribution can import newer
glibc symbols despite using the same Rust target name; label it as a developer
candidate and record its own runtime requirements.

The smoke script sets
[`SIFT_CONFIG_DIR`](install.md#configuration-and-credentials) explicitly
because Windows known-folder APIs do not honor `APPDATA` overrides.

## Promote to 1.0

Resolve stable blockers, complete the
[1.0 validation gates](release-validation.md#4-publish), and repeat candidate
checks on fresh `v1.0.0` archives. The tag workflow still creates a draft
pre-release; publish as stable after final review. Keep platforms outside the
support matrix until they have their own build and validation coverage.

Before 1.0, verify the configuration, namespace-export, and message-template
formats with saved fixtures and previous-preview data, and document any
migration. For stable 1.x, the compatibility policy is to keep reading
supported older formats, provide explicit migration when a schema changes, and
describe incompatible changes in release notes.
