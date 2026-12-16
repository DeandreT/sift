# Advanced bulk jobs

Use **File → Advanced bulk job → a connected saved profile** or `sift-cli message bulk`.
The ordinary Send and Open batch paths are separate. This is not a transaction:
preflight can block the whole job, but an accepted message cannot be recalled.

## Manifest v1

Copy [the two-destination example](examples/advanced-bulk.jsonl) and replace both
fictional profile UUIDs and environment labels with the selected saved profile.
Use UTF-8 JSONL. The first line is `{"version":1,"presets":[...]}` with 1–32
[send presets](send-presets.md), unique aliases and at most 64 KiB including newline.
Each alias binds one queue or topic. There is no profile or destination override.

The header, preset definitions, nested fields, conditions, classification rules,
cases and records require named JSON objects. Positional substitutes and duplicate
keys are invalid. The size limit applies to the original bytes, before defaults.
Each subsequent physical line is one record (maximum 2 MiB including newline):

```json
{"id":"invoice-001","alias":"orders","body":{"file":"invoice.bin"},"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}
```

- `id`: unique, 1–96 ASCII letters, digits, `.`, `-` or `_`. The first parsed
  record reserves the ID. Later duplicates are rejected. Line numbers identify
  malformed rows even when no usable ID is available.
- `body`: exactly one of `utf8`, standard padded `base64` or `file`. The hash
  above is for the three bytes `abc`; SHA-256 is optional and checks decoded bytes.
- File access is opt-in. Select a dedicated directory containing only approved
  payloads. Use direct regular files, not links, hidden files, subdirectories,
  device names or alternate streams. Use portable ASCII names without spaces.
  Never select a home or configuration directory. No shell or URL expansion.
- Optional `message_id`, `correlation_id`, `session_id`, `subject`, `content_type`
  and `properties` (pairs of name and typed value, e.g. `[["count",{"type":"int","value":3}]]`)
  form the draft. Presets govern overrides. Missing message IDs default to a
  per-row UUID. Generated timestamps are the review time, not the send time.

## Review and apply

```sh
sift-cli message bulk --profile example --manifest job.jsonl
```

Preview is offline. Inspect the selected profile, ordered groups, per-line IDs,
validation results and policy. In the desktop type each actual name, then choose
**Send reviewed job and save receipts…** and a new receipt path. The CLI requires
all names in group order, a fresh receipt path and the token from that preview:

```sh
sift-cli message bulk --profile example --manifest job.jsonl --review REVIEW_TOKEN \
  --confirm-destination orders --confirm-destination sample.events \
  --receipts new-receipts.jsonl --apply
```

Use identical options on both calls, including `--root` for file payloads.
Treat tokens as review fingerprints, not authorization secrets. They contain a
random nonce and time so generated metadata is reproducible. CLI apply repeats
preflight and compares hashes of the profile, policy, input and resolved frames.
The desktop uses its frozen copy, not edited sources. Both spool frames to an
anonymous temporary file, keep a bounded per-record index in memory, and verify
each frame before dispatch. Allow disk space for the resolved job. Reviews expire
after 30 minutes; reconnects invalidate desktop jobs. Scope, target availability,
session requirements and send links are checked during apply. Scoped profiles
use their exact authenticated path and link rather than management access.

| Option | Default | Range / behavior |
| --- | ---: | --- |
| `--max-records` | 10000 | 1–50000; overflow stops the entire review |
| `--max-bytes` | 262144 | 1–262144 decoded body bytes |
| `--in-flight-bytes` | 1048576 | 1–16777216 serialized frame bytes per wave; includes metadata and encoding |
| `--workers` | 1 | 1–8; one preserves input order, parallel sends may reorder |
| `--send-timeout-ms` | 15000 | 1–120000 per send and for publisher preparation |
| `--independent` | off | allow only valid neighbors of rejected rows |

These are application limits, not broker quotas or total process memory caps.
The global CLI timeout bounds connection setup. The journal provides incremental
progress. Cancel with Ctrl+C or **Stop queued work**. Cancellation, expiry or
connection retirement stops further waves. A lost acknowledgment or timeout
stops the job even in independent mode. No automatic retry or resume.

## Receipt recovery

Keep the JSONL journal private. Each entry identifies the selected profile UUID,
environment and review token. It contains source IDs, target names, resolved
message/correlation IDs and validation codes, not bodies, property values or
broker error text. Within a review use the last complete entry for each line.
Every row starts as `rejected` or `not_started`. A wave is durably marked
`unknown` before dispatch; confirmed acceptance appends `sent`. A crash can
leave a conservative unknown even if dispatch never began. If writing fails,
stop and reconcile the last durable evidence. Never rerun a whole manifest to
recover an ambiguous row. Check broker and consumer evidence first.
