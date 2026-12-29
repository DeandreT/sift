# Install and use Sift

Sift is a pre-1.0 portable desktop application. It does not require Rust, an
installer, or administrator rights, and there is no automatic updater or package
manager integration. Tagged releases include GitHub Artifact Attestations and
Sigstore Cosign keyless `.bundle` signatures alongside `.sha256` checksums;
Windows binaries are not Authenticode code-signed, so Windows SmartScreen may
still warn on first launch.

## Platform support

| Platform | Preview target | Automated coverage |
| --- | --- | --- |
| Windows 11, x86_64 | `x86_64-pc-windows-msvc` ZIP | Windows Server 2022 build, tests, packaged-window and CLI pipe checks |
| Ubuntu 22.04 / 24.04 desktop, x86_64 | `x86_64-unknown-linux-gnu` tar.gz | Ubuntu 22.04 build, tests, packaged-window check under Xvfb and headless CLI pipes |
| Other Linux distributions | May work with compatible runtime libraries | No distribution-specific CI |
| macOS | Experimental source builds only | No CI or release archive |
| Windows/Linux ARM64 | Outside the release matrix | No CI or release archive |
| Browser demo | WebAssembly with simulated data | Site build; no desktop credentials or real Service Bus connection |

Stable releases require interactive checks on both desktops and full live
Azure SAS and Entra validation. For non-latest pre-releases, check the GitHub
release notes for any outstanding checks. Automated coverage alone doesn't
establish those results. See the [release gates](release-validation.md#choose-the-release-gates).

## Download

Download the archive or, when available, the standalone executable and its
matching `.sha256` and `.bundle` files from
[Sift releases](https://github.com/DeandreT/sift/releases). Preview builds are
marked as pre-releases. If there is no published release, you can
[build from source](https://github.com/DeandreT/sift#build-from-source).
Release testers with repository access can also download candidates from
the **Desktop release** workflow; those artifacts expire after 30 days.

Choose the archive for the headless `sift-cli` companion and offline guides.
Starting with v0.9.0, each archive includes the desktop executable, CLI,
license, this guide, release notes, and a `RELEASE.json` manifest. The standalone
downloads run the desktop application.
The matching `.sha256` file verifies the archive bytes,
while [GitHub Artifact Attestations and Cosign bundles](#verify-downloads)
verify that the download came from this repository's tagged release workflow.
The manifest records the source revision, whether local changes were present,
and SHA-256 checksums of the packaged files, including both executables.

## Verify downloads

Tagged Sift releases provide three ways to verify each of the four downloads
(Windows `.zip`, Windows standalone `.exe`, Linux `.tar.gz`, and Linux
standalone binary). Older preview releases include `.sha256` checksums only.

### SHA-256 checksums

Checksums verify that a file was downloaded without corruption.

On Windows (PowerShell), compare the hash against the first value in the
matching `.sha256` sidecar:

```powershell
Get-FileHash '.\sift-<version>-x86_64-pc-windows-msvc.exe' -Algorithm SHA256
```

On Linux, check the file against its matching `.sha256` sidecar:

```sh
sha256sum --check 'sift-<version>-x86_64-unknown-linux-gnu.sha256'
```

### GitHub Artifact Attestations

With [GitHub CLI](https://cli.github.com/) (`gh`), verify the SLSA build
provenance attestation recorded for any of the four tagged release downloads
without downloading an extra signature file:

```sh
gh attestation verify <file> --repo DeandreT/sift
```

### Cosign keyless bundles

With [Sigstore Cosign](https://docs.sigstore.dev/cosign/system_config/installation/),
download the matching `<file>.bundle` sidecar from the release and verify it
against this repository's exact tagged release workflow identity:

```sh
cosign verify-blob \
  --bundle <file>.bundle \
  --certificate-identity https://github.com/DeandreT/sift/.github/workflows/release.yml@refs/tags/v<version> \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  <file>
```

Cosign v3 verifies Sigstore bundles by default; if you use Cosign v2.4+, pass
`--new-bundle-format` if required.

## Windows

Download `sift-<version>-x86_64-pc-windows-msvc.exe` or the `.zip` with the
same stem, along with its `.sha256` (and `.bundle` if verifying with Cosign).
Substitute your version for `<version>` and use the extension you downloaded.
In PowerShell, compare the following hash with the first value in the sidecar:

```powershell
Get-FileHash '.\sift-<version>-x86_64-pc-windows-msvc.exe' -Algorithm SHA256
```

Open the standalone `.exe` directly, or extract the ZIP into a user-writable
folder and open `sift.exe`. For the CLI, open a terminal in the extracted folder
and run `.\sift-cli.exe --help`. Windows executables are not Authenticode
code-signed, so SmartScreen may warn on first launch;
[verify the download](#verify-downloads) before running it.

## Linux

Download `sift-<version>-x86_64-unknown-linux-gnu` (no extension) and its
`.sha256` sidecar. In the download folder, substitute your version for
`<version>`:

```sh
binary='sift-<version>-x86_64-unknown-linux-gnu'
sha256sum --check "$binary.sha256" &&
  chmod +x "$binary" &&
  "./$binary"
```

For the archive instead, download the `.tar.gz` and its matching sidecar:

```sh
archive='sift-<version>-x86_64-unknown-linux-gnu.tar.gz'
sha256sum --check "$archive.sha256" &&
  tar -xzf "$archive" &&
  cd "${archive%.tar.gz}" &&
  ./sift
```

For the CLI, run `./sift-cli --help` from the extracted folder. For command
usage on either platform see the [CLI reference](https://github.com/DeandreT/sift/blob/main/docs/cli.md).

Linux downloads from the release workflow target x86_64 with glibc 2.35 or
newer. Locally built developer archives inherit the build machine's library
requirements and may require a newer distribution. For desktop use on Ubuntu
22.04, install the runtime libraries if they are missing:

```sh
sudo apt-get update
sudo apt-get install -y libgtk-3-0 libxkbcommon0 libxkbcommon-x11-0 libwayland-client0 \
  libxcb-shape0 libxcb-xfixes0 libegl1 libgl1 libvulkan1 libssl3 \
  libbrotli1 libzstd1 zlib1g \
  dbus-user-session gnome-keyring
```

On Ubuntu 24.04, use the same command with `libgtk-3-0t64` in place of
`libgtk-3-0` and `libssl3t64` in place of `libssl3`.

The desktop application requires a graphics driver and a user D-Bus session.
The CLI does not require a display. Unlock the desktop keyring to persist SAS
credentials across launches. If Secret Service
is unavailable, Sift uses memory for that launch and asks for the secret again
after restart.

## Connect

Open **File > Connect** and choose the authentication method.

- **SAS:** name the profile and paste the namespace connection string. A
  `Manage` policy is needed for entity management; sending and receiving need
  the corresponding policy rights. For a bare `EntityPath`, choose **Queue**
  or **Topic**. Sift recognizes `topic/Subscriptions/subscription` automatically.
- **Microsoft Entra ID:** install
  [Azure CLI](https://learn.microsoft.com/en-us/cli/azure/install-azure-cli)
  version 2.54 or newer and ensure `az` is on Sift's path. Choose the cloud,
  enter the namespace host, and optionally enter the tenant ID or domain.
  Azure CLI must already be set to the same cloud. Use **Sign in and connect**
  for browser authentication or **Connect** to reuse your Azure CLI sign-in.
- **Service principal:** choose the cloud and enter the namespace host, directory
  (tenant) ID, application (client) ID, and client secret **value**. Sift saves
  the secret to the same OS credential store it uses for SAS. The secret value
  is never written to `config.toml`. If the OS store is unavailable, credentials
  entered in Sift are available only until you close the app.

Use the namespace suffix for the selected Azure cloud:

| Cloud | Service Bus suffix | Azure CLI cloud |
| --- | --- | --- |
| Azure public | `.servicebus.windows.net` | `AzureCloud` |
| Azure US Government | `.servicebus.usgovcloudapi.net` | `AzureUSGovernment` |
| Azure China | `.servicebus.chinacloudapi.cn` | `AzureChinaCloud` |

For Entra ID or a service principal, choose **Namespace** for full explorer
access or **Queue**, **Topic**, or **Subscription** to open a specific entity.
Entity-scoped Entra and SAS profiles open a messaging link without listing the
namespace. Entity management, browsing sibling entities, dashboard counts, and
import/export are unavailable in this mode. Sending or receiving still requires
the corresponding grant; a subscription-scoped connection cannot send to the
parent topic.

For a session-enabled queue or subscription, Sift verifies receive access by
briefly opening and releasing an available session without receiving messages.
If you know which session to use, enter it in **Verify session ID**. Use the
**Sessions** page to accept a session for browsing after connecting.

An Entra sign-in also needs Azure RBAC access to the namespace. **Azure Service
Bus Data Owner** provides full explorer access; **Data Sender** and **Data
Receiver** cover the respective messaging actions. An Azure subscription role
alone may not supply these data permissions. See Microsoft's
[Service Bus authentication documentation](https://learn.microsoft.com/en-us/azure/service-bus-messaging/authenticate-application).

Choose AMQP over TCP or WebSockets for the transport. Mark **Auto-connect** to
reconnect a saved profile on startup; Sift prompts for authentication if
needed. To connect to the local Service Bus emulator, use a SAS connection string with
`UseDevelopmentEmulator=true`.

## Upgrade, migrate, or remove

1. Close every Sift instance and back up `config.toml`. Keep the old executable
   until you verify the new version.
2. Keep original namespace exports and message templates. Before importing
   definitions into a production namespace, test a copy with the new version
   against a disposable namespace.
3. Replace the portable folder. Verify saved profile names, transports,
   authentication methods, and credential retrieval.
4. To downgrade, restore the matching configuration backup and old executable.
   This restores local settings; broker changes and message settlements remain
   in effect.

Avoid alternating versions against the same config file; an older version can
drop fields it does not recognize. Removing the portable folder leaves saved
profiles and OS credentials in place.

### Configuration and credentials

Sift writes `config.toml` atomically to the platform configuration directory:

- Linux: `$XDG_CONFIG_HOME/sift/config.toml`, usually
  `~/.config/sift/config.toml`.
- Windows: `%APPDATA%\DeandreT\sift\config\config.toml`.
- Experimental macOS source builds:
  `~/Library/Application Support/com.DeandreT.sift/config.toml`.

For isolated development and testing, set `SIFT_CONFIG_DIR` to an absolute
directory. This does not relocate OS credentials or Azure CLI sign-in data.

SAS credentials use service `sift` in Windows Credential Manager, macOS
Keychain, or Linux Secret Service, keyed by profile UUID and secret kind.
Copying `config.toml` to another computer or account does not copy credentials.
Re-enter the SAS connection string or sign back in through Azure CLI there.

Import legacy Service Bus Explorer XML connection profiles from the **File**
menu or run `sift --import-legacy path/to/ServiceBusExplorer.exe.config`.
Sift writes accepted profiles to its config and stores their secrets in the OS
credential store when available. Check the import report for skipped profiles
and transport changes. Legacy XML import does not migrate messages or convert
namespace exports.

### File formats

Application and file-format versions are independent.

| Data | Version marker | Current version | Contents |
| --- | --- | --- | --- |
| Application configuration | TOML `schema_version` | 1 | UI/retry settings and namespace profiles; no SAS keys or access tokens |
| Namespace export | JSON `sift_export_version` | 1 | Queue, topic, subscription, and rule definitions; no messages, secrets, or runtime counters |
| Message template | JSON `format: "sift-message"`, `version` | 1–3 accepted; Sift selects the version based on content when saving | Exact body, including binary data, and user-settable metadata; no broker locks or delivery state |
| Release manifest | JSON `package_format_version` | 2 | Application version, target, revision, and packaged file hashes |

Sift rejects unsupported templates and config versions. It protects an
unsupported existing config from overwrites even if it starts with defaults.
It rejects unsupported namespace export versions before any service
operations. Early configurations without a marker use version-1 defaults. Use
a version of Sift that understands the format instead of editing a marker.

Correlation rule exports preserve XML Schema property types, including Boolean
values, integer ranges, and decimal precision. Version-1 exports without type
metadata are still accepted and their correlation properties are treated as
strings. Keep original definitions when downgrading to builds that do not
preserve typed metadata. Import validates all rules before creating entities
and rejects unsupported types, invalid values, and null or structured values
rather than converting them to strings.

## Troubleshooting

- **Linux window does not open:** Open Sift from a desktop terminal and look
  for missing libraries or graphics errors. A remote shell without a display
  is not a desktop session. For automated runs see the
  [local archive checks](releasing.md#local-archive-checks).
- **SAS profile asks for its secret again:** Check the credential-store
  backend in the status bar. The in-memory backend forgets secrets on exit.
  On Linux, check the user D-Bus session and unlock the Secret Service keyring
  before entering the secret again.
- **Entra sign-in or authorization fails:** Run `az version` and
  `az account show` as the same user who runs Sift. Sign in to the intended
  tenant and check the namespace or entity role assignments. Newly assigned
  roles can take several minutes to take effect.
- **Service rejects an operation:** The Service Bus tier, entity settings,
  and role determine which operations are available. A session lock can be
  lost to expiry, network interruption, or broker-side ownership changes.
  Refresh or reconnect before retrying an action whose outcome is uncertain.
  Sift cannot restore completed or deleted messages. See Microsoft's
  [Service Bus error reference](https://learn.microsoft.com/en-us/azure/service-bus-messaging/service-bus-messaging-exceptions-latest).

Open a [repository issue](https://github.com/DeandreT/sift/issues) with the
Sift version, archive target or source revision, OS, transport, authentication
method, steps, and log-panel error. For session problems, include how you
accepted the session (named or next available) and which action lost it. Remove
secrets, tokens, message payloads, and business identifiers from attachments.
