# Sift changelog

Add user-facing changes under **Unreleased**. When preparing a candidate, move
its entries under `## [<version>] - YYYY-MM-DD`. The packager uses the exact
workspace version and does not include Unreleased entries.

## [Unreleased]

## [0.15.0] - 2026-12-28

### Find and inspect messages

- Search selected queues and topic subscriptions by exact message or
  correlation ID with read-only Peek on desktop or in the CLI. Trace matches
  by enqueue time, check where the scan stopped and recheck a matching
  sequence before inspecting its headers.
- Investigate dead letters across selected queues and subscriptions from the
  Dashboard or CLI. Compare reasons, inspect coverage and export a JSON report.
- Save a named search, correlation trace or dead-letter investigation and reopen
  it on desktop or in the CLI. Review sources offline, re-enter private values
  by default and start a fresh scan when ready.
- Open Layers & nodes or use `payload inspect --node` to find JSON keys and
  XML elements across pages. Step through Base64 and gzip layers without
  changing the original bytes.
- Archive original message bodies and metadata from the desktop or CLI. Save
  loaded rows or peek across pages, then resume from the last saved sequence.

### Review messages before replaying or sending

- Correct individual UTF-8 dead-letter bodies in **Replay checked to…** or
  stdio `message.replay`. Review original and outgoing messages before Copy
  or Move, with the same endpoint confirmations and per-delivery receipts.
- Apply a local send preset, review its named destination and generated or
  extracted properties, or preview it offline with `sift-cli message preset`.
- Review and send an advanced JSONL job across queues and topics on one
  profile from the desktop or `sift-cli message bulk`, with per-row receipts.

### Connections and recovery

- Sort connected namespaces by name, or right-click a connection to move it
  up or down. Sift remembers the order across reconnects and restarts.
- See more saved profiles at once. The Entra ID dialog now distinguishes
  reusing an Azure CLI session from starting a new browser sign-in.
- Peek and receive failures now show a short explanation with expandable
  technical details. Missing Listen access includes permission guidance.
- Check the live namespace, environment and source above the message grid,
  including detached windows. Filtering shows visible and loaded tree counts.
- Right-click a message or press Shift+F10 to copy its correlation ID or
  filter loaded rows by that exact ID without changing saved views.
- See when the last peek succeeded and which range it read. Re-peeking keeps
  visible inspection, not action selections. Retry an eligible failed peek
  with its original parameters while previous results stay visible.
- If Receive and Delete fails, some messages may already have been removed.
  Check the queue before receiving again. Fetch controls stay disabled until
  you acknowledge the warning. Acknowledging it does not retry the operation.

### Preview downloads and upgrades

- Upgrading from v0.13.0? Close Sift and back up `config.toml` before replacing
  the portable folder. Keep the old executable and matching backup together
  for rollback. Restoring them won't undo broker changes.
- The Windows x64 ZIP and Linux x64 tarball include the desktop app and CLI.
  Standalone downloads are desktop-only. Windows binaries aren't
  Authenticode-signed, so SmartScreen may warn. See [installation and
  verification](https://github.com/DeandreT/sift/blob/v0.15.0/docs/install.md)
  and the [CLI guide](https://github.com/DeandreT/sift/blob/v0.15.0/docs/cli.md).

## [0.13.0] - 2026-12-13

### Find and compare messages

- See which loaded branches were searched, narrow entity results to the
  current connection and check the destination before opening it.
- Ctrl-click (Cmd-click on Mac) to toggle individual rows or Shift-click to
  select a range. Right-click or press Shift+F10 to copy sequence numbers,
  export rows or check eligible locks **For action**. Selecting rows alone
  does not check locks. **Review rows** includes hidden selections.
- Compare shows the connection, entity, subqueue and sequence number on
  each side. Replace the pin in one click. Use Previous and Next to move
  between groups of body changes and typed property changes. You can still
  compare properties when message bodies are unavailable.

### Appearance and browser demo

- Appearance distinguishes the host theme, live preview and saved preset.
  In System mode, Save keeps the edited preset and returns to the host
  theme. Cancel or Escape discards the preview.
- In the browser, **Enter demo** focuses Pause or Resume. Escape closes
  an open menu or dialog first, then returns focus to **Enter demo**.
  **Skip demo** takes you to Workspace notes.

### Downloads and access

- The Windows x64 ZIP and Linux x64 tarball include **both the desktop app
  and CLI**. Standalone downloads are desktop-only.
- Messaging-only writes require the exact saved entity and corresponding
  broker grant. Explicitly routed replay requires namespace access at both
  ends. See the [v0.13.0 CLI guide](https://github.com/DeandreT/sift/blob/v0.13.0/docs/cli.md).
- All four downloads have SHA-256 sidecars, GitHub provenance and Cosign
  bundles. Windows binaries are not Authenticode-signed, so SmartScreen
  may warn. See [installation and verification](https://github.com/DeandreT/sift/blob/v0.13.0/docs/install.md).

## [0.12.0] - 2026-12-13

### Review changes before applying them

- Dashboard shows which entities contribute to a count and how fresh the
  data is. Missing counts are distinct from confirmed zeros.
- Saved connections explain credential storage and access. Preview the
  redacted text before copying diagnostics.
- Review a namespace import against its destination and inspect the result
  for each entity. For a read-only check, run
  `sift-cli namespace import --profile NAME --file PATH --review`.
- Compare a subscription rule with its replacement and see the recovery
  outcome if the edit fails.

### Work with messages

- Review checked messages hidden by a filter before acting or exporting.
  Payload tools explain what Find searches, what Copy puts on the clipboard
  and which bytes Save writes.
- Batch validation points to the row and field blocking a send. Replay
  receipts separate destination publication from source completion. Check
  unknown outcomes before retrying a move.
- PeekLock results stay with the affected messages. Submitted settlements
  are not broker confirmations. Sessions show lease status and let you
  return to a message by sequence number.

### Downloads and access

- The Windows x64 ZIP and Linux x64 tarball include **both the desktop app
  and CLI**. Standalone downloads are desktop-only.
- Messaging-only writes require the exact saved entity and corresponding
  broker grant. Explicitly routed replay requires namespace access at both
  ends. See the [v0.12.0 CLI guide](https://github.com/DeandreT/sift/blob/v0.12.0/docs/cli.md).
- All four downloads have SHA-256 sidecars, GitHub provenance and Cosign
  bundles. Windows binaries are not Authenticode-signed, so SmartScreen
  may warn. See [installation and verification](https://github.com/DeandreT/sift/blob/v0.12.0/docs/install.md).

## [0.11.0] - 2026-12-13

### CLI changes

- Use `message receive-and-settle` when you already know whether to
  complete, abandon, defer, or dead-letter up to 32 deliveries. This command
  requires `--apply`. Production also requires `--confirm-source`.
- To inspect messages before deciding, use `session stdio`. Send one JSONL
  request at a time to receive, renew, settle, retrieve deferred messages,
  or replay selected dead letters. You can also accept a broker session,
  read or update its state, and release it. Approve each change separately.
- A process can hold up to 32 delivery handles and one session lease for
  at most five minutes. Handles work only on the original connection.
  Expiry, link loss, or closing the process invalidates affected handles.
  A `submitted` settlement is not a broker confirmation. Check uncertain
  outcomes before retrying.
- Scoped profiles require receive access to the exact saved queue or
  subscription. Explicitly routed replay requires namespace access at both
  ends. Transfer dead letters remain browse-only.
- Try `sift-cli demo stdio --queue orders --source dead-letter --lifetime-ms 30000`
  to practice with seeded messages offline. Replay, settlement, and session
  changes are simulated and disappear when the process ends.

### Downloads

- Choose the Windows x64 ZIP or Linux x64 tarball for **both the desktop
  app and CLI**. Standalone downloads contain only the desktop app.
  See the [v0.11.0 CLI guide](https://github.com/DeandreT/sift/blob/v0.11.0/docs/cli.md)
  for JSONL examples, approval requirements, and scope limits.
- Both executables are covered by the archive signature. All four downloads
  have SHA-256 sidecars, GitHub provenance, and Cosign bundles. Windows
  binaries are not Authenticode-signed, so SmartScreen may warn.
  See [installation and verification](https://github.com/DeandreT/sift/blob/v0.11.0/docs/install.md).

## [0.10.0] - 2026-12-12

### CLI changes

- Check saved connections, manage profiles, import legacy profiles, and
  transfer namespace definitions. Entity updates and deletes require a
  strong revision from the service. Management requires namespace access.
- Schedule and cancel messages, resend an exact sequence, and select
  dead-letter messages by sequence or reason. Receive-and-delete, purge,
  and dead-letter drains have explicit limits. Preview before `--apply`;
  Production operations also require confirmation. A submitted settlement
  does not prove removal. Check uncertain outcomes before retrying.
- Messaging-only profiles now support writes within the exact saved scope
  and broker grant. **Resave legacy scoped SAS credentials before writing.**
  A scoped queue can resubmit its own dead letters to itself. A scoped
  subscription cannot publish to its parent topic. Explicit replay still
  requires namespace connections at both ends. Transfer dead letters remain
  read-only.
- Preview subscription filters locally against message metadata without
  running actions. Manage rules with namespace access. Rule replacement is
  not atomic; if the outcome is uncertain (exit 6), read the rule again.
- Get a Dashboard snapshot or watch a finite series of samples with
  `namespace summary`. Filter, sort, and export loaded message rows and
  save views. Filters apply to the loaded page, not the whole queue.
- Inspect, search, compare, and export local payloads. Manage preferences
  and themes or save a diagnostics report without a broker connection.
- Try `sift-cli demo --events 12 message peek --queue orders --limit 10`
  without a profile. The read-only sandbox starts fresh each time. Repeat the event
  count to reproduce a snapshot. This preview does not provide persistent
  CLI handles for message locks or sessions.

### Downloads

- Choose the Windows x64 ZIP or Linux x64 tarball for **both the desktop
  app and CLI**. Standalone downloads contain only the desktop app.
  See the [v0.10.0 CLI guide](https://github.com/DeandreT/sift/blob/v0.10.0/docs/cli.md)
  for scope limits, confirmations, and examples.
- The signed archives cover both executables. All four downloads include
  SHA-256 sidecars, GitHub provenance, and Cosign bundles. Windows binaries
  are not Authenticode-signed, so SmartScreen may warn.
  See [installation and verification](https://github.com/DeandreT/sift/blob/v0.10.0/docs/install.md).

## [0.9.0] - 2026-12-12

### Changes

- Use `sift-cli` to list saved profiles, inspect Service Bus entities, and
  peek at messages without locking or removing them. JSON and JSONL output
  distinguish a missing or unreadable entity runtime count (`null`) from a
  reported zero (`"0"`). The result `count` remains numeric. Validate a
  message template offline from a file or standard input.
- Messaging-only profiles support Peek on the exact saved queue or
  subscription. Peeking the main source of a scoped session-required entity
  is unsupported. Entity inspection requires namespace management access,
  and guarded writes require a namespace profile.
- `message send`, `message batch`, and `message replay` preview by default.
  Use `--apply` to proceed. Confirm the exact Production destination with
  `--confirm-destination` and, for replay from Production, independently
  confirm the source with `--confirm-source`. If an older connection string
  lacks a saved namespace binding, resave the connection before applying a write.
- Replay **Copy** does not complete the original; it may remain temporarily
  locked. **Move** requests source completion only after the destination
  acknowledges publication. A submitted
  completion is not a broker confirmation. If the CLI reports partial or
  unknown effects (exit 6), check the destination and source before retrying.

### Downloads

- Choose the Windows x64 ZIP or Linux x64 tarball for **both the desktop app
  and CLI**. Standalone downloads contain the desktop app only. See the
  [v0.9.0 CLI guide](https://github.com/DeandreT/sift/blob/v0.9.0/docs/cli.md)
  for commands, profile requirements, limits, and exit codes.
- The signed archive covers both executables. SHA-256 checksums, GitHub build
  provenance, and Cosign bundles are available for all four downloads.
  Windows executables are not Authenticode-signed, so SmartScreen may warn.
  See [installation and verification](https://github.com/DeandreT/sift/blob/v0.9.0/docs/install.md).

## [0.8.0] - 2026-12-11

### Changes

- Connect directly to a known Service Bus queue, topic, or subscription with
  an entity-scoped SAS connection string or an explicitly scoped Entra profile.
  The workspace shows the connected entity and leaves namespace browsing,
  counts, and entity management unavailable for messaging-only connections.
  Entra profiles support Azure CLI and service-principal sign-in across
  Azure public, US Government, and China. Client secrets use the credential store.
- Create and edit subscription Correlation filters with string system fields
  and typed application properties. Dry-run SQL and Correlation filters against
  pinned or composed message metadata and see why a sample matches. The dry run
  evaluates locally and does not change the broker. Browser-demo topic sends
  use the same evaluator; unsupported expressions are reported rather than
  treated as matches.
- Use **Ctrl+K** command navigation and Appearance previews in the desktop
  browser demo. The synthetic payload and dead-letter examples use the shared
  inspector and composer without a live namespace.
- Filter the desktop log and inspect error details locally. **Copy Diagnostics**
  copies a limited report about connection attempts without raw errors or
  connection identifiers.
- Compare readable bodies up to **64 MiB per body**, including decoded gzip
  text. For large text, Compare shows the first differing byte with labeled
  context instead of generating a full line diff. Incomplete gzip or an
  unsupported binary body is not reported as equal. Malformed JSON can make
  the inline diff unavailable even when you can read the body in Text view.
  Export keeps original gzip bytes.
- Dashboard opens when a namespace connection with management access becomes
  available while Welcome is still the startup view. A fresh browser demo
  also opens Dashboard. A refresh or namespace reconnect preserves the
  selected view. Connecting or reconnecting a scoped profile focuses its
  entity. Counts use the existing tree and Refresh controls.

### Testing and downloads

- Download Windows or Linux x64 as a standalone executable or portable
  archive with SHA-256, GitHub build provenance, and Cosign bundles. Windows
  executables are not Authenticode-signed, so SmartScreen may warn. See
  [installation and verification](https://github.com/DeandreT/sift/blob/v0.8.0/docs/install.md).

## [0.7.0] - 2026-12-10

### Changes

- Inspect messages in a held session using the same payload viewer, Find,
  comparison, properties, resend, and export tools as other messages. The
  inspector keeps the same message selected when a receive refreshes its
  metadata.
- Read held session state and copy it as Base64. The state preview styles JSON
  and shows opaque binary bytes in hex; the viewer does not rewrite the
  state. Review a UTF-8 or Base64 edit or clear against the current held
  session before sending. In Production, type the exact session ID to
  confirm. An unconfirmed state write keeps the draft and requires a fresh
  read before another attempt.
- Route selected dead letters to a queue or topic on a connected namespace.
  **Copy** leaves the originals unsettled. **Move** asks to complete each
  original only after the broker accepts the publication. Review both
  endpoints and any typed overrides, and type the exact name of each
  Production endpoint. The report distinguishes rejected or uncertain
  publication from accepted publication with unconfirmed source completion.
  Check the destination before retrying an uncertain publish.
- In the message table, **For action** applies to held locks and is separate
  from **Export** and the inspected message. If the results are only peeked
  rows, Sift explains how to **Receive with lock** to act on them.
- Export loaded, filtered, or checked rows as JSON Lines (JSONL) or
  spreadsheet-safe display CSV. JSONL preserves replayable data where
  available. A preview-only record cannot be imported; the batch is rejected
  before sending. Import a JSONL file or JSON array of distinct messages,
  then confirm the destination and count; Production requires the typed
  destination name.
- Batch sends report which message records were **sent**, **not sent**, or
  **unknown**. The ranges count records in import order, ignoring blank JSONL
  lines. Put records confirmed as not sent into a new file to retry them
  explicitly. Check the destination before sending unknown records again;
  the broker may already have received them.

### Testing and downloads

- State edits need a current session lease and a successful read. You can
  still inspect peeked messages when state is unavailable. Floci 0.18.0 does
  not implement Service Bus session state. A local AMQP fixture checks
  delayed replies and distinguishes null, empty binary, and non-empty
  binary state; it does not qualify live Azure.
- Download Windows or Linux x64 as a standalone executable or a portable
  archive with SHA-256, GitHub build provenance, and Cosign bundles. Windows
  executables are not Authenticode-signed, so SmartScreen may warn. See
  [installation and verification](https://github.com/DeandreT/sift/blob/v0.7.0/docs/install.md).

## [0.6.0] - 2026-12-10

### Changes

- Inspect, compare, send, and resend messages with typed AMQP application
  properties. Choose **Boolean** or **Int** for routing rules that expect those
  values, and **String** for literal text such as `true` or `3`. The composer
  can set a partition key, reply-to session, and an absolute enqueue time in
  RFC 3339 format. The inspector shows the broker-assigned enqueued sequence
  number when available.
- Start with **Peek from sequence** to browse from a known sequence number and
  continue paging the same source. Retrieve deferred messages by sequence or
  from peeked deferred rows; use **Sessions** for a held session. Queues and
  subscriptions can show a separate transfer dead-letter count when the
  broker provides it. The transfer dead-letter view is read-only.
- Renew an ordinary **Receive with lock** PeekLock and see the deadline returned
  by the broker. Check multiple locked deliveries to complete, abandon, defer,
  or dead-letter them together, with a reason and description for dead-lettering.
  Checked rows can include messages hidden by a filter. The report shows each
  outcome separately, including expiry. **Submitted** means Sift queued the
  disposition without broker confirmation.

### Compatibility and testing

- Existing version 1 and 2 `.sift-message.json` templates still load with their
  original string values. A template containing typed properties or the new
  composer fields uses version 3; older Sift previews cannot open it.
  Unsupported described AMQP values can be inspected and saved in templates;
  the normal composer cannot send them. Raw dead-letter replay preserves the
  partition key and other application properties, and strips the dead-letter
  reason, error description, and source. The composer represents binary
  application properties in base64; Azure Service Bus can reject them, even
  when small.
- The Floci 0.18.0 fixture covers ordinary lock renewal, custom dead-letter
  metadata, and replay. Floci rejects transfer dead-letter peeks, and the
  pinned SDK rejected its deferred retrieval response in the integrated
  test. Local AMQP fixtures cover successful transfer routing and confirmed
  deferred settlement. Live Azure authentication, scheduling, and held-session
  retrieval were not qualified by these fixtures. See the
  [local testing guide](https://github.com/DeandreT/sift/blob/v0.6.0/docs/local-testing.md).

### Downloads

- Windows and Linux x64 downloads are available as standalone executables and
  portable archives, with SHA-256 checksums, GitHub build provenance, and
  Sigstore Cosign bundles. Windows executables are not Authenticode-signed, so
  SmartScreen may warn on first launch. See the
  [installation guide](https://github.com/DeandreT/sift/blob/v0.6.0/docs/install.md).

## [0.5.0] - 2026-12-10

Sift is a desktop explorer for Azure Service Bus. Connect with SAS or
Microsoft Entra ID through Azure CLI to manage queues, topics, subscriptions,
and rules, and to inspect, send, settle, or resubmit messages.

### Changes

- Choose from 14 built-in Appearance presets, including high-contrast dark
  and light options, in desktop Settings or under Appearance in the browser
  demo. Preview presets before saving, and use System mode with separate light
  and dark presets. In the desktop app, `Ctrl+K` finds theme commands and
  Settings can import and export custom JSON themes.
- Change the peek batch size, typed-delete confirmation, and retry settings
  without restarting. Settings also shows the active credential store and any
  fallback. Bounded retries apply only to read-only management requests.
- Inspect and edit payloads with syntax highlighting, automatic language
  detection, and a manual language selector. Format XML for readability and
  switch to Raw view for small, uncompressed XML. Large bodies remain
  accessible in the paged viewer, and Save body preserves the original bytes.
- Sort and filter the namespace dashboard and jump straight from a dead-letter
  count to its messages. Sort loaded messages, opt in to more metadata
  columns, and save application-property and decoded-body filters in triage
  views.

### Downloads and prerequisites

- Windows and Linux x64 downloads are available as standalone executables and
  portable archives, with SHA-256 checksums, GitHub build provenance, and
  Sigstore Cosign bundles. Windows executables are not Authenticode-signed, so
  SmartScreen may warn on first launch. See the
  [installation guide](https://github.com/DeandreT/sift/blob/v0.5.0/docs/install.md)
  for verification commands and platform requirements.
- Existing schema-v1 `config.toml` files and saved triage views remain
  supported. Back up your configuration, namespace exports, and templates
  before upgrading. On a different machine or user account, re-enter SAS
  credentials or sign in to Azure CLI again.
- [Local Floci testing](https://github.com/DeandreT/sift/blob/v0.5.0/docs/local-testing.md)
  does not require an Azure tenant and does not verify live Azure
  authentication, session behavior, or scheduling.

## [0.4.1] - 2026-12-10

Sift is a desktop explorer for Azure Service Bus. Connect with SAS or
Microsoft Entra ID through Azure CLI, manage queues, topics, subscriptions,
and rules, and inspect, send, settle, or resubmit messages. Page through large
payloads without truncating the body for sending, copying, or export.

### Changes

- Tagged Windows and Linux x64 releases now publish live keyless GitHub
  Artifact Attestations (SLSA build provenance) and Sigstore Cosign keyless
  OIDC `.bundle` signatures for all four distributables (Windows ZIP, Windows
  standalone `.exe`, Linux `.tar.gz`, and Linux standalone binary), requiring
  no private signing keys or repository secrets.
- Draft release attachment verifies existing remote `.bundle` signatures
  against the exact distributable bytes, tagged release workflow identity, and
  GitHub OIDC issuer before signing missing bundles or uploading, keeping
  retries idempotent and failing closed on corrupted or mismatched assets.
- Updated the [installation guide](https://github.com/DeandreT/sift/blob/v0.4.1/docs/install.md)
  and [release guide](https://github.com/DeandreT/sift/blob/v0.4.1/docs/releasing.md)
  with `gh attestation verify` and `cosign verify-blob` verification commands
  and keyless release workflow details.

### Downloads and prerequisites

- Windows and Linux x64 releases ship as both standalone executables and
  portable archives with offline guides, plus `.sha256` checksum sidecars,
  Sigstore Cosign keyless `.bundle` signatures, and live GitHub Artifact
  Attestations for all four downloads. Windows executables are still not
  Authenticode code-signed, so SmartScreen may warn on first launch. macOS and
  ARM64 remain outside the preview's support matrix. See the
  [installation guide](https://github.com/DeandreT/sift/blob/v0.4.1/docs/install.md)
  for verification commands, Windows and Linux requirements, OS credential
  storage, and Azure CLI.
- Back up `config.toml`, namespace exports, and templates before replacing an
  existing copy. Legacy Service Bus Explorer profiles can be imported. On a
  different machine or user account, re-enter SAS credentials or sign in to
  Azure CLI again.
- [Local Floci testing](https://github.com/DeandreT/sift/blob/v0.4.1/docs/local-testing.md)
  does not require an Azure tenant. It does not verify Azure authentication or
  cover session state and scheduling.

## [0.4.0] - 2026-12-10

Sift is a desktop explorer for Azure Service Bus. Connect with SAS or
Microsoft Entra ID through Azure CLI, manage queues, topics, subscriptions,
and rules, and inspect, send, settle, or resubmit messages. Page through large
payloads without truncating the body for sending, copying, or export.

### Changes

- Label saved profiles as **Prod**, **Staging**, or **Dev** to display
  environment badges across the namespace tree, tabs, headers, composer, and
  confirmations. Production receive-and-delete, bulk dead-letter replay,
  overwrite imports, and entity status changes require typing the target name,
  and Production entity writes check current status and serialize conflicting
  mutations.
- The desktop message toolbar separates **Browse**, **Settlement**, and
  **Destructive** actions and displays loaded and filtered counts alongside the
  selected message and lock status. Received PeekLock messages show live
  lock-expiry countdowns, and expired selections stay inspectable and
  resendable while settlement is disabled.
- Select held dead-letter deliveries individually or by reason and preview the
  source, destination, and reason breakdown before replaying—with a topic
  fan-out warning for subscription dead-letter queues and typed confirmation in
  Production—then inspect or copy a per-message outcome report.
- Inspect JSON payloads in a collapsible tree, copy node values or escaped
  JSONPaths, find and step through matches in the body view, and pin a message
  to compare payload and property diffs across queues or tabs while keeping
  large, binary, or malformed bodies accessible in the paged viewer.
- Save, apply, update, rename, and delete named triage views (column
  visibility, search filter, and peek count) per connection profile; applying a
  view keeps the current batch in place and labels filtered counts as
  loaded-message scope.
- Open the `Ctrl+K` command palette (also available from the menu bar and
  **View** menu) to jump across open docked and popped-out tabs, recent
  targets, loaded queues, topics, and subscriptions, saved triage views, and
  core actions with namespace and environment badges.
- Enable opt-in per-entity management polling (`Off` by default; `30s`, `60s`,
  or `5min`) for the focused queue or subscription to track live freshness age,
  explicit stale/error retry state, and short active and dead-letter count
  trends without disturbing loaded messages or active PeekLock tokens.
- The WASM browser demo uses Sift's shared Send and Resend composer (including
  parked drafts) and supports downloading message bodies or `.sift-message.json`
  templates and uploading templates or payloads directly into the composer.

### Downloads and prerequisites

- Windows and Linux x64 binaries are unsigned and ship as both standalone
  executables and portable archives with offline guides, plus SHA-256 sidecars
  for all four downloads. macOS and ARM64 are outside the preview's support
  matrix. See the [installation guide](https://github.com/DeandreT/sift/blob/v0.4.0/docs/install.md)
  for Windows and Linux requirements, OS credential storage, and Azure CLI.
- Back up `config.toml`, namespace exports, and templates before replacing an
  existing copy. Legacy Service Bus Explorer profiles can be imported. On a
  different machine or user account, re-enter SAS credentials or sign in to
  Azure CLI again.
- [Local Floci testing](https://github.com/DeandreT/sift/blob/v0.4.0/docs/local-testing.md)
  does not require an Azure tenant. It does not verify Azure authentication or
  cover session state and scheduling.

## [0.3.0] - 2026-12-09

Sift is a desktop explorer for Azure Service Bus. Connect with SAS or
Microsoft Entra ID through Azure CLI, manage queues, topics, subscriptions,
and rules, and inspect, send, settle, or resubmit messages. Page through large
payloads without truncating the body for sending, copying, or export.

### Changes

- Windows and Linux x64 releases offer standalone executables with SHA-256
  sidecars alongside the archives with offline guides: a Windows `.exe` and
  a Linux executable.
- In the desktop message table, use Up/Down to move between visible messages,
  click the selected row again to deselect it, search loaded values from the
  column bar, hide or restore columns, and drag column dividers to resize.
- The desktop inspector keeps long dead-letter reasons readable from the left
  edge. Resize the inspector horizontally or vertically, and reach **Copy
  body** at 900 × 600. Copying still includes the full body.
- The browser demo asks for typed confirmation before purging messages.
- When a desktop send cannot be confirmed, Sift keeps the composer draft and
  reports the uncertain outcome without retrying automatically.

### Downloads and prerequisites

- Windows and Linux x64 binaries are unsigned. macOS and ARM64 are outside
  the preview's support matrix. See the [installation guide](https://github.com/DeandreT/sift/blob/v0.3.0/docs/install.md)
  for Windows and Linux requirements, OS credential storage, and Azure CLI.
- Back up `config.toml`, namespace exports, and templates before replacing an
  existing copy. Legacy Service Bus Explorer profiles can be imported. On a
  different machine or user account, re-enter SAS credentials or sign in to
  Azure CLI again.
- [Local Floci testing](https://github.com/DeandreT/sift/blob/v0.3.0/docs/local-testing.md)
  does not require an Azure tenant. It does not verify Azure authentication or
  cover session state and scheduling.

## [0.2.1] - 2026-12-03

Sift is a desktop explorer for Azure Service Bus. Connect with SAS or
Microsoft Entra ID through Azure CLI, manage queues, topics, subscriptions,
and rules, and inspect, send, or settle messages and sessions. Large payloads
use paged views without truncating data for sending, copying, or export.

### Changes

- The desktop composer keeps your draft and reports when a send couldn’t be
  confirmed, without retrying automatically.
- Unrelated legacy imports leave existing profiles and their credentials intact.
- Dead-letter resubmission preserves AMQP bodies and typed properties. If the
  destination rejects a copy, the original stays in the dead-letter queue.
- Message templates and resends preserve fractional time-to-live values.
  Deferred messages remain available for recovery after their views change.
- The browser demo honors message locks and makes messages available again
  after the locks expire.

### Downloads and prerequisites

- Portable Windows and Linux x64 archives are unsigned and include SHA-256
  sidecars. macOS and ARM64 are outside the preview's support matrix.
- See the [installation guide](https://github.com/DeandreT/sift/blob/v0.2.1/docs/install.md)
  for Linux desktop libraries, OS credential storage, and Azure CLI
  prerequisites. Before replacing an existing copy, back up `config.toml`,
  namespace exports, and templates. Moving to a different user account or
  machine requires re-entering SAS credentials or signing in again.
- [Local Floci testing](https://github.com/DeandreT/sift/blob/v0.2.1/docs/local-testing.md)
  is available without an Azure tenant. It does not verify Azure authentication
  or cover session state and scheduling.

## [0.2.0] - 2026-12-03

Sift is a desktop explorer for Azure Service Bus. Connect with SAS or
Microsoft Entra ID through Azure CLI, manage queues, topics, subscriptions,
and rules, and inspect, send, or settle messages and sessions. Large payloads
use paged views without truncating data for sending, copying, or export.

### Changes

- Saved profiles are no longer overwritten by unrelated legacy imports.
  Existing SAS credentials are checked before they can be replaced.
- Dead-letter resubmission preserves AMQP bodies and typed properties. If the
  destination rejects a copy, the original stays in the dead-letter queue.
- Message templates and resends preserve fractional time-to-live values.
- Deferred messages remain available for recovery after their views change,
  and bulk operations refresh the affected entity.
- The browser demo honors message locks and makes messages available again
  after the locks expire.

### Downloads and prerequisites

- Portable Windows and Linux x64 archives are unsigned and include SHA-256
  sidecars. macOS and ARM64 are outside the preview's support matrix.
- See the [installation guide](https://github.com/DeandreT/sift/blob/v0.2.0/docs/install.md)
  for Linux desktop libraries, OS credential storage, and Azure CLI
  prerequisites. Before replacing an existing copy, back up `config.toml`,
  namespace exports, and templates. Moving to a different user account or
  machine requires re-entering SAS credentials or signing in again.
- [Local Floci testing](https://github.com/DeandreT/sift/blob/v0.2.0/docs/local-testing.md)
  is available without an Azure tenant. It does not verify Azure authentication
  or cover session state and scheduling.

## [0.1.1]

- Explore Azure Service Bus namespaces with SAS or Microsoft Entra ID through
  Azure CLI. Browse and edit queues, topics, subscriptions, and rules.
- Send, schedule, inspect, settle, and resubmit messages, including messages
  from held sessions. Large payloads use paged views without truncating the
  body for sending, copying, or export.
- Move entity definitions or message templates between namespaces, or import
  connection profiles from legacy Service Bus Explorer configuration.
- Portable Windows and Linux x64 archives are unsigned. The Ubuntu package
  needs the X11 keyboard runtime (`libxkbcommon-x11-0`) and a desktop graphics
  driver. Persistent credentials need an available OS credential store.

Back up `config.toml`, exports, and templates before upgrading. On a different
machine or user account, re-enter SAS credentials or sign in to Azure CLI again.
