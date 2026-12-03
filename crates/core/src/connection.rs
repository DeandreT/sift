//! Service Bus connection-string parsing, matching the tolerances of the
//! classic .NET clients: parameters split on `;`, keys matched
//! case-insensitively, values taken verbatim after the *first* `=` (keys are
//! base64 and contain `=` padding), and endpoints without a scheme prefixed
//! with `sb://`. The legacy on-premises "Service Bus for Windows Server"
//! parameters are recognized but rejected with a warning rather than
//! supported.

use url::{Host, Url};

use crate::secrets::SecretString;

/// AMQP transport variant. The legacy `NetMessaging` transport is WCF-bound
/// and unsupported; it parses as AMQP with a warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportType {
    #[default]
    AmqpTcp,
    AmqpWebSockets,
}

/// Normalize a namespace host for Entra ID profiles. Entity paths and URL
/// credentials are rejected so the profile always addresses one namespace.
pub fn namespace_endpoint(input: &str) -> Result<Url, String> {
    let input = input.trim();
    let value = if input.contains("://") {
        input.to_owned()
    } else {
        format!("sb://{input}")
    };
    let endpoint = Url::parse(&value).map_err(|_| "Enter a valid namespace host.".to_owned())?;
    let host = endpoint.host_str().unwrap_or_default().to_ascii_lowercase();
    let namespace = host.strip_suffix(".servicebus.windows.net");
    if !matches!(endpoint.scheme(), "sb" | "https")
        || namespace.is_none_or(|name| {
            name.is_empty()
                || !name
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
        })
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.port().is_some()
        || !matches!(endpoint.path(), "" | "/")
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(
            "Enter the namespace host only, for example orders.servicebus.windows.net.".into(),
        );
    }
    Url::parse(&format!("sb://{host}/")).map_err(|_| "Invalid namespace host.".to_owned())
}

/// Credential material carried by a connection string.
#[derive(Debug, Clone)]
pub enum Credential {
    /// `SharedAccessKeyName` + `SharedAccessKey`: sift mints SAS tokens itself.
    SasKey { key_name: String, key: SecretString },
    /// `SharedAccessSignature=...`: a pre-minted token used as-is.
    SasToken(SecretString),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConnectionStringError {
    #[error("the connection string is empty")]
    Empty,
    #[error("the connection string has no Endpoint parameter")]
    MissingEndpoint,
    #[error("Endpoint must be a valid namespace URI without URL credentials")]
    InvalidEndpoint,
    #[error(
        "the connection string has no credentials; expected SharedAccessKeyName and \
         SharedAccessKey, or SharedAccessSignature"
    )]
    MissingCredentials,
    #[error("SharedAccessKeyName and SharedAccessKey must both be present")]
    IncompleteSasKey,
    #[error("UseDevelopmentEmulator requires a loopback sb:// endpoint")]
    NonLocalEmulatorEndpoint,
    #[error("ManagementEndpoint requires UseDevelopmentEmulator=true and a loopback HTTP URL")]
    InvalidManagementEndpoint,
}

/// A parsed Service Bus (or Event Hubs / Relay / Notification Hubs) namespace
/// connection string.
#[derive(Debug, Clone)]
pub struct NamespaceConnection {
    /// The `sb://` endpoint, normalized.
    pub endpoint: Url,
    /// Host name, e.g. `contoso.servicebus.windows.net`.
    pub fully_qualified_namespace: String,
    /// First host label, e.g. `contoso`.
    pub namespace: String,
    pub credential: Credential,
    /// Present when the connection string is scoped to a single entity.
    pub entity_path: Option<String>,
    pub transport: TransportType,
    /// `UseDevelopmentEmulator=true` (local Service Bus emulator).
    pub use_development_emulator: bool,
    /// Optional HTTP management base for a local emulator, independent of its AMQP address.
    management_endpoint: Option<Url>,
    /// Non-fatal issues found while parsing (unknown or legacy parameters).
    pub warnings: Vec<String>,
    /// The original string, needed verbatim for AMQP client crates.
    raw: SecretString,
}

impl NamespaceConnection {
    /// Parse a connection string of the form
    /// `Endpoint=sb://ns.servicebus.windows.net/;SharedAccessKeyName=...;SharedAccessKey=...`.
    pub fn parse(input: &str) -> Result<Self, ConnectionStringError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(ConnectionStringError::Empty);
        }

        let mut endpoint_raw: Option<String> = None;
        let mut key_name: Option<String> = None;
        let mut key: Option<String> = None;
        let mut sas_token: Option<String> = None;
        let mut entity_path: Option<String> = None;
        let mut transport = TransportType::default();
        let mut use_development_emulator = false;
        let mut management_endpoint = None;
        let mut warnings = Vec::new();

        for part in trimmed.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            // Split at the first '=' only: values are frequently base64 and
            // end in '=' padding.
            let Some((raw_key, value)) = part.split_once('=') else {
                warnings.push("ignoring a malformed connection-string parameter".into());
                continue;
            };
            let value = value.trim();
            match raw_key.trim().to_ascii_lowercase().as_str() {
                "endpoint" => endpoint_raw = Some(value.to_owned()),
                "sharedaccesskeyname" => key_name = Some(value.to_owned()),
                "sharedaccesskey" => key = Some(value.to_owned()),
                "sharedaccesssignature" => sas_token = Some(value.to_owned()),
                "entitypath" => entity_path = Some(value.to_owned()),
                "transporttype" => {
                    transport = match value.to_ascii_lowercase().as_str() {
                        "amqp" => TransportType::AmqpTcp,
                        "amqpwebsockets" => TransportType::AmqpWebSockets,
                        // Match the classic .NET clients' Enum.TryParse
                        // leniency: legacy (NetMessaging) or unknown transports
                        // fall back to AMQP with a warning instead of failing.
                        "netmessaging" => {
                            warnings.push(
                                "legacy transport type 'netmessaging' is not supported; using AMQP"
                                    .into(),
                            );
                            TransportType::AmqpTcp
                        }
                        _ => {
                            warnings.push("unrecognized transport type; using AMQP".into());
                            TransportType::AmqpTcp
                        }
                    };
                }
                "usedevelopmentemulator" => {
                    use_development_emulator = value.eq_ignore_ascii_case("true");
                }
                "managementendpoint" => management_endpoint = Some(value),
                // Parameters for the long-dead "Service Bus for Windows Server".
                "stsendpoint" | "runtimeport" | "managementport" | "windowsdomain"
                | "windowsusername" | "windowspassword" => {
                    warnings.push(format!(
                        "ignoring legacy on-premises parameter '{}'",
                        raw_key.trim()
                    ));
                }
                _ => warnings.push("ignoring an unknown connection-string parameter".into()),
            }
        }

        let endpoint = parse_broker_endpoint(endpoint_raw, use_development_emulator)?;
        let management_endpoint = management_endpoint
            .map(|value| parse_management_endpoint(value, use_development_emulator))
            .transpose()?;
        let fully_qualified_namespace = endpoint
            .host_str()
            .ok_or(ConnectionStringError::InvalidEndpoint)?
            .to_owned();
        let namespace = fully_qualified_namespace
            .split('.')
            .next()
            .unwrap_or(&fully_qualified_namespace)
            .to_owned();

        let credential = match (key_name, key, sas_token) {
            (Some(name), Some(key), _) if !name.is_empty() && !key.is_empty() => {
                Credential::SasKey {
                    key_name: name,
                    key: SecretString::new(key),
                }
            }
            (Some(_), _, None) | (_, Some(_), None) => {
                return Err(ConnectionStringError::IncompleteSasKey);
            }
            (_, _, Some(token)) if !token.is_empty() => {
                Credential::SasToken(SecretString::new(token))
            }
            _ => return Err(ConnectionStringError::MissingCredentials),
        };

        Ok(Self {
            endpoint,
            fully_qualified_namespace,
            namespace,
            credential,
            entity_path,
            transport,
            use_development_emulator,
            management_endpoint,
            warnings,
            raw: SecretString::from(trimmed),
        })
    }

    /// The original connection string, for AMQP clients that consume it verbatim.
    #[must_use]
    pub fn raw(&self) -> &SecretString {
        &self.raw
    }

    /// Whether both connection strings point to the same namespace and entity.
    pub(crate) fn same_target(&self, other: &Self) -> bool {
        fn endpoint_path(endpoint: &Url) -> &str {
            match endpoint.path() {
                "" => "/",
                path => path,
            }
        }
        self.fully_qualified_namespace
            .eq_ignore_ascii_case(&other.fully_qualified_namespace)
            && self.endpoint.scheme() == other.endpoint.scheme()
            && self.endpoint.port() == other.endpoint.port()
            && endpoint_path(&self.endpoint) == endpoint_path(&other.endpoint)
            && self.endpoint.query() == other.endpoint.query()
            && self.endpoint.fragment() == other.endpoint.fragment()
            && self.entity_path == other.entity_path
            && self.use_development_emulator == other.use_development_emulator
            && self.management_endpoint == other.management_endpoint
    }

    /// Base URL for the ATOM management REST API (`sb://` → `https://`).
    ///
    /// The local development emulator serves its management API over plain
    /// HTTP; real namespaces are always HTTPS.
    #[must_use]
    pub fn https_base(&self) -> Url {
        if let Some(endpoint) = &self.management_endpoint {
            return endpoint.clone();
        }
        let scheme = if self.use_development_emulator {
            "http"
        } else {
            "https"
        };
        let host = &self.fully_qualified_namespace;
        let base = match self.endpoint.port() {
            Some(port) => format!("{scheme}://{host}:{port}/"),
            None => format!("{scheme}://{host}/"),
        };
        Url::parse(&base).expect("scheme and validated host always form a valid URL")
    }
}

fn parse_broker_endpoint(
    value: Option<String>,
    use_development_emulator: bool,
) -> Result<Url, ConnectionStringError> {
    let value = value.ok_or(ConnectionStringError::MissingEndpoint)?;
    // Endpoints without a scheme get "sb://", like the .NET clients.
    let value = if value.contains("://") {
        value
    } else {
        format!("sb://{value}")
    };
    let endpoint = Url::parse(&value).map_err(|_| ConnectionStringError::InvalidEndpoint)?;
    if !endpoint.username().is_empty() || endpoint.password().is_some() {
        return Err(ConnectionStringError::InvalidEndpoint);
    }
    if use_development_emulator && !(endpoint.scheme() == "sb" && is_loopback(&endpoint)) {
        return Err(ConnectionStringError::NonLocalEmulatorEndpoint);
    }
    Ok(endpoint)
}

fn is_loopback(url: &Url) -> bool {
    // `sb:` is not a special URL scheme, so an IPv4 address may parse as a domain.
    match url.host() {
        Some(Host::Domain(host)) => {
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::Ipv4Addr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn parse_management_endpoint(
    value: &str,
    use_development_emulator: bool,
) -> Result<Url, ConnectionStringError> {
    let mut url =
        Url::parse(value).map_err(|_| ConnectionStringError::InvalidManagementEndpoint)?;
    if !use_development_emulator
        || url.scheme() != "http"
        || !is_loopback(&url)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ConnectionStringError::InvalidManagementEndpoint);
    }
    if !url.path().ends_with('/') {
        url.path_segments_mut()
            .map_err(|()| ConnectionStringError::InvalidManagementEndpoint)?
            .push("");
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "Endpoint=sb://contoso.servicebus.windows.net/;\
        SharedAccessKeyName=RootManageSharedAccessKey;SharedAccessKey=abc123def456==";

    #[test]
    fn entra_endpoint_normalizes_and_rejects_entity_or_credential_urls() {
        for input in [
            "contoso.servicebus.windows.net",
            "sb://contoso.servicebus.windows.net/",
            "https://contoso.servicebus.windows.net/",
        ] {
            assert_eq!(
                namespace_endpoint(input).unwrap().as_str(),
                "sb://contoso.servicebus.windows.net/"
            );
        }
        for input in [
            "",
            "localhost",
            "https://user:secret@contoso.servicebus.windows.net",
            "sb://contoso.servicebus.windows.net/orders",
            "sb://contoso.servicebus.windows.net/?token=secret",
            "http://contoso.servicebus.windows.net",
            "sb://contoso.servicebus.windows.net:5671/",
            "sb://arbitrary.example.com/",
            "sb://servicebus.windows.net/",
            "sb://contoso.servicebus.windows.net.attacker.example/",
        ] {
            assert!(namespace_endpoint(input).is_err(), "accepted {input}");
        }
    }

    #[test]
    fn parses_standard_sas_connection_string() {
        let conn = NamespaceConnection::parse(FULL).unwrap();
        assert_eq!(
            conn.fully_qualified_namespace,
            "contoso.servicebus.windows.net"
        );
        assert_eq!(conn.namespace, "contoso");
        assert_eq!(conn.transport, TransportType::AmqpTcp);
        assert!(conn.entity_path.is_none());
        assert_eq!(conn.warnings.len(), 0);
        let Credential::SasKey { key_name, key } = &conn.credential else {
            panic!("expected SasKey credential");
        };
        assert_eq!(key_name, "RootManageSharedAccessKey");
        // The '=' padding after the first '=' must be preserved.
        assert_eq!(key.expose(), "abc123def456==");
    }

    #[test]
    fn keys_are_case_insensitive_and_entity_path_is_kept() {
        let conn = NamespaceConnection::parse(
            "ENDPOINT=sb://c.servicebus.windows.net;sharedaccesskeyname=n;\
             SHAREDACCESSKEY=k;EntityPath=orders;TransportType=AmqpWebSockets",
        )
        .unwrap();
        assert_eq!(conn.entity_path.as_deref(), Some("orders"));
        assert_eq!(conn.transport, TransportType::AmqpWebSockets);
    }

    #[test]
    fn missing_scheme_gets_sb_prefix() {
        let conn = NamespaceConnection::parse(
            "Endpoint=contoso.servicebus.windows.net;SharedAccessKeyName=n;SharedAccessKey=k",
        )
        .unwrap();
        assert_eq!(conn.endpoint.scheme(), "sb");
        assert_eq!(conn.namespace, "contoso");
    }

    #[test]
    fn presigned_sas_token_is_accepted() {
        let conn = NamespaceConnection::parse(
            "Endpoint=sb://c.servicebus.windows.net/;\
             SharedAccessSignature=SharedAccessSignature sr=x&sig=y&se=1&skn=n",
        )
        .unwrap();
        assert!(matches!(conn.credential, Credential::SasToken(_)));
    }

    #[test]
    fn net_messaging_transport_falls_back_to_amqp_with_warning() {
        let conn = NamespaceConnection::parse(
            "Endpoint=sb://c.servicebus.windows.net/;SharedAccessKeyName=n;\
             SharedAccessKey=k;TransportType=NetMessaging",
        )
        .unwrap();
        assert_eq!(conn.transport, TransportType::AmqpTcp);
        assert_eq!(conn.warnings.len(), 1);
        assert!(conn.warnings[0].contains("netmessaging"));
    }

    #[test]
    fn missing_endpoint_is_rejected() {
        let err =
            NamespaceConnection::parse("SharedAccessKeyName=n;SharedAccessKey=k").unwrap_err();
        assert_eq!(err, ConnectionStringError::MissingEndpoint);
    }

    #[test]
    fn key_name_without_key_is_rejected() {
        let err = NamespaceConnection::parse(
            "Endpoint=sb://c.servicebus.windows.net/;SharedAccessKeyName=n",
        )
        .unwrap_err();
        assert_eq!(err, ConnectionStringError::IncompleteSasKey);
    }

    #[test]
    fn no_credentials_is_rejected() {
        let err =
            NamespaceConnection::parse("Endpoint=sb://c.servicebus.windows.net/").unwrap_err();
        assert_eq!(err, ConnectionStringError::MissingCredentials);
    }

    #[test]
    fn legacy_and_unknown_parameters_produce_warnings() {
        let conn = NamespaceConnection::parse(
            "Endpoint=sb://c.servicebus.windows.net/;SharedAccessKeyName=n;SharedAccessKey=k;\
             StsEndpoint=https://x;RuntimePort=1;Frobnicate=y",
        )
        .unwrap();
        assert_eq!(conn.warnings.len(), 3);
    }

    #[test]
    fn malformed_connection_parameters_do_not_leak_into_warnings() {
        let conn = NamespaceConnection::parse(&format!(
            "{FULL};fixture-secret-fragment;fixture-secret-fragment==;TransportType=fixture-secret-fragment"
        ))
        .unwrap();
        assert_eq!(conn.warnings.len(), 3);
        assert!(!format!("{conn:?}").contains("fixture-secret-fragment"));
    }

    #[test]
    fn https_base_maps_sb_to_https() {
        let conn = NamespaceConnection::parse(FULL).unwrap();
        assert_eq!(
            conn.https_base().as_str(),
            "https://contoso.servicebus.windows.net/"
        );
    }

    #[test]
    fn emulator_uses_http_management_base() {
        let conn = NamespaceConnection::parse(
            "Endpoint=sb://localhost;SharedAccessKeyName=n;SharedAccessKey=k;\
             UseDevelopmentEmulator=true",
        )
        .unwrap();
        assert!(conn.use_development_emulator);
        assert_eq!(conn.https_base().as_str(), "http://localhost/");
    }

    #[test]
    fn emulator_preserves_separate_management_path_and_broker_port() {
        let conn = NamespaceConnection::parse(
            "Endpoint=sb://127.0.0.1:5673;SharedAccessKeyName=n;SharedAccessKey=k;\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://127.0.0.1:4577/devstoreaccount1-servicebus",
        )
        .unwrap();
        assert_eq!(conn.endpoint.port(), Some(5673));
        assert_eq!(
            conn.https_base().as_str(),
            "http://127.0.0.1:4577/devstoreaccount1-servicebus/"
        );
    }

    #[test]
    fn plain_emulator_endpoints_must_be_loopback_and_explicitly_enabled() {
        assert_eq!(
            NamespaceConnection::parse(&format!("{FULL};UseDevelopmentEmulator=true")).unwrap_err(),
            ConnectionStringError::NonLocalEmulatorEndpoint
        );
        assert_eq!(
            NamespaceConnection::parse(&format!(
                "{FULL};ManagementEndpoint=http://127.0.0.1:4577/"
            ))
            .unwrap_err(),
            ConnectionStringError::InvalidManagementEndpoint
        );
        assert_eq!(
            NamespaceConnection::parse(
                "Endpoint=sb://localhost;SharedAccessKeyName=n;SharedAccessKey=k;\
                 UseDevelopmentEmulator=true;ManagementEndpoint=http://example.com/"
            )
            .unwrap_err(),
            ConnectionStringError::InvalidManagementEndpoint
        );
    }
}
