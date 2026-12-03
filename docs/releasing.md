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

Update the [user guide](install.md) and [release notes](release-notes.md).
The tagged notes become the draft description; include user-visible changes,
prerequisites, and migration notes. Use a clean commit, the pin in
`rust-toolchain.toml`, and the checked-in lockfile for format, Clippy, test,
and build checks. A manual **Desktop release** run can produce test archives
before tagging; it does not create a GitHub release.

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

Follow [Release validation](release-validation.md) on the tagged candidate:
verify both archives, run the gated Azure suite, and complete the interactive
Windows and Ubuntu checks. Record the evidence with the draft and rerun
affected checks after any fixes. Publish only when the preview gates pass.

## Local archive checks

Python 3.12+ is required by the packaging scripts. From the repository root,
build and package a release binary for the current host:

```sh
target=x86_64-unknown-linux-gnu
build_dir=target
cargo build --locked --release -p sift --target "$target" --target-dir "$build_dir"
python3 scripts/package-release.py --binary "$build_dir/$target/release/sift" \
  --target "$target"
```

The explicit `--target-dir` takes precedence over Cargo's configured directory.
Set `build_dir` to your usual build directory to reuse it. The packager writes
archives to the repository's `target/release-artifacts/` unless you pass
`--output-dir`, regardless of `build_dir`.

On Windows, build for `x86_64-pc-windows-msvc` and pass
`<build_dir>/x86_64-pc-windows-msvc/release/sift.exe` to the packager; it writes a
ZIP. To check a local or downloaded archive, keep its `.sha256` file next to
it. Replace the example path with your archive path:

```sh
archive='path/to/sift-<version>-<target>.tar.gz'
python3 scripts/smoke-release.py "$archive" --headless-only
```

Omit `--headless-only` on a desktop to check the window too. On headless
Linux use Xvfb, `xauth`, `x11-utils` (`xwininfo` and `xprop`), and a software
graphics driver:

```sh
LIBGL_ALWAYS_SOFTWARE=1 xvfb-run -a python3 scripts/smoke-release.py "$archive"
```

The smoke script verifies archive and member hashes and checks that an
isolated configuration can be written by the legacy-import fixture. In window
mode it also confirms the window stays open and then stops the test process.
It does not use credentials or connect to a namespace. Archive bytes are
deterministic for identical inputs; Rust builds across toolchains may differ.

Build published Linux archives on the workflow's Ubuntu 22.04 runner to retain
its glibc baseline. A local build on a newer distribution can import newer
glibc symbols despite using the same Rust target name; label it as a developer
candidate and record its own runtime requirements.

The smoke script sets
[`SIFT_CONFIG_DIR`](install.md#configuration-and-credentials) explicitly
because Windows known-folder APIs do not honor `APPDATA` overrides.

## Promote to 1.0

Complete the [1.0 validation gates](release-validation.md#4-publish), including
configuration, namespace-export, and message-template checks with saved
fixtures and previous-preview data. The tag workflow still creates a draft
pre-release. Keep platforms outside the support matrix until they have build
and validation coverage.

For stable 1.x, keep reading supported older formats, provide explicit
migration when a schema changes, and describe incompatible changes in release
notes.
