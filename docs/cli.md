# Sift CLI

`sift-cli` (`sift-cli.exe` on Windows) is Sift's console executable. This page
covers inspection of saved profiles, Service Bus entities and messages, and
guarded message, profile and topology writes. The CLI uses the desktop's saved profiles and
credentials. Use `capabilities` to see which commands your build provides.

```console
sift-cli --help
sift-cli --version
sift-cli capabilities --output json
sift-cli profile list --output json
sift-cli entity list --profile staging --kind queue
sift-cli entity get --profile staging --topic orders --subscription fulfillment
sift-cli entity create --profile staging --queue smoke --apply
sift-cli namespace export --profile staging --file topology.json
sift-cli message peek --profile staging --queue orders --source dead-letter --limit 10 --output jsonl
sift-cli message validate --file template.json
sift-cli message send --profile staging --queue orders --file template.json
sift-cli message send --profile staging --queue orders --file template.json --apply
sift-cli message batch --profile staging --topic orders --file templates.jsonl --apply
sift-cli message replay --profile staging --queue orders --to-queue repaired --mode move --limit 10 --apply
```

Help, version, and capabilities are offline. Capabilities describe the build, not
broker permissions. `profile list` reads local configuration only; it makes no
connection and does not open the credential store. `--file -` and
`--overrides -` and `--secret-stdin` explicitly read stdin. Set `SIFT_CONFIG_DIR` to an absolute directory to select
its `config.toml`. This changes neither the OS credential store nor the Azure
CLI login.

Remote reads require a saved profile UUID or an unambiguous, case-insensitive
name. Duplicate credential IDs and ambiguous matches fail before connecting.
SAS and service principal profiles use the saved credential in Windows
Credential Manager or an unlocked Linux Secret Service item. Entra CLI
profiles use an existing Azure CLI sign-in. The CLI does not accept secrets
as arguments, prompt for credentials, or launch sign-in or keyring unlock.
A remote read has one
deadline for profile/credential lookup, connection, and response; override the
15-second default with `--timeout-ms` (1–120000). `Ctrl+C` cancels a remote
read. Cleanup after the deadline or cancellation has a short separate grace
period.

## Profiles and topology

`profile get --profile NAME` displays local settings and `profile check`
verifies the saved connection. The result reports `management` or
`messaging_only` access and, for messaging-only profiles, the exact verified
entity. A scoped check opens a messaging link without receiving or sending
messages or connecting to namespace management. Entity and namespace
management commands require a management-capable profile.

`profile add --auth azure-cli --namespace HOST --name NAME --apply` saves
a profile for an existing Azure CLI sign-in. Use `--tenant` to select a
tenant. The namespace suffix determines the Azure cloud unless `--cloud
public|us-government|china` is specified, in which case the two must match.
For `--auth service-principal`, supply `--cloud`, a tenant UUID, a `--client-id`
UUID, and pipe the client secret through `--secret-stdin` on apply. Set an
optional Entra messaging scope with `--queue NAME`, `--topic NAME`, or
`--topic NAME --subscription NAME`.

For `--auth sas`, use `--secret-stdin --apply` with a redirected UTF-8
connection string. Its `EntityPath` sets the scope; add `--sas-entity-is-topic`
to disambiguate a bare topic path. Use `--scope-session-id` when checking
access to a named session on a scoped queue or subscription. Credentials are
never accepted as arguments or printed. `profile update` edits existing
metadata and rotates SAS or client secrets using the same pipe input. SAS
rotation must preserve the saved namespace, policy, entity and emulator
management endpoint. Use a new profile for a different identity.
`profile import-legacy --file PATH --apply`
imports the desktop's legacy XML format and reports imported, updated, and
skipped counts. To refresh a Production SAS profile, add `--confirm` with
its saved name. Split files containing multiple Production refreshes so
each has its own confirmation. On Linux, credential creation requires an already unlocked
default Secret Service collection. Updating or removing a saved credential
requires its item to be unlocked. The CLI declines any prompt required by
the service and never requests an unlock.
Management writes require the saved SAS profile and vault credential to
identify the same namespace. Re-save older profiles with no saved endpoint
before applying management changes.

`entity create/update/delete` use exact queue/topic/subscription addresses
and are management operations. Queue, topic and subscription reads include
their editable `description`; `entity update --file PATH` applies only the
fields supplied by the JSON object. It cannot change the target address.
Updates and deletes require a strong revision from the service for the
exact entity type. A changed revision is reported as a conflict; if the
service provides no strong revision, Sift refuses the write.
`namespace export` writes version 1 namespace JSON to a new file.
`namespace import --file PATH` accepts that format (including `--file -`),
creates missing entities and leaves existing entities alone unless
`--overwrite` is supplied. Overwrite uses the same revision check and refuses
changed existing rules before any writes. Unknown import fields are rejected.
An import that would create a subscription with a missing or custom `$Default` rule is
also refused before writes: the service would first create a match-all rule.
Write commands preview without contacting the broker unless `--apply`
is present. For Production use `--confirm` with the
entity name for entity writes, namespace host for namespace imports, or
existing profile name for profile edits/removal. An uncertain management
result exits `6`; check the target before retrying.

## Addressing and pages

- `entity list` accepts `--kind queue` (default), `topic`, `subscription`
  (requires `--topic`), and `rule` (requires `--topic` and `--subscription`).
- `entity get` accepts `--queue`, `--topic`, `--topic` with `--subscription`,
  or those last two with `--rule`.
- `message peek` requires `--queue` or `--topic` with `--subscription`.
  `--source` is `main` (default), `dead-letter`, or `transfer-dead-letter`.
  Transfer browsing depends on the broker; a rejected route does not fall back
  to the ordinary dead-letter queue. Peek does not lock or remove messages.
  Messaging-only profiles can peek their exact saved queue or subscription
  without namespace management access. Peek of the main source on a scoped
  session-required entity returns `unsupported`. Entity listing and inspection
  require a namespace management connection.
- Every peek requires `--limit` (1–250). `--from-sequence` is an inclusive
  starting sequence; omit it to start from the front. To advance a page, pass
  the last sequence plus one if representable, using integer arithmetic.
  Peek is a live view and fewer than `--limit` rows is valid.
- Output contains metadata, including typed application properties, by
  default. `--include-payload` returns the original data bytes as base64,
  concatenating multiple AMQP data sections in order. Peek never decompresses
  or formats bodies. The `gzipped` flag means the bytes begin with the gzip
  signature. A page with more than 16 MiB of requested body bytes fails rather
  than truncating; use a smaller limit. `body_format` reports `data`, `empty`,
  `amqp_value`, or `amqp_sequence`. Value and sequence bodies report
  `payload: null` when requested.

## Validate a message template

`message validate --file FILE` checks one version 1, 2, or 3 `sift-message`
template, up to 1 MiB. Use `--file -` for UTF-8 JSON from stdin. It requires
no profile or credentials and makes no connection. A successful item reports
the body encoding, byte count, application-property count, and TTL in
milliseconds (`null` when absent).

## Guarded message writes

`message send`, `message batch`, and `message replay` preview by default. A
preview resolves the saved profile and describes the route without reading
credentials, connecting, receiving, publishing, or settling any messages.
`--apply` starts the operation. For a Production destination supply the queue
or topic name with `--confirm-destination`. Replay also requires an independent
`--confirm-source` for a Production source. The profile selectors and entity
arguments address the operations; confirmation text never changes the route.
For a saved connection-string profile the credential must still point to
the saved namespace endpoint. Resave a connection that lacks this binding
before applying a write.
Guarded writes require a namespace connection. Entity-scoped connections
support Peek on their saved entity.

`message send` takes one template. `message batch` takes JSONL or a JSON array
of distinct templates (up to 500 records and 4 MiB total). A receipt includes
the one-based file `index`, resolved `destination`, safe `message` metadata,
and `effect`: `preview`, `confirmed`, `not_sent`, or `unknown`. `confirmed`
means the destination acknowledged publication.

For disposable local brokers, `message send` and `message batch` can take one
SAS connection string on redirected stdin with
`--emulator-connection-string-stdin`. Use a template file, not `--file -`.
The selected connection-string profile must already name the exact loopback
endpoint, and the supplied string must set `UseDevelopmentEmulator=true`.
Preview does not read stdin; apply still requires the applicable Production
confirmation. The supplied credential is used only for that process and is
never stored. Cloud profiles use saved credentials as usual.

`message replay` takes a queue or topic subscription's ordinary dead-letter
source, an explicit `--to-queue` or `--to-topic`, a `--mode copy|move`, and a
`--limit` of 1–250. The preview shows the limit, not a message count. Apply
acts on up to that many available deliveries using one owning receiver in
the process. `--destination-profile` selects another saved profile. An optional
`--overrides FILE` supplies a JSON object with `subject`, `content_type`,
`correlation_id`, `ttl_ms`, and `application_properties` as pairs of property
names and typed values. For example: `{"application_properties":[["attempt",
{"type":"int","value":3}]]}`.

Replay receipts include the original decimal `sequence_number`, publication
`effect`, `source_effect` (`untouched`, `submitted`, `confirmed`, or `unknown`),
and `destination_id` when assigned. Copy leaves the original untouched. Move
requests completion only after confirmed publication. An ordinary AMQP
disposition can be submitted without a broker acknowledgment. `unknown` or a
partial result requires reconciliation before another apply.
If the CLI cannot write a complete receipt after effects occurred or may
have occurred, it also exits `6`; check the destination before retrying.

## Machine output

The CLI record `schema_version` is `1`, independent of config, the binary's
version, and message-template format versions. `capabilities` lists the exact
machine names in `commands`. `write_commands` lists operations guarded by
`--apply`; `local_apply_commands` identifies the subset that changes local
profiles. `namespace.export` reads broker configuration and creates a new
file without replacing an existing file.
`--output json` is the default: one object containing `schema_version`,
`command`, `status`, `count`, and `items`. In JSONL, each item has
`schema_version`, `command`, `type: "item"`, and `item`; the last record always
has `type: "status"`, `status`, and `count`, with the same schema and command.
An empty successful page emits just the status line:

```json
{"schema_version":1,"command":"message.peek","type":"status","status":"ok","count":0}
```

Profile items contain `id`, `name`, `auth`, and `environment`. Entity items
contain the address (`kind` plus queue/topic/subscription/rule names) and
available status and runtime metadata. For queues and subscriptions, a missing
or unreadable `runtime.message_count`, `runtime.size_bytes` or individual
`runtime.counts` member is `null`. The same applies to topic `subscription_count`,
`scheduled_message_count` and `size_bytes` under `runtime`. A reported zero is
the string `"0"`.
Message items contain the `entity` address, `source`, and metadata such as
`sequence_number`, `enqueued_sequence_number`, `state`, and
`application_properties`. `typed_message_id` and `typed_correlation_id`
preserve AMQP identifier kinds alongside their display strings.
Sequence numbers, entity counters, and other
full-width numeric values are decimal strings where precision would otherwise
be lost. Application properties are ordered `{name, value}` entries with the
shared AMQP `{type, value}` tags (`null` has no value). `long`, `ulong`,
`timestamp`, and `double` carry decimal strings; `float` and `double` encode
IEEE 754 bits. Binary and described values use base64. This record is for
inspection and is not an input message template.

Successful commands write no diagnostics. A command failure whose arguments
were parsed has `status: "error"` and an `error` object with a stable `kind`
and a redacted `message`; stderr contains a human diagnostic. Argument parser
errors have empty stdout and report `sift-cli: invalid arguments; use --help.`
on stderr. Human help and version are exceptions to the machine stdout format.
An interrupted stream or a closed output pipe can lack the terminal record;
treat it as incomplete.

| Exit | Meaning |
| --- | --- |
| `0` | Success, including an empty result |
| `2` | Invalid arguments, profile selector, or target (`invalid_input`) |
| `3` | Missing credentials, unavailable sign-in, or denied read (`authorization`) |
| `4` | Definitive failure (`failed`, `not_found`, or `unsupported`) |
| `5` | Deadline elapsed (`timeout`) |
| `6` | Partial or unknown write effects (`partial_or_unknown`); inspect item receipts |
| `130` | Cancelled (`cancelled`) |

## Local verification

`cargo test --locked -p sift-cli` exercises offline commands through real
process pipes. Set `SIFT_CLI_TEST_BINARY` to the absolute path of the extracted
`sift-cli` or `sift-cli.exe` before running tests against a package. On Windows,
specify the `.exe` extension. An invalid override fails rather than falling back
to the Cargo-built executable or resolving a different file.

The credential-backed loopback broker tests are opt-in and use only local
endpoints and dummy credentials. On Linux, run them in a private Secret
Service session that cannot write to the desktop keyring:

```bash
sandbox=$(mktemp -d)
trap 'rm -rf -- "$sandbox"' EXIT
export XDG_DATA_HOME="$sandbox/data" XDG_CONFIG_HOME="$sandbox/config"
export XDG_RUNTIME_DIR="$sandbox/runtime" SIFT_CLI_TEST_PRIVATE_VAULT=1
mkdir -m 700 "$XDG_RUNTIME_DIR"
unset DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS
dbus-run-session -- bash -c '
  set -e
  gnome-keyring-daemon --foreground --unlock --components=secrets \
    >/dev/null 2>&1 <<< fixture-password &
  gdbus wait --session --timeout 15 org.freedesktop.secrets
  cargo test --locked -p sift-cli --test broker loopback_ -- --ignored --test-threads=1
  bash scripts/with-floci.sh cargo test --locked -p sift-cli --test broker floci_ -- --ignored
  cargo test --locked -p sift-cli --test broker headless_vault_leaves_config_and_item_when_collection_is_locked -- --ignored --exact
'
```

On Windows, use a disposable runner account with Credential Manager access and
Windows PowerShell. The test creates and deletes only its randomly identified
synthetic credential. Use the same package override and registry tests:

```powershell
$env:SIFT_CLI_TEST_BINARY = (Resolve-Path .\extracted\sift-cli.exe).Path
$env:SIFT_CLI_TEST_PRIVATE_VAULT = "1"
cargo test --locked -p sift-cli --test process
cargo test --locked -p sift-cli --test broker loopback_ -- --ignored --test-threads=1
```

The Linux loopback tests also send SIGTERM during link teardown. The standard
cancellation case sends Ctrl+C to the isolated Windows child console and waits for the CLI's
structured cancellation result. The scoped test opens the exact Listen-only
queue and checks a typed JSONL Peek with a namespace HTTP listener that must
receive zero connections. The loopback cases also verify queue list/get routes
and metadata, inclusive Peek continuation through an empty terminal page, and
guarded write effects. They need neither Azure login nor Docker.
The optional Floci tests use a disposable local broker and seed scratch queues
through the shared backend. Floci 0.18 omits strong revisions, so topology
tests check that updates and deletes leave the entities intact. The loopback
management peer supplies strong revisions and checks the conditional writes.
