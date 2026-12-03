# Sift preview

Explore Azure Service Bus namespaces on Windows and Linux. Connect with SAS or
Microsoft Entra ID through Azure CLI, manage entities and subscription rules,
and inspect, send, settle, or resubmit messages, including messages from held
sessions. Large payloads use paged text views while retaining the full body for
sending, copying, and export.

The portable x86_64 Windows and Linux archives include SHA-256 sidecars and a
source-revision manifest. They are unsigned. macOS and ARM64 are outside the
release matrix. Linux needs compatible desktop libraries, including the X11
keyboard runtime; persistent credentials require an available OS credential
store.

See the [installation guide](https://github.com/DeandreT/sift/blob/main/docs/install.md)
for prerequisites. Back up `config.toml` before replacing the application, and
keep any namespace exports and message templates you want to retain. On a new
machine or user account, re-enter SAS credentials or sign back in to Azure CLI.
