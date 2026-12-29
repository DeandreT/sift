# sift

**sift** is a native Azure Service Bus explorer built with Rust and egui. It
keeps namespace structure, runtime counts, messages, dead-letter queues, and
long-running operations in one desktop workspace.

Sift is pre-1.0. See [Install and use Sift](docs/install.md) for downloads,
platform support, authentication, upgrades, and troubleshooting. For
headless inspection and machine output, see [Sift CLI](docs/cli.md). For
contributors, see [Architecture](docs/architecture.md),
[Releasing Sift](docs/releasing.md) and the
[preview and stable gates](docs/release-validation.md#choose-the-release-gates).

## Highlights

- Connect to multiple Service Bus namespaces at the same time and optionally
  reconnect saved profiles at startup.
- Connect to a namespace or a single messaging entity with SAS, Azure CLI,
  or a Microsoft Entra service principal in Azure public, US Government, or China.
- Browse queues, topics, subscriptions, and rules in a searchable entity tree.
- Inspect entity configuration, status, runtime counters, and message counts.
- Peek or receive messages from queues, subscriptions, and dead-letter queues.
- Inspect JSON, XML, text, gzip, base64-wrapped, AMQP value, and binary bodies
  without discarding the original payload.
- Send, schedule, cancel, defer, retrieve, settle, resend, and dead-letter
  messages.
- Browse and edit large JSON payloads in bounded pages without changing the
  complete message.
- Open raw payload files in the sender, save exact message bodies, and reuse
  message metadata through versioned JSON templates.
- Browse session state, hold and renew session locks, and receive, settle,
  defer, retrieve, or dead-letter session messages.
- Use **Receive with lock** to renew ordinary PeekLocks or settle checked
  deliveries together. Dead-lettering requires a reason and description.
  The PeekLock report lists each outcome and the deadline returned by the
  broker for each verified renewal. **Submitted** means Sift queued a
  disposition and has no broker confirmation.
- Create and delete entities, edit supported properties and status, and manage
  subscription rules with recovery when replacement fails.
- Replay checked dead-letter deliveries after **Receive with lock**. Check
  individual rows or a reason group, then preview the destination and get an
  outcome for each message. Subscription replay publishes to the parent topic
  and can reach matching sibling subscriptions. A **Published** outcome means
  the destination accepted the copy but completion of the original could not
  be verified; check both entities before retrying.
- Purge an entity or resubmit an entire dead-letter queue with progress and
  cancellation.
- Export namespace entity definitions to JSON and import them into another
  namespace.
- Keep connection strings out of the application config by using the operating
  system's credential store.

## Build from source

Install [rustup](https://rustup.rs/) and run Cargo from the checkout.
[`rust-toolchain.toml`](rust-toolchain.toml) selects the dated nightly used by
the workspace and installs the required components. The pin is used for
parallel compiler frontends. Windows source builds need the MSVC C++ build tools
and Windows SDK.

On Ubuntu and Debian, install the native windowing dependencies:

```sh
sudo apt-get update
sudo apt-get install -y \
  libgtk-3-dev \
  libxkbcommon-dev \
  libwayland-dev \
  libxcb-shape0-dev \
  libxcb-xfixes0-dev
```

```sh
git clone https://github.com/DeandreT/sift
cd sift
cargo run --locked -p sift
```

Build the separate console executable with `cargo build --locked -p sift-cli`.
See the [CLI guide](docs/cli.md) for inspection, previews, and guarded writes.

## Connect to a Namespace

Open **File > Connect** and choose SAS, Microsoft Entra ID, or Service principal. See
[Connect](docs/install.md#connect) for the required policy or role, Azure CLI
sign-in, and saved credentials.

Azure connections support AMQP over TCP and AMQP over WebSockets. For Floci AZ
and other local fixtures using plain AMQP over TCP, see
[Local Service Bus testing](docs/local-testing.md#local-service-bus-testing).

## Common Workflows

The entity tree provides queue, topic, subscription, and rule actions through
its context menus. Opening a queue or subscription adds a dockable tab with
overview, messages, dead-letter, and session views as appropriate. Entity tabs
can also be detached into native windows.

Use **Edit…** in an entity overview to change supported settings.
Properties that can only be set at creation remain read-only. Rule edits
require replacement confirmation; if the new rule is rejected, Sift attempts
to restore the original and keeps the edits available.

In **Messages** or **Dead-letter**, use **Save view…** to keep the current
column visibility, search, and peek count for that connection profile. Applying
a triage view changes the table immediately without fetching messages. Search
and result counts apply only to loaded messages.

Click a row to select and inspect it. Ctrl-click (Cmd-click on Mac) toggles
individual rows. Shift-click or Shift+Up/Down extends a range in the current
sort order. With the table focused, Ctrl/Cmd+A selects all visible rows and
Escape clears the selection. **Review rows** includes rows hidden by a filter.

Right-click a row or press the Menu key or Shift+F10 to copy sequence numbers,
export the selection, or explicitly check eligible locks **For action**.
Right-clicking outside the selection selects just that row. Selection never
checks locks. Settlement uses the action checks, or the inspected delivery
when there are no checks.

Use **Export rows** to save all loaded rows, the current filter results in table
order, or selected rows in loaded order, including hidden selections.
**CSV** is for spreadsheet display and applies formula
protection. **JSONL** keeps each message as a versioned Sift template, with
source and broker metadata kept separately for inspection.

Choose **View → Find messages…** to search loaded queues and subscriptions
across profiles. Refresh Dashboard first if a source is missing. Filter by
profile or namespace, check Main or DLQ rows and review the limits before
starting. IDs match by exact value and AMQP type. **Inspect** rechecks one
sequence before showing private headers. Choose **Trace this correlation…**
there or **View → Trace selected message’s correlation…** from a message tab.
You can also enter an ID under **View → Trace correlation…**. Review sources
again before starting the timeline. These are observations, not delivery
history. See [CLI examples and coverage](docs/cli.md#find-and-trace-messages).

Choose **Investigate dead letters…** on the Dashboard or View menu. Select
queues and subscriptions across connections, review the hosts and limits,
then start a read-only scan. Expand a reason to inspect sequence numbers and
Enqueued times, or export a private JSON report. The [CLI equivalent](docs/cli.md#investigate-dead-letters)
previews the targets until you specify `--scan`.

Choose **Archive messages…** for [read-only archives](docs/cli.md#archive-messages).
Save loaded, filtered or selected rows, or choose **Peek multiple pages** to
read from the front or a sequence. Set message, byte and time limits, then
choose a private folder. Sift saves original bodies with JSON sidecars or
rotating JSONL files. After a limit or cancellation, **Continue archive** keeps
that folder and source for review. Set limits for the additional rows and click
**Resume archive**. To resume later, select **Resume an existing archive** and
choose the generated folder with the original source, format and start.

For larger jobs across queues and topics on one profile, see
[Advanced bulk jobs](docs/advanced-bulk.md) in **File → Advanced bulk job**
or `sift-cli message bulk`.

In **Send…**, choose **Open batch…** to import JSONL (one template per line) or
a JSON array of templates. Review the destination and count before sending.
The whole file is validated before sending starts; the limit is 500 messages,
4 MiB per file and 1 MiB per record. Data bodies and typed properties retain
their values, including binary bytes. Broker-assigned metadata and locks are
not sent, and records with only an AMQP body preview cannot be imported.
Exported IDs are retained, so destination duplicate detection still applies.
If a transfer stops partway, the report identifies the file messages that
were sent, not sent, or could not be confirmed. Check the destination
before sending any unconfirmed messages again.

The session view accepts the next available session or a named session and
retains its receiver while you work. Receive messages before settling them,
use renewal to extend locks, and use **Release session** when finished. Closing
the view, disconnecting, or exiting also releases held sessions.

Destructive operations are deliberately explicit:

- Receive-and-delete is labeled as destructive.
- Delete and purge actions use a confirmation dialog and can require the entity
  name to be typed.
- Purge and dead-letter resubmission run as cancellable background operations.
- Namespace exports include entity descriptions only, never messages, secrets,
  or runtime counters.

In **Dead-letter**, receive with lock and check messages **For action**, then choose
**Replay checked to…** to recover to a queue or topic on any connected
namespace. **Copy** leaves the original untouched; **Move** completes it only
after the destination accepts the new message. **Move all to…** drains
available messages using a separate receiver. The existing **Replay checked**
and **Resubmit all** still use the source queue or parent topic.

To fix one bad field, check only the affected delivery. Under
**Replay checked to…**, expand **Correct individual bodies** and check **Edit** for its sequence.
Edit the original UTF-8 text, not a decoded or formatted view. Choose **Review
replay** and expand each sequence to compare its original and outgoing message
before **Copy messages** or **Move messages**. All checked deliveries are sent,
even ones whose bytes you kept. Optional metadata overrides apply to all of
them. Corrections support up to 16 held messages of 64 KiB each. Binary and
gzip bodies can travel unchanged. Replay requires one AMQP Data section.
Check the correlation ID type too: overriding a numeric ID with the same text
changes its type to String. Fresh message IDs can bypass duplicate
detection. Keep the review private.

The review shows both endpoints and any changes to outgoing headers or typed
custom properties. A topic may deliver to every matching subscription.
Production confirmation applies to each endpoint. If publication is uncertain,
or the destination accepted a message whose original completion is unconfirmed,
check the receipt's replay ID and the original before replaying again.

To bring over namespace profiles from a legacy Service Bus Explorer XML
configuration, see [configuration and credentials](docs/install.md#configuration-and-credentials).

Use **Apply preset** in the desktop sender to reuse a named destination and
fill metadata from a file. [Send presets](docs/send-presets.md) includes a
local example and an offline `sift-cli message preset` preview.

The sender can open text, JSON, XML, gzip, and binary payload files without
changing their bytes. Use **Open template** and **Save template** to move a
composed message between namespaces or keep it for later. The message inspector
can export either the exact body or a reusable `.sift-message.json` template;
templates include user-settable metadata and custom properties, never broker
lock or dead-letter state. Custom properties have an AMQP type; choose **String**
for literal `true` or `3`, **Boolean** for `true`, or **Int** for `3` in a routing
rule. Binary properties use base64 in the composer; Azure Service Bus can
reject AMQP binary application properties even when small. The composer can also set
the partition key, reply-to session, and an absolute enqueue time (RFC 3339);
the inspector shows the broker-assigned enqueued sequence number when present.
Older templates keep their original string values. Large text bodies use page
controls to bound display work; sending, copying, exporting, and saving
templates include the full body.

## Development

Install [cargo-nextest](https://nexte.st/docs/installation/) (CI uses 0.9.151),
then run the same checks as CI:

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo nt
cargo test --locked --workspace --doc
cargo build --locked --workspace
```

See [Local testing](docs/local-testing.md) for offline authentication, Floci,
and packaged desktop tests. The opt-in [Azure integration tests](docs/release-validation.md#2-validate-against-azure-service-bus)
require a disposable namespace. The only exception is the [read-only Entra
namespace check](docs/release-validation.md#read-only-entra-namespace-check)
on an approved shared namespace. Local fixtures do not qualify a release.

## Website

The project site is an Angular application built with Bun. It embeds Sift's
egui views compiled to WebAssembly by Trunk. The browser demo uses a
deterministic in-memory namespace because it cannot use the desktop AMQP and
credential-store integrations.

See the [website guide](site/README.md) for local setup, builds, browser tests,
and GitHub Pages deployment.

## License

Licensed under the [MIT License](LICENSE).
