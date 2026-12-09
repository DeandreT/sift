# Sift changelog

Add user-facing changes under **Unreleased**. When preparing a candidate, move
its entries under `## [<version>] - YYYY-MM-DD`. The packager uses the exact
workspace version and does not include Unreleased entries.

## [Unreleased]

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
