# Contributing to Sift

Start with the task that went wrong or could be easier. Tell us whether
you used the desktop app, CLI or browser demo, and give a small synthetic
example. Search existing issues first. Use `Fixes #N` for a PR that resolves
the issue or `Part of #N` for one piece. Keep unrelated cleanup separate.

## Try the affected path

Follow [Build from source](README.md#build-from-source) for Windows or
Linux prerequisites. Run Cargo from the checkout so rustup selects
[nightly-2026-12-03](rust-toolchain.toml). Keep the [workspace compiler
flags](.cargo/config.toml) in place.

- Desktop: `cargo run --locked -p sift` starts the native app.
- CLI: `cargo build --locked -p sift-cli` builds the console executable.
  With that binary on your path, try `sift-cli demo entity get --queue payload-lab`.
  The [offline demo](docs/cli.md#offline-demo) uses synthetic data and resets
  on each invocation.

Use [local testing](docs/local-testing.md) to choose a fixture. Leave live
test variables unset for offline checks. Keep private vault tests isolated.
Follow the [Azure test rules](README.md#development) for any authorized live
work. A demo or emulator can show how Sift handles a response, but can't
establish what Azure accepted.

## Check the change

The [development checklist](README.md#development) covers formatting, Clippy,
tests and the locked workspace build. `cargo nt` runs the workspace through
nextest. Run doctests separately with `cargo test --locked --workspace --doc`.
Keep CI on GitHub-hosted runners. For documentation, check paths, examples
and links against the current source.

## Open a pull request

Explain what the user saw, what changes and why. Mention any nearby behavior
you left alone. Follow the change through the [affected crates](docs/architecture.md).
For example, if a saved investigation changes, can the desktop and CLI still
open an older file? If a write changes, what gets sent, what comes back and
what happens when the outcome is uncertain?

Keep the summary short. Say where you ran each claimed path, how you set it
up and what you observed. Link longer evidence. Note known problems and
untested targets. Check advisory findings against the current change;
maintainers decide how to resolve them.

For visible changes, attach current before-and-after screenshots directly
to the PR. Capture desktop changes in the running native app. Record
interactions such as keyboard navigation. For performance claims, compare
the same workload, machine and build settings [before and after](docs/local-testing.md#compiler-cache-and-benchmarks).
Use synthetic profiles and messages. Keep credentials, private endpoints
and real message contents out of the diff, discussion and attachments.
