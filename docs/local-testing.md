# Local testing

## Rust workspace

With [cargo-nextest](https://nexte.st/docs/installation/) installed and live
test variables unset, run `cargo nt` (`cargo nextest run --locked --workspace`).
Run `cargo test --locked --workspace --doc` separately for doctests.

CI uses nextest 0.9.151 to distribute tests round-robin across all binaries
on each host. Reproduce either half with `cargo nt --profile ci --partition
slice:1/2` or `cargo nt --profile ci --partition slice:2/2`. New tests join
automatically. Keep live and private-vault runs on their dedicated fixtures;
nextest test groups serialize access only within a single invocation.

### Compiler cache and benchmarks

For repeated native builds, set `RUSTC_WRAPPER=sccache` if you have
[sccache](https://github.com/mozilla/sccache) installed and no wrapper
configured. Check reuse with `sccache --show-stats`. Keep the pinned nightly
and the repository's target flags; setting `RUSTFLAGS` can replace them.

Run the Criterion message import benchmarks separately from the test suite:

```sh
cargo bench --locked -p sift-benchmarks --bench message_batch
```

The benchmark compares JSON Lines and JSON arrays at small and near-limit
batch sizes. It validates the mixed text, binary and typed property fixture
before timing parsing. For a before/after comparison, append
`-- --save-baseline before` on the first revision and `-- --baseline before`
on the second, using the same machine, build settings and benchmark data.

## Offline authentication contracts

Run `cargo nextest run --locked -p sift-core -p sift-mgmt -p sift-backend` on Windows
or Linux with the live-test environment variables unset. No Azure account,
Azure CLI install, or saved credentials are required.

- A fake `az` checks explicit login, active-cloud validation, token retrieval,
  refresh, and safe errors. Loopback HTTP checks the service principal token
  request and rejects a bad secret or redirect. It also covers SAS signatures,
  audiences and expiry, Bearer rotation, and Atom success vs. HTTP 401 and 403.
- A test-only loopback AMQP peer checks the SDK's Service Bus token scope,
  claims-based security (CBS) acceptance, denial and renewal, and successful
  delivery after acceptance. It also checks scoped SAS queue, topic, and
  subscription links, including send-only and receive-only access without a
  namespace lookup. A separate test checks that the production TCP constructor
  starts TLS before requesting a token.

These simulations don't validate browser sign-in, Azure-issued tokens,
Azure role assignments, real Service Bus TLS or authentication, or OS
credential stores. See [Release validation](release-validation.md) for those
checks.

## Subscription filters

Use **Add rule…** on a subscription or **Edit…** on an existing rule.
Correlation rules match all configured fields, preserving the types of
application properties. To test a draft, open **Dry run filter**, compose
properties there or first use **Pin for rule dry-run** in the message inspector,
then select **Run filter**. The preview reads only sample metadata and has no
effect on the rule, message, or broker.

The local SQL subset includes string, Boolean, Int64 and Double literals,
comparisons, `EXISTS`, `IS [NOT] NULL`, `IN`, `LIKE`, and Boolean predicates.
Application property names default to `user` scope. In the `sys` scope use
broker names such as `sys.Label` for Subject; broker-assigned fields are
outside the preview. The browser simulation uses this same evaluator for
topic sends and delivers one copy per matching subscription for rules without
actions. Unsupported rules and SQL actions are skipped with a notice.
If the batch routing limit is reached, the browser demo rejects the send
without delivering a partial batch.
Authoring on desktop can still save broker-supported expressions and types
that the local evaluator doesn't implement; test those against Azure for
broker behavior.

## Local Service Bus testing

For a Floci AZ broker with the default Service Bus ports, paste this connection
string into a Sift connection-string profile and choose **AMQP over TCP**:

```text
Endpoint=sb://127.0.0.1:5673;SharedAccessKeyName=RootManageSharedAccessKey;SharedAccessKey=devkey;UseDevelopmentEmulator=true;ManagementEndpoint=http://127.0.0.1:4577/devstoreaccount1-servicebus/
```

Use the ports published by your fixture. `Endpoint` is the broker address;
`ManagementEndpoint` is Floci's Atom/XML HTTP base, including the account
prefix. The emulator settings accept only loopback addresses. Use a dummy key:
Floci does not validate Service Bus keys in development mode. In
[Floci AZ](https://github.com/floci-io/floci-az/blob/0.18.0/docs/services/service-bus.md),
set `FLOCI_AZ_SERVICES_SERVICE_BUS_MOCKED=false` to enable messaging and
`FLOCI_AZ_SERVICES_SERVICE_BUS_START_ON_BOOT=true` to start the default broker
before connecting. With the default `mocked=true`, only management is available.

### Run the broker smoke test

From the repo root, run `bash scripts/test-floci.sh`. It needs the project's
Rust toolchain, Bash, curl, GNU `timeout`, and a local Linux Docker engine that
allows a privileged Docker-in-Docker container. Docker may download
`docker:29.8.1-dind` if absent; the inner engine downloads `floci/floci-az:0.18.0`
and `apache/artemis:2.57.0`. The inner engine isolates Floci's sidecars from
other Docker workloads. The script binds only to loopback on temporary ports
and removes the fixture and its private storage on exit.

The test drives Sift's real backend: it creates a scratch queue, sends and
peeks messages from the front and from a known sequence, receives under
PeekLock, renews a lock, and dead-letters a message with a custom reason and
description. It receives and completes that message from the regular
dead-letter queue and verifies selected replay and batch dead-lettering.
The **Floci Service Bus smoke** workflow runs the same command on Ubuntu 24.04
for pull requests that change the backend, connection code, Rust build
inputs, or fixture.

The standard offline UI tests do not need a broker. The broker smoke test
does not cover real SAS validation or Entra ID, and Floci 0.18.0 does not
implement AMQP schedule/cancel, session state, or full subscription-rule
semantics. The pinned Rust SDK can reject a Floci 0.18.0 deferred retrieval
response with a decode error; the offline AMQP fixture covers settlement of
a retrieved delivery. Sift reads each Floci Atom collection in one request
when using the documented management endpoint. With an alternate prefix that does not end
in `-servicebus`, the endpoint must honor `$skip` and `$top`; Sift reports an
error if it receives a full page without any new entities. Use
[Live Service Bus validation](release-validation.md#2-validate-against-azure-service-bus)
for live evidence. It's required for stable releases. For non-latest previews,
[disclose outstanding checks](release-validation.md#4-publish).

Floci 0.18.0 rejects transfer-dead-letter peeks. Its peeked deferred rows do not
carry a deferred state annotation, but lookup by sequence still works. The
Floci fixture does not qualify deferred retrieval through a held session:
the Rust SDK did not get a usable session-lock deadline from this broker.

The Sessions view can display peeked messages when state is unavailable.
State edits require a current lease and a successful state read. The
loopback AMQP test distinguishes null, zero-length binary, and non-empty
binary on the wire and checks delayed replies. This fixture does not qualify
live Azure.

### Verify explicit dead-letter replay

The standard Floci smoke includes a routed replay using two independently
connected Sift profiles on one Floci 0.18.0 / Artemis 2.57.0 broker. It checks
same-connection Copy, cross-connection Move, bulk Move, source and destination
counts, original locks, topic delivery to two subscriptions, and typed
properties read back through AMQP. It proves delivery to the chosen entity on
a shared broker, but cannot detect destination traffic sent through the wrong
connection to that same broker.

Run `bash scripts/test-floci-routing.sh` for the separate-broker check. It
starts two independent Floci/Artemis instances and creates the same-named
destination queue on both. The destination instance must receive the replays
and the source instance's same-named queue must remain empty. This establishes
broker separation and routing with synthetic loopback connections. Neither
Floci run establishes real Azure authentication/authorization, namespace
isolation in Azure, or Azure subscription-rule behavior. The in-memory demo
routes replayed messages to matching simulated subscriptions using the local
filter evaluator; a message may match none. Injected publish and completion
failures exercise receipt ordering and no-retry behavior independently of
Floci; they do not characterize which failure responses Azure sends.

## Packaged desktop workflow

On x86-64 Linux, build and package the revision as a normal desktop release,
then pass the archive path printed by the packager to the test. Keep the
matching SHA-256 sidecar next to the archive:

```sh
target=x86_64-unknown-linux-gnu
build_dir=target
cargo build --locked --release -p sift -p sift-cli --target "$target" --target-dir "$build_dir" -j 2
python3 scripts/package-release.py --binary "$build_dir/$target/release/sift" \
  --cli-binary "$build_dir/$target/release/sift-cli" --target "$target"
bash scripts/test-packaged-desktop.sh 'target/release-artifacts/sift-<version>-x86_64-unknown-linux-gnu.tar.gz'
```

Replace `<version>` with the packaged version. See
[Local archive checks](releasing.md#local-archive-checks) for setting a custom
build or archive directory.
In addition to the release build dependencies and Docker fixture above, the
test needs Python 3.12+ with PyGObject and AT-SPI introspection bindings, AT-SPI,
Xvfb (`xvfb-run` and `xauth`), `xdotool`, `dbus-run-session`, `gdbus`, GNOME Keyring, and
software graphics support. Use your distro's Python with its GI bindings.
The AT-SPI bus launcher must expose `ScreenReaderEnabled` for this version
of AccessKit. Ubuntu 24.04's AT-SPI 2.52 works. If your distro has removed
that property, point `SIFT_ATSPI_LAUNCHER` at an unpacked compatible
`at-spi-bus-launcher` binary instead of replacing the host installation.

The test opens the extracted executable on a private X11 display and D-Bus
session with fresh config and a throwaway Secret Service keyring. Native
accessibility roles and names locate controls for real X11 input. It enters a
dummy profile, connects and browses queues, creates a unique queue, sends a
message and observes a duplicate-queue conflict without losing the message.
It exits and reconnects with the saved credentials, then peeks and views the
payload, receives under a lock, selects that message and completes it.
Read-only Floci management requests independently check Artemis's counts
before send, after send, after the conflict, while locked, and after settlement.
The test tears down the private session, files, broker and sidecars on exit.
For a screenshot of the synthetic queue after reconnect, set
`SIFT_DESKTOP_SCREENSHOT` to a new PNG path outside the repo. This optional
mode needs ImageMagick's `import` and retains the screenshot only on success.

**Packaged desktop workflow / Linux desktop against Floci** runs on PRs on
Ubuntu 24.04. Windows keeps the standard format, lint, unit/integration and
build gates. The Windows PR job also writes, reads in a fresh process, and
deletes a synthetic credential in the disposable runner's Credential Manager.
The Windows release job verifies the archive, headless import and native
window startup. Neither is packaged Windows messaging workflow coverage.
This workflow does not exercise Azure SAS validation or Entra ID.
