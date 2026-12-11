# Sift CLI

`sift-cli` (`sift-cli.exe` on Windows) is Sift's console executable. This page
covers the inspection commands for saved profiles, Service Bus entities, and
messages. They use the desktop's saved profiles and credentials. Use
`capabilities` to see which commands your build provides.

```console
sift-cli --help
sift-cli --version
sift-cli capabilities --output json
sift-cli profile list --output json
sift-cli entity list --profile staging --kind queue
sift-cli entity get --profile staging --topic orders --subscription fulfillment
sift-cli message peek --profile staging --queue orders --source dead-letter --limit 10 --output jsonl
```

Help, version, and capabilities are offline. Capabilities describe the build, not
broker permissions. `profile list` reads local configuration only; it makes no
connection and does not open the credential store. None of the commands read
stdin. Set `SIFT_CONFIG_DIR` to an absolute directory to select its `config.toml`.
This changes neither the OS credential store nor the Azure CLI login.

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

## Machine output

The CLI record `schema_version` is `1`, independent of config, the binary's
version, and message-template format versions. Command names use dots:
`capabilities`, `profile.list`, `entity.list`, `entity.get`, and `message.peek`.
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
available status and runtime metadata. Unknown transfer counts stay `null`.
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
| `6` | Reserved for partial or unknown effects in a future write command |
| `130` | Cancelled (`cancelled`) |

## Local verification

`cargo test --locked -p sift-cli` exercises offline commands through real
process pipes. Set `SIFT_CLI_TEST_BINARY` to the absolute path of the extracted
`sift-cli` or `sift-cli.exe` before running tests against a package. On Windows,
specify the `.exe` extension. An invalid override fails rather than falling back
to the Cargo-built executable or resolving a different file.

The loopback broker tests are opt-in. On Linux, run them in a private Secret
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

The `loopback_` filter selects seven cases on Windows and eight on Linux; the
extra Linux case sends SIGTERM during link teardown. The standard cancellation
case sends Ctrl+C to the isolated Windows child console and waits for the CLI's
structured cancellation result. The scoped test opens the exact Listen-only
queue and checks a typed JSONL Peek with a namespace HTTP listener that must
receive zero connections. The loopback cases also verify queue list/get routes
and metadata, and inclusive Peek continuation through an empty terminal page.
They need neither Azure login nor Docker.
The optional Floci case uses a disposable local broker and seeds a scratch
queue through the shared backend.
