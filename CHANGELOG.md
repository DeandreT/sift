# Sift changelog

Add user-facing changes under **Unreleased**. When preparing a candidate, move
its entries under `## [<version>] - YYYY-MM-DD`. The packager uses the exact
workspace version and does not include Unreleased entries.

## [Unreleased]

- Saved profiles are no longer overwritten by unrelated legacy imports.
  Existing SAS credentials are checked before they can be replaced.
- Dead-letter resubmission preserves AMQP bodies and typed properties. If the
  destination rejects a copy, the original stays in the dead-letter queue.
- Message templates and resends preserve fractional time-to-live values.
- Deferred messages remain available for recovery after their views change,
  and bulk operations refresh the affected entity.
- The browser demo honors message locks and makes messages available again
  after the locks expire.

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
