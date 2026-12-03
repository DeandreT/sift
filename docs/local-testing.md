# Local testing

## Offline authentication contracts

Run `cargo test --locked -p sift-core -p sift-mgmt -p sift-backend` on Windows
or Linux with the live-test environment variables unset. No Azure account,
Azure CLI install, or saved credentials are required.

- A fake `az` checks explicit login, token retrieval, JSON parsing, refresh,
  and safe errors. A loopback HTTP service checks SAS signatures, audiences
  and expiry, Bearer rotation, and Atom success vs. HTTP 401 and 403.
- A test-only loopback AMQP peer checks the SDK's Service Bus token scope,
  claims-based security (CBS) acceptance, denial and renewal, and successful
  delivery after acceptance. A separate test checks that the production
  TCP constructor starts TLS before requesting a token.

These simulations don't validate browser sign-in, Azure-issued tokens,
Azure role assignments, real Service Bus TLS or authentication, or OS
credential stores. Use [live validation](releasing.md) for that evidence.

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
peeks messages, receives under peek-lock, dead-letters a message, receives and
completes it from the dead-letter queue, and deletes the scratch queue.
The **Floci Service Bus smoke** workflow runs the same command on Ubuntu 24.04
for pull requests that change the backend, connection code, Rust build
inputs, or fixture.

The standard offline UI tests do not need a broker. The broker smoke test
does not cover real SAS validation or Entra ID, and Floci 0.18.0 does not
implement AMQP schedule/cancel, session state, or full subscription-rule
semantics. Sift reads each Floci Atom collection in one request when using the
documented management endpoint. With an alternate prefix that does not end
in `-servicebus`, the endpoint must honor `$skip` and `$top`; Sift reports an
error if it receives a full page without any new entities. Use
[Live Service Bus validation](releasing.md) against Azure for release evidence.
