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
`--overrides -`, `--definition -`, `--sample -` and `--secret-stdin` explicitly
read stdin. `session stdio` reads JSON Lines; broker read commands ignore
stdin. Set `SIFT_CONFIG_DIR` to an absolute directory to select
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

## Local settings and diagnostics

```console
sift-cli settings get
sift-cli settings set --peek-batch 200 --theme system --dark-theme dracula
sift-cli settings set --peek-batch 200 --theme system --dark-theme dracula --apply
sift-cli settings export --file preferences.json --apply
sift-cli settings import --file preferences.json --apply
sift-cli settings export --theme light --file light-theme.json --apply
sift-cli settings import --theme --file light-theme.json --apply
sift-cli settings reset
sift-cli diagnostics --output jsonl
sift-cli diagnostics --file support.txt
```

`settings get` reads Settings and Appearance preferences. `set`, `import`
and `reset` preview the before and after values until you pass `--apply`.
Settings documents contain UI and retry preferences plus custom themes, not
profiles or triage views. Import adds or replaces custom themes by ID. Reset
retains the custom theme library. Import reads stdin only with `--file -`.

`settings export` previews the document. A Light or Dark slot uses the desktop
theme format. Creating a new JSON file requires both `--file` and `--apply`;
it never overwrites an existing file or changes preferences. All four guarded
settings operations appear in `write_commands` and `local_apply_commands`.

`diagnostics` returns the bounded support report in `report`. An explicit
`--file` also creates a new text file with those exact bytes, without `--apply`.
The report contains the version, platform and typed observations for this
invocation. It can report a configuration-read error without including the
original contents. These commands do not start the desktop, authenticate,
connect to a broker or open the credential store.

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
By default, write commands preview without contacting the broker.
For Production use `--confirm` with the
entity name for entity writes, namespace host for namespace imports, or
existing profile name for profile edits/removal. An uncertain management
result exits `6`; check the target before retrying.

Use `namespace import --file PATH --review` for a read-only destination
lookup with per-entity decisions and settings. It uses the selected saved
profile and cannot be combined with `--apply`. Without `--review` or
`--apply`, the preview still makes no broker requests.
`--apply` reviews the current destination before writing. Results include
each entity's address and outcome. An incomplete apply puts those rows in
`error.import_rows`; review again before retrying an unconfirmed change.
If a new subscription's exported rules omit `$Default` or specify a
different filter or action, import blocks the create: Service Bus would
generate a match-all `$Default`. Create a forwarding destination first
when the import would otherwise write its source before that destination.

## Offline demo

`sift-cli demo` reads the browser demo’s seeded topology and synthetic traffic
without a profile, configuration file, credential store or broker connection.
Each invocation starts fresh. `--events N` applies the first 0–250 events;
use the same N for each page. `--events 0` (the default) restores the seed.

```console
sift-cli demo entity list --kind subscription --topic order-events
sift-cli demo entity get --queue payload-lab
sift-cli demo --events 12 message peek --queue orders --from-sequence 1000 --limit 10 --output jsonl
```

`demo.entity.list`, `demo.entity.get` and `demo.message.peek` use the same
item schemas as their remote reads. Peek is non-consuming on main, dead-letter
and transfer dead-letter sources. Use `--include-payload` for sample bytes.

The sandbox does not offer management, live links, saved views, triage filters
or payload tools. Remote reads still require a profile.

### Run a local workflow

```console
sift-cli demo stdio --queue orders --source dead-letter --lifetime-ms 30000
```

Wait for the `demo.stdio` status. Then use the `session stdio` JSONL request
format below, one request at a time. This process owns a single writable source
and a fresh copy of the browser's seed. You can inspect any seeded queue or
subscription in that same copy by sending `demo.message.peek`. Pass a page
`limit` (1–250), and optionally `from_sequence` as a decimal string and
`include_payload: true`. Omit `entity` to use the pinned source. An explicit
entity defaults to `main`; `source` can also be `dead-letter` or
`transfer-dead-letter`.

```jsonl
{"schema_version":1,"request_id":1,"command":"demo.message.peek","args":{"limit":2}}
{"schema_version":1,"request_id":2,"command":"message.receive","args":{"limit":2,"approval":{"apply":true}}}
{"schema_version":1,"request_id":3,"command":"message.replay","args":{"handles":["returned-handle"],"mode":"move","destination":{"queue":"payment-capture"},"approval":{"apply":true}}}
{"schema_version":1,"request_id":4,"command":"demo.message.peek","args":{"entity":{"kind":"queue","queue":"payment-capture"},"from_sequence":"1000","limit":2}}
```

Replay uses held deliveries from the ordinary dead-letter source. It previews
by default. Copy preserves the original handle; Move consumes it. Topic replay
evaluates the demo's subscription rules against the patched message. The
process can replay at most 250 deliveries, and transfer dead letters are
browse-only. Use the existing receive, renew, and settle requests for ordinary
locks, or start on `--queue session-work` for `session.accept`, session
deliveries, and opaque state read, set, or clear.

Effects and handles are local to this process. Mutation receipts use
`simulated`, never a broker confirmation. Release, EOF, Close, cancellation, or
the fixed lifetime (at most 300 seconds) ends the process and discards the
changes. Lease and delivery expiry also invalidate handles. A new invocation
starts from the seed plus its requested events. The demo does not use a saved
profile or model broker authorization, network errors, or uncertain writes.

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
- Every peek requires `--limit` (1–250) or a bounded saved `--view`. `--from-sequence` is an inclusive
  starting sequence; omit it to start from the front. For an unfiltered,
  unsorted Peek, advance using the last sequence plus one if representable,
  using integer arithmetic. A sorted or filtered result can hide the loaded
  page boundary. Use a plain Peek without a view to determine it.
  Peek is a live view and fewer than `--limit` rows is valid.
- Output contains metadata, including typed application properties, by
  default. `--include-payload` returns the original data bytes as base64,
  concatenating multiple AMQP data sections in order. Payload output preserves wire bytes even when body search decodes a prefix. The `gzipped` flag means the bytes begin with the gzip
  signature. A page with more than 16 MiB of requested body bytes fails rather
  than truncating; use a smaller limit. `body_format` reports `data`, `empty`,
  `amqp_value`, or `amqp_sequence`. Value and sequence bodies report
  `payload: null` when requested.

## Dashboard snapshots

`namespace summary` runs a single count read by default. It lists queues and
subscriptions through the selected profile, with the same count and capacity
data used by Dashboard. Use `--filter`, `--environment`, `--dlq-only`, and
`--sort`/`--descending` to select and order loaded rows. Totals are for shown
rows. Subscriptions have no separate storage quota; unavailable quota is `null`.
An omitted size, quota or count is `null`, not `"0"`. Dashboard totals use
active, dead-letter and scheduled counts, not the separate `message_count`.
A missing component makes its column sum and the combined total `null`;
other visible columns still sum normally. `--dlq-only` requires a reported
positive count. Unknown counts sort last in either direction.

To read one exact address without enumeration, use `--queue` or `--topic`
with `--subscription` on a namespace profile. Messaging-only profiles
cannot load Dashboard counts, even for their saved entity. A summary or
watch returns an authorization error without emitting a count sample.
Use `message peek` separately to inspect messages on the exact saved entity.

Each sample identifies the selected profile and scope, its local observation
time, and whether all requested collections were read. An incomplete sample
reports the unavailable collections and the age of the last complete sample
if known. `incomplete_row_count` counts loaded rows missing a Dashboard
count or size **before** filters. Those rows prevent `complete: true` even
when hidden. With no visible rows, incomplete samples have `null` sums;
a successful empty read has zero sums and `loaded_count: 0`. Keep complete
watch items by `sampled_at`; `last_complete_sample_at` identifies the most
recent one. Trends count reported observations only. A missing current
value has no delta. If both root lists fail, the watch ends with an error
status without emitting another sample.

```console
sift-cli namespace summary --profile staging --queue orders --watch 3 \
  --interval-ms 5000 --timeout-ms 30000 --output jsonl
```

Watch emits each sample as it finishes with active and dead-letter trend
statistics for the observed rows. It accepts 2–24 samples with an interval of
1–60 seconds; the overall deadline still applies. `Ctrl+C` cancels both
requests and the wait between samples. The final JSONL status reports how
many samples were emitted, including if a later sample failed or was cancelled.

## Saved table layouts

`view list` and `view apply` only read local settings. The **verb** `apply`
shows a layout by name or UUID without changing it. No view command opens
the credential store or connects to a broker.

`view save`, `view update`, `view rename` and `view remove` preview their
before and after values by default. Add the **flag** `--apply` to persist
the edit on the chosen profile. A preview does not reserve a new view ID.
Updates preserve settings you omit. A removal shows the old layout and
`after: null`. The receipt reports `effect: preview` or `effect: confirmed`.

```console
sift-cli view save --profile staging --name alerts --limit 50 --sort subject
sift-cli view save --profile staging --name alerts --limit 50 --sort subject --apply
sift-cli view update --profile staging --view alerts --limit 20 --apply
sift-cli view rename --profile staging --view alerts --name urgent --apply
sift-cli view list --profile staging
sift-cli view apply --profile staging --view urgent
sift-cli view remove --profile staging --view urgent
sift-cli view remove --profile staging --view urgent --apply
```

Capabilities list these four edits under both `write_commands` and
`local_apply_commands`. Creating a requested export file is separate from
editing a saved layout.

To reset an existing layout in place, preview the update below, then repeat
with `--apply`. The view ID, filter text, body search and row limit stay intact.

```console
sift-cli view update --profile staging --view alerts --clear-sort --search-all-columns --default-columns
```

`--clear-sort` restores loaded order and cannot be combined with a sort
column or direction. `--search-all-columns` clears `--search-column` and
searches hidden columns too. Visibility is independent: choose one of
`--default-columns`, `--show-all-columns` (including opt-in columns), or
`--columns` with an explicit list. Omit a setting to keep its current value.

## Triage and export

```console
sift-cli view save --profile staging --name alerts --limit 50 \
  --filter 'prop:tenant=acme' --sort subject --descending --columns message-id,subject --apply
sift-cli message peek --profile staging --queue orders --view alerts --select 91 --select 95
sift-cli message export --profile staging --queue orders --view alerts \
  --select 91 --select 95 --scope selected --format jsonl --out selected.jsonl
```

`message peek --view` applies settings
to this page; explicit filter, column, sort and limit options can override them.
Filters and sorts operate on loaded rows only. Body search uses a bounded
decoded prefix; AMQP value/sequence bodies do not expose searchable data bytes.

`message export` writes a new file using the same exporter and limits as Sift
desktop. `loaded` uses the loaded order, `filtered` uses matching rows in
table order, and `selected` uses exactly the selected sequences in loaded order.
Selected rows may be hidden by a filter. Missing or ambiguous selected
sequences fail the command. Exports never replace an existing file.

Use JSONL for replayable message templates with original data bytes and typed
application properties. The command rejects a selected AMQP value/sequence or
non-string identifier it cannot preserve in that template format. CSV is a
display export, using the desktop export's spreadsheet guards and columns;
it is not replay input. The export file format is separate from `--output`,
which controls the CLI's status and receipt records.

## Find and trace messages

Use a private UTF-8 JSON file for one exact ID, for example
`{"type":"string","value":"dispatch-42"}`. The other supported types are
`ulong` (unsigned JSON integer), `uuid` (UUID string) and `binary` (base64).
No blank IDs, substring matching, case folding or type conversion. The file
limit is 32 KiB. String and binary values are limited to 4096 bytes.

```sh
sift-cli namespace find --id-file id.json \
  --source main:00000000-0000-4000-8000-000000000001@sample.servicebus.windows.net/queue/intake \
  --source dlq:00000000-0000-4000-8000-000000000002@another.servicebus.windows.net/sub/events/audit

sift-cli namespace trace --id-file correlation.json \
  --source main:00000000-0000-4000-8000-000000000001@sample.servicebus.windows.net/queue/intake \
  --source main:00000000-0000-4000-8000-000000000001@sample.servicebus.windows.net/sub/events/store \
  --source dlq:00000000-0000-4000-8000-000000000002@another.servicebus.windows.net/sub/events/audit \
  --per-source 250 --limit 600 --output jsonl --scan
```

Without `--scan` both commands preview offline. Repeat `--source` up to 64
times in priority order. Use saved namespace profiles, not messaging-only
profiles. Name subscriptions, never a topic alone. `main:` is the main Peek
source (which may include scheduled or deferred rows), `dlq:` is the ordinary
dead-letter queue. `find` defaults to message ID. Add `--correlation` to
search correlation ID in source order. `trace` only matches correlation ID.

`hits[].source` indexes `report.sources` from zero. Traces sort by enqueue
time, then source index and numeric sequence. Missing times come last.
`elapsed_ms` and `source_change` compare adjacent observations. A zero delta
can be a tie. Repeated message IDs stay separate. These are not inferred
routes, dead-letter times or a complete delivery history.

To inspect a match, repeat the scan with `--inspect 0:17` for source zero,
sequence 17. This explicitly reveals private headers on stdout. A separate
one-row Peek on the pinned connection must confirm the sequence, identifiers,
enqueue time, selected metadata and data digest from this scan. A missing,
changed or unobserved hit fails rather than returning a neighbor. For a trace,
put the inspected `inspection.detail.correlation` object in a private file
and pass it to `namespace trace`. Never substitute the message ID. Search
results otherwise omit ID values and all bodies. Treat topology as private.

Defaults: `--per-source 100`, `--limit 500` (5000 maximum each),
`--source-bytes 8388608`, `--max-bytes 33554432` (512 MiB maximum each),
`--source-ms 5000`, `--timeout-ms 15000` (120000 maximum each). Byte budgets
measure inspected original data, not network traffic. Inspection uses its own
one-row allowance under the same byte ceilings and remaining CLI deadline.
JSONL streams progress. Ctrl+C cancels. Incomplete scans exit nonzero and
keep observed hits and per-source coverage. Check `stop` even for zero hits:
only an empty page or the sequence end confirms the current end was reached.
Non-data bodies and messages over 32 MiB stop that source.

## Save and reopen investigations

On desktop, select sources and enter your criteria in Find, Trace or Investigate
dead letters. Expand **Save investigation…**, enter a non-sensitive name and
choose **Save as new file…**. Use **View → Open saved investigation…** to review
it. Connect or refresh Dashboard separately if needed, then choose **Refresh
local bindings** and **Review sources and criteria**. Check the pinned order,
filters and budgets before starting a new read-only scan. To make a variant,
change the criteria and save under a new name. Manage files in your file manager.

The CLI reads and writes the same version 1 JSON files. For example:

```sh
sift-cli namespace trace --source main:00000000-0000-4000-8000-000000000001@sample.servicebus.windows.net/queue/input --id-file id.json --name Audit --save-as audit.json
sift-cli namespace reopen --file audit.json
sift-cli namespace reopen --file audit.json --id-file id.json --scan
```

`namespace find` and `namespace investigate` accept the same save flags.
`--save-as` creates a new file instead of scanning. Use a private directory:
profile names, UUIDs, hosts, environments, entity paths, subqueues, query mode,
ID type, limits and picker layout (`--selected-only`) are visible. No credentials,
results, message bodies or locks are included. By default supply the omitted
ID again with `--id-file` or the grouping key with `--property`. Opt in with
`--include-values` only if storing these values and any `--source-filter` in
plaintext is appropriate. That filter changes the desktop picker, not the scan.
`--show-values` reveals saved criteria in preview output. Never use secrets in
names or criteria. Use only trusted regular files up to 256 KiB.

Reopen is offline by default and cannot verify entity existence. Missing or
changed profiles, hosts, environments and scopes block reuse. Review changes
and create a new definition rather than editing bindings. The CLI requires
namespace access. `--scan` rechecks bindings and uses the shorter of the saved
time budget and the CLI timeout. Check coverage for unavailable entities.

## Investigate dead letters

`namespace investigate` previews exact targets offline. Repeat `--source` for
up to 64 distinct profile/entity pairs. Entity names are compared without
regard to case within each profile. Use a saved profile UUID and the bare
Service Bus host, followed by `/queue/NAME` or `/sub/TOPIC/SUBSCRIPTION`.
Review the preview, then repeat with `--scan` to start. Only the ordinary
`$DeadLetterQueue` is inspected. Each source uses a dedicated zero-prefetch
Peek reader. A changed connection stops that source rather than following a
replacement. No session acceptance, receive, settlement or replay is involved.

```sh
sift-cli namespace investigate \
  --source 00000000-0000-4000-8000-000000000001@sample.servicebus.windows.net/queue/orders \
  --source 00000000-0000-4000-8000-000000000002@another.servicebus.windows.net/sub/events/audit \
  --per-source 50 --limit 80 --property category --output jsonl
```

- Use namespace profiles with saved matching endpoints. The CLI skips
  messaging-only profiles as unavailable because connecting can acquire a
  session. The desktop can use already-connected scoped queues and subscriptions
  from **View → Investigate dead letters…**. It lists loaded sources across
  connections, including zero or unknown counts, independently of dashboard
  filters. Reopen after a refresh or reconnect. Opening it never starts a scan.
- Sources run one at a time. Defaults are 100 rows and 8 MiB per source,
  500 rows and 32 MiB overall. `--per-source` and `--limit` accept 1–5000;
  `--source-bytes` and `--max-bytes` accept 1–536870912. Bytes count original
  data bodies of inspected messages, not network traffic. The SDK fetches a
  page before its size is known. Pages are at most 16 records; a data body
  over 32 MiB or an AMQP value/sequence with unknown size stops that source.
  The report retains metadata only. `--source-ms` defaults to 5000 and
  `--timeout-ms` to 15000 overall (both 1–120000). Desktop defaults are 10 s
  per source and 60 s overall. Cancel with Ctrl+C or **Cancel scan**.
- JSONL emits progress by zero-based target index followed by a consolidated
  summary and terminal status. Counts from management or the dashboard are
  observations, not a promise of coverage. `null` means unknown. `empty` means
  the first Peek returned no rows; `complete` means the current end was reached
  after inspecting messages. Neither is a point-in-time snapshot. A limit,
  cancellation or interrupted read is `incomplete`; inaccessible sources are
  `unavailable` and skipped targets `not_started`. Check each stop reason.
  Successful sources survive other failures. Partial scans exit nonzero.
  An interrupted progress stream also exits nonzero, even after the last
  source completed. Sift attempts the requested file first; `progress_stop`
  records the notification failure separately from source coverage.
- Groups are local to each source, by reason and optionally the exact typed
  application property. Missing reasons are separate. Times are oldest/newest
  **Enqueued**, not dead-letter times; unknown times are omitted from ranges.
  Stdout shows group numbers and counts; `--include-labels` reveals reason and
  property samples. `--out NEW_FILE.json` explicitly saves detailed groups,
  sequences, times and bounded descriptions, including partial results. Labels
  and descriptions are limited to 200 characters plus a truncation marker.
  Treat them as sensitive. Choose a private folder; existing files are refused.
  No bodies, message IDs, connection strings or arbitrary property maps are
  included. In the desktop, expand a group to inspect those rows in place.

## Archive messages

```sh
sift-cli message archive --profile sample --queue events --source dead-letter \
  --from-sequence 123 --limit 2000 --max-bytes 67108864 --timeout-ms 120000 \
  --format pairs --out capture --output jsonl
```

Use a new directory inside a private folder. Message contents and metadata
can be sensitive. Use `--topic` and `--subscription` together instead of
`--queue` for subscriptions. `--source` accepts `main` (default), `dead-letter`
and `transfer-dead-letter`. Omit `--from-sequence` to start at the front.
The CLI requires a namespace profile because connecting a messaging-only
profile can acquire a session during verification. The desktop can also
archive from an already connected messaging-only view.

Archive uses Peek, never receive or settlement. It continues past short pages
until an empty page, the maximum sequence, a limit, cancellation or an error.
An empty page means no more rows were available at that read. The broker can
change during capture; this isn't a point-in-time backup. Loaded desktop
scopes use the current rows in sequence order, including hidden selections
for **Selected**. Keep that view open and its rows unchanged. Explicit paging
ignores filters, selection and the interactive Peek position.

Each run requires a count (1 to 100,000) and limits original body bytes
(default 64 MiB, maximum 4 GiB). Metadata, base64 and file overhead need
additional space. `--timeout-ms` includes connection setup (default 15 seconds,
maximum 120 seconds). The desktop supports up to one hour. Ctrl+C or **Cancel
archive** stops the capture. An in-flight filesystem operation can finish
before cancellation or the deadline takes effect. The result distinguishes
count and byte limits from end of data. `--output jsonl` streams checkpoint
progress; `--output json` returns the final report. Check `stop` even when
exit status is zero. Timeouts, cancellations and errors return nonzero.

- `source.json` identifies the profile, fully qualified namespace host, entity,
  subqueue, scope, start and format. The host comes from the live connection,
  not the display name. Resume requires the same verified Service Bus host,
  including its cloud suffix. `checkpoint-*.json` lists committed segments with
  their sequences, cumulative counts and next cursor. Each segment directory
  has a generated ID and holds at most 16 messages and 32 MiB of body data.
- `--format pairs` (default) stores `<sequence>.bin` alongside `<sequence>.json`.
  `--format jsonl` stores `messages.jsonl` per segment with `body_base64`.
  Both preserve the original concatenated data sections, including gzip and
  zero-length bodies. SHA-256 covers the original bytes. AMQP value/sequence
  previews and bodies larger than 32 MiB stop capture instead of substituting
  display text. Records include typed application properties, broker fields,
  nanosecond timestamps as decimal strings, typed identifiers and dead-letter
  details.
  Archive files are for inspection, not batch send templates.
- Each run writes a new `manifest-*.json` with the stop reason and progress
  when the destination is writable. After an interruption, repeat the command
  with `--resume` and the same source, format, start and directory. New limits
  apply to additional rows. Loaded scopes must have the same sequence set.
  Resume continues after the last committed sequence. Only directories named
  by checkpoints count as saved. Interrupted, uncommitted directories are
  left intact for inspection. Keep the folder private and unmodified; resume
  streams every committed file and verifies its length, SHA-256 proof, segment,
  sequence and byte totals before reading the next page. This detects damage,
  not deliberate replacement of both evidence and checkpoints. Verification
  counts toward the deadline, so allow more time for large archives.

## Validate a message template

`message validate --file FILE` checks one version 1, 2, or 3 `sift-message`
template, up to 1 MiB. Use `--file -` for UTF-8 JSON from stdin. It requires
no profile or credentials and makes no connection. A successful item reports
the body encoding, byte count, application-property count, and TTL in
milliseconds (`null` when absent).

`message validate --batch --file FILE` runs the same local preflight as the
Send batch dialog for JSONL or a JSON array. A single bad record blocks the
whole file; CSV is display only. Successful items add the one-based source
location (`line` or `array_item`). Use `--include-message` only when you want
message contents on stdout: it adds a replayable `template` for each valid
message, or one `diagnostic` with the location and reason for a blocked file.
The terminal status is still an error for a blocked batch. Preview and write
receipts never include these opt-in records.

## Subscription rules

`rule list` takes `--profile`, `--topic`, and `--subscription`. `rule show`
also takes `--rule`. The existing `entity list --kind rule` and
`entity get --rule` addresses return the same rule records. They include
the saved filter, typed Correlation fields, and the SQL action if present.

A definition file contains `filter` and an optional `action`, in the same
format as those fields in a saved rule record. For example:

```json
{
  "filter": {
    "Correlation": {
      "correlation_id": "order-1001",
      "properties": [["schemaVersion", "3"]],
      "property_types": {"schemaVersion": "int"}
    }
  }
}
```

`rule preview --definition definition.json --sample template.json` evaluates
the filter against metadata from a Sift message template. Use a template
exported from the desktop inspector or compose one with an empty body. Preview
does not load a profile, contact a broker, or run the rule action. Its result
has `matches`, an explanation, and whether an action was ignored. A non-match
is a successful evaluation. Unsupported broker syntax is reported as an error.
Definition input is limited to 128 KiB and sample input to 4 MiB before the
local evaluator applies its own metadata and expression limits.

`rule create` and `rule edit` take the full `rule show` address and
`--definition`. Editing rechecks the captured rule before deleting it and
refuses a changed or missing original. Replacement is not atomic. If creation
fails, the backend attempts rollback and reports restoration only after a
fresh read matches the original typed filter and action. If verification fails,
exit `6` means to read the current rule before retrying.
`rule delete` takes only the address. All three require `--apply`
and, on a Production profile, `--confirm-target` with the rule name. A timeout
or cancellation after dispatch can leave the outcome uncertain; read the saved
rule before retrying. Rule management requires namespace management access.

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
Messaging-only profiles can write only to their exact saved queue, topic, or
subscription, with the corresponding broker grant. Re-save a legacy scoped
SAS credential before applying writes. Send, batch, schedule, and cancellation
use the exact queue or topic; receive-and-delete and purge use the exact queue
or subscription. A scoped queue supports resend to itself. A scoped
subscription cannot publish to its parent topic.

`message send` takes one template. `message batch` takes JSONL or a JSON array
of distinct templates (up to 500 records and 4 MiB total). A receipt includes
the one-based file `index`, resolved `destination`, safe `message` metadata,
and `effect`: `preview`, `confirmed`, `not_sent`, or `unknown`. `confirmed`
means the destination acknowledged publication.

`message bulk` is a separate guarded command for [advanced bulk jobs](advanced-bulk.md).
Preview `sift-cli message bulk --profile staging --manifest job.jsonl` offline.
Check the groups, row errors and expiry. To apply, repeat the same options with
`--apply --review TOKEN --receipts NEW_FILE` and one `--confirm-destination NAME`
per group in review order, even outside production. Use `--root` only for a
dedicated payload folder. `--independent` permits valid neighbors of rejected
records; `--workers` above one permits reordering. Apply output identifies the
review; journal entries identify the profile UUID and environment. Cancellation
before effects exits 130. Partial or uncertain delivery exits 6. Reconcile the
journal before sending again; never retry an unknown delivery automatically.

For disposable local brokers, `message send`, `message batch`, `message schedule`,
and `message cancel-scheduled` can take one SAS connection string on redirected
stdin with `--emulator-connection-string-stdin`. For commands that take a
template, use a file rather than `--file -`.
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

Additional stateless writes use the same preview and `--apply` policy:

- `message schedule --file FILE --at RFC3339` schedules one template for a
  future UTC instant. A confirmed receipt returns the broker's decimal
  `sequence_number`; `message cancel-scheduled --sequence N` addresses that
  sequence on the same queue or topic. Keep the receipt for reconciliation.
- `message resend --sequence N` peeks one exact row on a queue or subscription
  and sends a fresh copy to its queue or parent topic, or to an explicit
  `--to-queue`/`--to-topic` on the same profile. The original is untouched.
  A missing exact sequence, unsupported body, or rejected publish does not
  send another row. The copy gets a fresh message ID.
- `message receive --mode receive-and-delete --limit N` and
  `message purge --limit N` complete up to 250 available messages from the
  specified queue/subscription's `main` or `dead-letter` source. The CLI checks
  the output budget before completing anything. `receive` returns row
  metadata and supports explicit `--include-payload`; `purge` returns
  sequence and settlement receipts only. A submitted ordinary disposition
  does not prove removal; verify it independently. The CLI does not repeat
  any uncertain disposition.
- `message replay --sequence N` (repeatable) or `--reason TEXT` selects
  from the bounded PeekLock scan. When any explicit sequence is missing, no
  selected message is published. `--drain` is Move-only and stops at the
  limit, an empty source, or a failed/uncertain delivery. Explicit replay
  requires namespace connections at both endpoints. `message resubmit-all`
  uses that bounded drain with the source's default destination.
  A scoped queue can resubmit from its ordinary dead-letter queue only to
  that same queue. A namespace-connected subscription default publishes to
  the parent topic and may fan out.

Supply the exact Production source confirmation for removal and both
confirmations for replay or resubmit-all. Resend requires destination
confirmation; it only peeks the source. Transfer dead-letter remains read-only.

## Local payload inspection

`payload inspect`, `payload find`, `payload diff`, and `payload export` read
local inputs without loading a profile, opening the credential store, or
connecting to a broker. Use `-` as the input path for stdin. None of these
commands accepts `--apply`; export creates the requested file directly:

```console
sift-cli payload inspect response.xml --language xml
sift-cli payload inspect message.sift-message.json --input-format template --view tree --json-path '$.order["line.items"][0]'
sift-cli payload find body.json.gz --view text timeout
sift-cli payload diff before.json after.json
sift-cli payload export item.json --input-format capture --destination original.bin
sift-cli payload export item.json --input-format capture --kind template --destination message.sift-message.json
```

To find a field beyond the first page, open **Layers & nodes** in the desktop
message viewer. It starts from the original Data bytes even when Text already
shows a decoded preview. Select **Decode Base64** or **Inflate gzip** once per
wrapper. Each step shows the detected type and size. Select any earlier step
to discard the later ones. Enter a JSON key or XML local name, choose **Locate**,
then browse the matches and **Jump to text**. Hex works on each layer. Closing
the window discards the inspection. Save, Copy and resend outside the window
keep their existing sources.

```console
sift-cli payload inspect response.xml --node line --context
sift-cli payload inspect wrapped.txt --layers base64,gzip --node orderId
sift-cli payload inspect wrapped.txt --layers base64,gzip --page 43
sift-cli payload inspect wrapped.txt --layers original --view hex
```

`--node` searches the selected unformatted layer (default: original) for an
exact, case-sensitive name of 1 to 256 UTF-8 bytes. It returns up to 64 paths,
1-based pages and zero-based byte offsets at JSON values or XML opening tags.
`capped` means more matches exist. XML paths count all element siblings from 1,
ignoring prefixes. JSON indexes start at 0. Only `--context` adds nearby text
(up to 96 bytes before and 256 from the location). Treat paths and output as
private. Without `--node`, `--layers` returns a raw text or Hex page. Neither
option uses automatic formatting, Tree or `--language`.

Both interfaces limit this inspection to 4 MiB per layer including the original,
three decode steps, single-member gzip, UTF-8 structure, 32 levels, 100,000
nodes and 1,024 bytes per path. XML start tags are limited to 4 KiB and DTDs
are rejected. Type detection is a hint. Failed scans return no partial matches;
use the prior layer or the regular Text and Hex views for larger inputs.

- Inputs default to body bytes; choose `--input-format template` for Sift
  message files (versions 1–3), or `capture` for a schema-1 Peek JSON envelope
  containing exactly one item or an extracted JSONL item line. Capture needs
  the original bytes from `--include-payload`. It accepts concatenated AMQP
  Data sections as returned by Peek. AMQP Value and Sequence captures have
  no original Data bytes to recover.
- Text uses Sift’s automatic decoding and formatting. Use `--language plain`
  for unformatted readable source, or `json`/`xml` to request bounded
  formatting. Raw follows the desktop’s small, uncompressed JSON/XML view.
  Hex displays original bytes, including compressed bytes. Body pages
  are 1-based; byte ranges are zero-based and end-exclusive.
- Tree accepts concrete JSONPaths generated by the desktop, including quoted
  keys and array indexes. It uses the desktop JSON size, depth and node limits.
  Find searches all Text/Raw pages, or each rendered Hex page or Tree label.
  It matches a case-sensitive literal and reports up to 4,096 matches. Hex
  offsets are local to the rendered page and Tree offsets to the node label.
- Compare accepts separate `--before-format` and `--after-format` values and
  at most one stdin input. It compares up to 64 MiB of readable text per body,
  independently of Peek’s page budget. Local bodies and templates allow up to
  65 MiB of stored gzip bytes for framing while decoded text remains capped at
  64 MiB. Capture limits are unchanged. Results distinguish
  `identical`, `changed`, `partial` and `unavailable`. Identical refers to the
  compared representation. A partial preview shows only bounded UTF-8 context
  at the first differing byte, numbered from 1. Typed properties are compared
  separately where both inputs provide them.
- Export writes to a new file. `--kind body` preserves the complete original
  bytes regardless of display or Compare limits. `--kind template` writes
  the existing portable format and preserves supported fields and application
  property types. It uses the display strings for message and correlation IDs,
  as the desktop template format does. Broker-assigned metadata remains in the
  original capture. Successful exports return only a receipt on stdout.

## Machine output

The CLI record `schema_version` is `1`, independent of config, the binary's
version, and message-template format versions. `capabilities` lists the exact
machine names in `commands`. `write_commands` lists operations guarded by
`--apply`; `local_apply_commands` identifies the subset that changes local
profiles, saved table layouts or settings, including `settings.export` file
creation. `namespace.export`, `message.export`, `payload.export` and
`diagnostics --file` create requested files separately from guarded writes.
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
| `4` | Definitive failure (`failed`, `not_found`, `conflict`, `unsupported`, or `rule_replacement_restored`) |
| `5` | Deadline elapsed (`timeout`) |
| `6` | Partial or unknown write effects (`partial_or_unknown` or `rule_restoration_failed`); inspect item receipts |
| `130` | Cancelled (`cancelled`) |

## PeekLock and local sessions

Use `message receive-and-settle` when the complete decision is known before
receiving. It acquires at most 32 deliveries and settles them before exiting
the same process:

```console
sift-cli message receive-and-settle --profile staging --queue orders --limit 5 --disposition complete --apply
```

`complete`, `abandon`, `defer`, and `dead-letter` are available. Dead-lettering
requires both `--reason` and `--description`. Transfer dead letters remain
browse-only. In Production, add `--confirm-source` with the resolved entity
name. Add `--include-payload` only when body bytes are needed. The one-shot
result never exports a delivery handle.

Use `session stdio` to inspect received deliveries before deciding. It pins one
profile and source for the process lifetime and always uses JSONL output:

```console
sift-cli session stdio --profile staging --queue orders --lifetime-ms 120000
```

Both lock commands require the exact saved queue or subscription for a
scoped profile and a verified receive link. Send-only access is insufficient.
Explicitly routed replay requires namespace access at both ends. Discovery
lists requests separately in `stdio_commands`; `approval.apply` belongs to the
individual request, even when the command name also exists at the top level.

Wait for the `session.stdio` status, then send one complete request line and
wait for its status before sending another. Use increasing positive
`request_id` values. Each item and status echoes the request ID. A request may
contain at most 64 KiB. The session keeps at most 32 delivery handles plus one
broker session lease. `--timeout-ms` bounds each operation separately; the
overall lifetime is fixed when the process starts (maximum 300 seconds).

```jsonl
{"schema_version":1,"request_id":1,"command":"message.receive","args":{"limit":1,"approval":{"apply":true}}}
{"schema_version":1,"request_id":2,"command":"message.renew","args":{"handles":["returned-handle"],"approval":{"apply":true}}}
{"schema_version":1,"request_id":3,"command":"message.settle","args":{"handles":["returned-handle"],"disposition":"complete","approval":{"apply":true}}}
{"schema_version":1,"request_id":4,"command":"session.close"}
```

Replace `returned-handle` with the opaque handle returned by receive. A
handle works only on its owning connection. Broker tokens are never accepted
or exported. To request body bytes, set `include_payload: true` on receive.
For each Production operation include a fresh `confirm_source` alongside
`apply` in `approval`. The confirmation is never a routing key.

`message.receive_deferred` takes `sequence_numbers`, a bounded array of distinct
decimal strings, instead of `limit`. It receives deferred deliveries from the
same pinned source, returning local handles for renewal and settlement.

On a normal dead-letter source, stdio `message.replay` takes existing
`handles`, `mode` (`copy` or `move`), and `destination` (`{"queue":"orders"}` or
`{"topic":"events"}`). An optional `destination_profile` selects another saved
profile; `patch` accepts the same typed overrides as stateless replay. It
previews by default. To apply in Production, supply `approval` with
`apply: true` and `confirm_source`, plus `confirm_destination` when the
destination is Production. Replay receipts distinguish publication from the
source effect. A Copy leaves a verified source handle available; a Move
whose completion was submitted consumes it and reports an unconfirmed
source effect. An explicit destination profile must still match the saved
profile when stdio started. If it was edited, start a new stdio session and
confirm the new route. Replay checks the owning receiver with a read-only
broker request before publishing; it never receives a replacement for a
selected handle.

**Correct a held body.** Use stdio on the ordinary DLQ, not a stateless scan.
Explicitly receive with `include_payload: true` and the usual approval. Keep
stdin and stdout private. For example, if only the second of three records
needs replay, use only its returned handle in both places below:

```json
{"schema_version":1,"request_id":2,"command":"message.replay","args":{"handles":["returned-handle"],"mode":"copy","destination":{"queue":"repaired"},"corrections":[{"handle":"returned-handle","body_utf8":"{\"attempt\":2}"}],"patch":{"application_properties":[["attempt",{"type":"int","value":2}]]}}}
```

Review `correction.rows` locally, including the original and outgoing bytes,
typed metadata, sequence numbers and route. An explicit `correlation_id` override
is a string, even if its text matches the original numeric ID. Omit it to keep
the original type. Correction requires one AMQP Data section, not a multipart
or absent body. A topic can reach zero or many
subscriptions. A fresh ID can bypass duplicate detection. Every listed handle
will replay; omitted bodies stay byte-for-byte unchanged, while `patch` applies
to all listed handles. Select at most 16 messages of up to 64 KiB each. Only
original UTF-8 data is editable; binary or gzip bodies can be kept unchanged.
The entire stdio request must still fit the 64 KiB input line limit.

To apply, repeat the same args with a new request ID, adding `review_id` from
`correction.review_id` and `"approval":{"apply":true}` plus both applicable
Production confirmations. A new replay preview or apply consumes the previous
review. If a lock or route changes, review again. Copy preserves originals;
Move requests completion only after a confirmed send. Never automatically retry
an uncertain result. Neither preview nor apply receives additional messages.

For a session-enabled entity on `main`, use `session.accept` with `limit`,
`approval` and an optional `session_id`; omit the ID to accept the next
available session. The first item describes the lease; the remaining items
are peeked messages with no delivery handles. Use the returned
`session_handle` in `session.receive`, `session.receive_deferred`,
`session.renew`, `session.settle`, or `session.release`. `session.settle`
also takes a single delivery `handle` and `disposition`. Renew the session to
extend the deadlines of its live deliveries. `session.release` ends the
stdio connection; `released_locally` does not claim a broker acknowledgment.

`session.state_read` distinguishes missing state from present state, including
present zero-byte state. Set `include_payload: true` to export the opaque bytes
as base64. `session.state_set` takes `data_base64`; `session.state_clear` removes
state. Both take `session_handle` and preview by default. To apply, include
`approval` with `apply: true`. Production also requires `confirm_source` in
`approval` and the exact session ID in `confirm_session`. After an unconfirmed
write, read the state again before applying another change.

EOF, cancellation, the end of the session lifetime, and link/lease loss
invalidate the affected handles. They cannot be reconstructed in a new
process. `abandon` releases a delivery to the broker. `submitted` means the
SDK queued an AMQP disposition; only a confirmed result is `confirmed`.
Partial or unknown results retain the known per-delivery outcomes and are
never automatically retried. A timed-out or interrupted in-flight mutation
can be unknown even when the CLI has already closed the connection.

## Local verification

`cargo nextest run --locked -p sift-cli` exercises offline commands through real
process pipes. Set `SIFT_CLI_TEST_BINARY` to the absolute path of the extracted
`sift-cli` or `sift-cli.exe` before running tests against a package. On Windows,
specify the `.exe` extension. An invalid override fails rather than falling back
to the Cargo-built executable or resolving a different file.

Use `--test process rule_` for offline preview and preflight coverage. In the
isolated credential fixture, `--test broker -- rule_peer:: --ignored --test-threads=1`
checks typed reads and writes, scope and Production refusal, rollback readback,
stale edits, and deadline and cancellation after DELETE (SIGINT on Linux,
private-console Ctrl+C on Windows).

The schedule/cancel fixture runs on local HTTP and AMQP peers without a
credential store or emulator:

```text
cargo test --locked -p sift-cli --test broker -- --exact stateless::stateless_loopback_schedules_and_cancels_without_vault
```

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

The loopback cases require no Azure login or Docker. The Floci case uses a
disposable local broker and seeds a scratch queue through the shared backend.

For package qualification, point `SIFT_CLI_TEST_BINARY` at the verified,
extracted binary. On Linux, use the isolated credential store and disposable
Floci endpoint to run the full lock-session suite, including `SIGTERM`:

```console
cargo test --locked -p sift-cli --test broker lock_session:: -- --ignored --test-threads=1
```

On Windows, use the isolated credential store and the loopback fixtures; the
Linux Floci runner is not required. The first selector includes the
private-console Ctrl+C test, which waits for a held delivery before cancelling.

```console
cargo test --locked -p sift-cli --test broker lock_session::lock_session_peer::loopback_ -- --ignored --test-threads=1
cargo test --locked -p sift-cli --test broker lock_session::loopback_stdio_bounds_idle_lifetime_and_rejects_incomplete_input -- --ignored --exact --test-threads=1
```

Check that all selected cases execute against the extracted archive member.
