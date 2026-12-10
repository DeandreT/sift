use super::ConnectionStringError;
use url::Url;

/// Service Bus namespace suffix and Entra authority for a supported Azure cloud.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AzureCloud {
    #[default]
    Public,
    UsGovernment,
    China,
}

impl AzureCloud {
    pub const ALL: [Self; 3] = [Self::Public, Self::UsGovernment, Self::China];
    /// The Service Bus OAuth resource is shared by all three Azure clouds.
    pub const SERVICE_BUS_SCOPE: &str = "https://servicebus.azure.net/.default";

    pub const fn label(self) -> &'static str {
        match self {
            Self::Public => "Azure public",
            Self::UsGovernment => "Azure US Government",
            Self::China => "Azure China",
        }
    }

    pub const fn namespace_suffix(self) -> &'static str {
        match self {
            Self::Public => ".servicebus.windows.net",
            Self::UsGovernment => ".servicebus.usgovcloudapi.net",
            Self::China => ".servicebus.chinacloudapi.cn",
        }
    }

    pub const fn authority(self) -> &'static str {
        match self {
            Self::Public => "https://login.microsoftonline.com",
            Self::UsGovernment => "https://login.microsoftonline.us",
            Self::China => "https://login.partner.microsoftonline.cn",
        }
    }

    pub const fn cli_name(self) -> &'static str {
        match self {
            Self::Public => "AzureCloud",
            Self::UsGovernment => "AzureUSGovernment",
            Self::China => "AzureChinaCloud",
        }
    }

    pub fn from_host(host: &str) -> Option<Self> {
        let host = host.to_ascii_lowercase();
        Self::ALL.into_iter().find(|cloud| {
            host.strip_suffix(cloud.namespace_suffix())
                .is_some_and(|name| {
                    name.len() <= 63
                        && name
                            .as_bytes()
                            .first()
                            .is_some_and(u8::is_ascii_alphanumeric)
                        && name
                            .as_bytes()
                            .last()
                            .is_some_and(u8::is_ascii_alphanumeric)
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                })
        })
    }
}

/// Normalize a namespace host for Entra profiles with no explicit cloud.
pub fn namespace_endpoint(input: &str) -> Result<Url, String> {
    entra_endpoint(input, None).map(|(endpoint, _)| endpoint)
}

/// Validate the host and any explicit cloud before acquiring credentials.
pub fn entra_endpoint(input: &str, cloud: Option<AzureCloud>) -> Result<(Url, AzureCloud), String> {
    let input = input.trim();
    let (scheme, host) = input.split_once("://").unwrap_or(("sb", input));
    let host = host.strip_suffix('/').unwrap_or(host).to_ascii_lowercase();
    if !matches!(scheme.to_ascii_lowercase().as_str(), "sb" | "https")
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
    {
        return Err(
            "Enter the namespace host only, for example orders.servicebus.windows.net.".into(),
        );
    }
    let actual = AzureCloud::from_host(&host)
        .ok_or_else(|| "Enter a supported Azure Service Bus namespace host.".to_owned())?;
    if cloud.is_some_and(|expected| expected != actual) {
        return Err("The namespace host does not match the selected Azure cloud.".into());
    }
    let endpoint =
        Url::parse(&format!("sb://{host}/")).map_err(|_| "Invalid namespace host.".to_owned())?;
    Ok((endpoint, actual))
}

/// Explicit messaging destination. This scope never grants access to namespace management.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DataScope {
    Queue { name: String },
    Topic { name: String },
    Subscription { topic: String, name: String },
}

impl DataScope {
    pub fn validate(&self) -> Result<(), ConnectionStringError> {
        let valid_entity = |name: &str| {
            valid_name(name, 260) && !name.to_ascii_lowercase().contains("/subscriptions/")
        };
        let valid = match self {
            Self::Queue { name } | Self::Topic { name } => valid_entity(name),
            Self::Subscription { topic, name } => {
                valid_entity(topic) && !name.contains('/') && valid_name(name, 50)
            }
        };
        if valid {
            Ok(())
        } else {
            Err(ConnectionStringError::InvalidEntityPath)
        }
    }

    pub(super) fn from_sas_path(path: &str, topic: bool) -> Result<Self, ConnectionStringError> {
        const SUBSCRIPTIONS: &str = "/subscriptions/";
        let lower = path.to_ascii_lowercase();
        let scope = if let Some(index) = lower.find(SUBSCRIPTIONS) {
            Self::Subscription {
                topic: path[..index].to_owned(),
                name: path[index + SUBSCRIPTIONS.len()..].to_owned(),
            }
        } else if lower.ends_with("/subscriptions") {
            return Err(ConnectionStringError::InvalidEntityPath);
        } else if topic {
            Self::Topic {
                name: path.to_owned(),
            }
        } else {
            Self::Queue {
                name: path.to_owned(),
            }
        };
        scope.validate()?;
        Ok(scope)
    }
}

fn valid_name(name: &str, max: usize) -> bool {
    name.len() <= max
        && name.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        })
}

impl std::fmt::Display for DataScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Queue { name } | Self::Topic { name } => f.write_str(name),
            Self::Subscription { topic, name } => write!(f, "{topic}/subscriptions/{name}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entra_cloud_requires_a_matching_unambiguous_host() {
        for (cloud, host, authority) in [
            (
                AzureCloud::Public,
                "orders.servicebus.windows.net",
                "https://login.microsoftonline.com",
            ),
            (
                AzureCloud::UsGovernment,
                "orders.servicebus.usgovcloudapi.net",
                "https://login.microsoftonline.us",
            ),
            (
                AzureCloud::China,
                "orders.servicebus.chinacloudapi.cn",
                "https://login.partner.microsoftonline.cn",
            ),
        ] {
            assert_eq!(entra_endpoint(host, None).unwrap().1, cloud);
            assert_eq!(cloud.authority(), authority);
            for candidate in AzureCloud::ALL {
                assert_eq!(
                    entra_endpoint(host, Some(candidate)).is_ok(),
                    cloud == candidate
                );
            }
            for value in [
                format!("https://{host}/somewhere/.."),
                format!("https://{host}:443/"),
                format!("https://@{host}/"),
                format!("https://{host}.example/"),
            ] {
                assert!(entra_endpoint(&value, Some(cloud)).is_err());
            }
        }
    }
}
