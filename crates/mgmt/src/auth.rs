//! Shared Entra credentials for management and AMQP. Azure CLI owns its
//! sign-in data; service principals use a secret from Sift's credential store.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use azure_core::credentials::{AccessToken, TokenCredential, TokenRequestOptions};
use azure_core::error::ErrorKind;
use azure_identity::{
    AzureCliCredential, AzureCliCredentialOptions, ClientSecretCredential,
    ClientSecretCredentialOptions, TokenCredentialOptions,
};
use sift_core::connection::AzureCloud;
use sift_core::secrets::SecretString;
use tokio::sync::Mutex;

pub const SERVICE_BUS_SCOPE: &str = AzureCloud::SERVICE_BUS_SCOPE;
pub const SIGN_IN_HELP: &str = "Microsoft Entra ID sign-in is required. Install Azure CLI 2.54 or newer, then choose Sign in in the connection dialog.";
pub const PRINCIPAL_HELP: &str = "Could not acquire a Service Bus token. Check the service principal's tenant, client ID, and secret in the selected Azure cloud.";
const TOKEN_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct CliExecutor {
    timeout: Duration,
}

#[async_trait::async_trait]
impl azure_core::process::Executor for CliExecutor {
    async fn run(&self, program: &OsStr, args: &[&OsStr]) -> std::io::Result<Output> {
        #[cfg(windows)]
        let mut command = {
            let _ = program;
            let mut command = windows_cli_shell()?;
            command.creation_flags(0x0800_0000);
            command
        };
        #[cfg(not(windows))]
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null());
        tokio::time::timeout(self.timeout, command.output())
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Azure credential request timed out",
                )
            })?
    }
}

#[cfg(windows)]
fn windows_cli_shell() -> std::io::Result<tokio::process::Command> {
    use std::path::PathBuf;
    let root = std::env::var_os("SYSTEMROOT")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Windows system directory unavailable",
            )
        })?;
    let mut command = tokio::process::Command::new(root.join("System32").join("cmd.exe"));
    command
        .current_dir(root)
        .arg("/D")
        .env("NoDefaultCurrentDirectoryInExePath", "1");
    Ok(command)
}

/// Start an explicit Azure CLI command without resolving `az.cmd` from the
/// directory from which Sift was launched.
pub fn azure_cli_command() -> std::io::Result<tokio::process::Command> {
    #[cfg(windows)]
    {
        let mut command = windows_cli_shell()?;
        command.args(["/C", "az"]);
        Ok(command)
    }
    #[cfg(not(windows))]
    Ok(tokio::process::Command::new("az"))
}

/// Reject tenant values that cannot be passed safely to Azure CLI.
pub fn validate_tenant(tenant: Option<&str>) -> Result<(), String> {
    if tenant.is_some_and(|value| {
        value.is_empty()
            || !value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    }) {
        return Err("Enter a tenant ID or tenant domain.".into());
    }
    Ok(())
}

pub fn azure_cli(tenant_id: Option<String>) -> azure_core::Result<Arc<dyn TokenCredential>> {
    validate_tenant(tenant_id.as_deref())
        .map_err(|message| azure_core::Error::message(ErrorKind::Credential, message))?;
    let mut options = AzureCliCredentialOptions::default();
    options.tenant_id = tenant_id;
    options.executor = Some(Arc::new(CliExecutor {
        timeout: TOKEN_WAIT,
    }));
    let source = AzureCliCredential::new(Some(options))?;
    Ok(Arc::new(CachedCredential::new(source)))
}

/// Sift never switches the user's global CLI cloud or accepts arbitrary hosts.
pub async fn check_cli_cloud(cloud: AzureCloud) -> Result<(), String> {
    use azure_core::process::Executor as _;
    #[cfg(windows)]
    let (program, args) = (
        "cmd",
        &["/C", "az cloud show --output json --only-show-errors"][..],
    );
    #[cfg(not(windows))]
    let (program, args) = (
        "az",
        &["cloud", "show", "--output", "json", "--only-show-errors"][..],
    );
    let output = CliExecutor {
        timeout: TOKEN_WAIT,
    }
    .run(
        OsStr::new(program),
        &args.iter().map(OsStr::new).collect::<Vec<_>>(),
    )
    .await
    .map_err(|_| SIGN_IN_HELP.to_owned())?;
    if !output.status.success() {
        return Err(SIGN_IN_HELP.to_owned());
    }
    if !cli_cloud_matches(cloud, &output.stdout) {
        return Err(format!(
            "Azure CLI is not using the expected {} authority. Select {} in Azure CLI and sign in again.",
            cloud.label(),
            cloud.cli_name(),
        ));
    }
    Ok(())
}

fn cli_cloud_matches(cloud: AzureCloud, output: &[u8]) -> bool {
    let Ok(description) = serde_json::from_slice::<serde_json::Value>(output) else {
        return false;
    };
    description["name"].as_str() == Some(cloud.cli_name())
        && description["endpoints"]["activeDirectory"]
            .as_str()
            .is_some_and(|authority| {
                let authority = authority.strip_suffix('/').unwrap_or(authority);
                authority == cloud.authority()
                    || (cloud == AzureCloud::China && authority == "https://login.chinacloudapi.cn")
            })
}

#[derive(Debug)]
struct CloudCli {
    source: Arc<dyn TokenCredential>,
    cloud: AzureCloud,
}

#[async_trait::async_trait]
impl TokenCredential for CloudCli {
    async fn get_token(
        &self,
        scopes: &[&str],
        options: Option<TokenRequestOptions>,
    ) -> azure_core::Result<AccessToken> {
        check_cli_cloud(self.cloud)
            .await
            .map_err(credential_error)?;
        let token = self.source.get_token(scopes, options).await?;
        check_cli_cloud(self.cloud)
            .await
            .map_err(credential_error)?;
        Ok(token)
    }
}

pub fn cloud_cli(
    tenant_id: Option<String>,
    cloud: AzureCloud,
) -> azure_core::Result<Arc<dyn TokenCredential>> {
    Ok(Arc::new(CachedCredential::with_policy(
        Arc::new(CloudCli {
            source: azure_cli(tenant_id)?,
            cloud,
        }),
        SIGN_IN_HELP,
        true,
    )))
}

pub fn service_principal(
    cloud: AzureCloud,
    tenant: &str,
    client_id: String,
    secret: &SecretString,
) -> azure_core::Result<Arc<dyn TokenCredential>> {
    service_principal_at(cloud.authority(), tenant, client_id, secret)
}

fn service_principal_at(
    authority: &str,
    tenant: &str,
    client_id: String,
    secret: &SecretString,
) -> azure_core::Result<Arc<dyn TokenCredential>> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TOKEN_WAIT)
        .build()
        .map_err(|_| credential_error(PRINCIPAL_HELP))?;
    let http: Arc<dyn azure_core::http::HttpClient> = Arc::new(http);
    let mut credential_options = TokenCredentialOptions::from(http);
    credential_options.set_authority_host(authority.to_owned());
    let source = ClientSecretCredential::new(
        tenant,
        client_id,
        secret.expose().to_owned().into(),
        Some(ClientSecretCredentialOptions { credential_options }),
    )
    .map_err(|_| credential_error(PRINCIPAL_HELP))?;
    Ok(Arc::new(CachedCredential::with_policy(
        source,
        PRINCIPAL_HELP,
        true,
    )))
}

fn credential_error(message: impl Into<std::borrow::Cow<'static, str>>) -> azure_core::Error {
    azure_core::Error::message(ErrorKind::Credential, message)
}

/// Serialize refreshes and reuse a token until two minutes before expiration.
/// Errors from external tools are replaced with a safe sign-in instruction.
pub struct CachedCredential {
    source: Arc<dyn TokenCredential>,
    tokens: Mutex<HashMap<Vec<String>, AccessToken>>,
    failure_help: &'static str,
    service_bus_only: bool,
}

impl std::fmt::Debug for CachedCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CachedCredential(<redacted>)")
    }
}

impl CachedCredential {
    #[must_use]
    pub fn new(source: Arc<dyn TokenCredential>) -> Self {
        Self::with_policy(source, SIGN_IN_HELP, false)
    }

    fn with_policy(
        source: Arc<dyn TokenCredential>,
        failure_help: &'static str,
        service_bus_only: bool,
    ) -> Self {
        Self {
            source,
            tokens: Mutex::new(HashMap::new()),
            failure_help,
            service_bus_only,
        }
    }
}

#[async_trait::async_trait]
impl TokenCredential for CachedCredential {
    async fn get_token(
        &self,
        scopes: &[&str],
        options: Option<TokenRequestOptions>,
    ) -> azure_core::Result<AccessToken> {
        if self.service_bus_only && scopes != [SERVICE_BUS_SCOPE] {
            return Err(credential_error(
                "Unexpected token resource; only the Azure Service Bus scope is allowed.",
            ));
        }
        let key: Vec<String> = scopes.iter().map(|scope| (*scope).to_owned()).collect();
        let mut tokens = self.tokens.lock().await;
        let threshold = time::OffsetDateTime::now_utc() + time::Duration::minutes(2);
        if let Some(token) = tokens
            .get(&key)
            .filter(|token| token.expires_on > threshold)
        {
            return Ok(token.clone());
        }
        let token = tokio::time::timeout(TOKEN_WAIT, self.source.get_token(scopes, options))
            .await
            .map_err(|_| credential_error("The Service Bus token request timed out."))?
            .map_err(|_| credential_error(self.failure_help))?;
        let value = token.token.secret();
        if token.expires_on <= time::OffsetDateTime::now_utc()
            || value.is_empty()
            || !value.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(credential_error(self.failure_help));
        }
        tokens.insert(key, token.clone());
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn hung_credential_process_is_bounded() {
        use azure_core::process::Executor;
        let executor = CliExecutor {
            timeout: Duration::from_millis(25),
        };
        let result = executor.run(OsStr::new("sleep"), &[OsStr::new("5")]).await;
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn validates_tenant_arguments() {
        assert!(validate_tenant(None).is_ok());
        assert!(validate_tenant(Some("contoso.onmicrosoft.com")).is_ok());
        for value in ["", "-tenant && malicious", "tenant/id", "tenant\nvalue"] {
            assert!(validate_tenant(Some(value)).is_err());
        }
    }

    #[test]
    fn cli_cloud_names_and_authorities_must_both_match() {
        let output = |name: &str, authority: &str| {
            serde_json::to_vec(&serde_json::json!({
                "name": name,
                "endpoints": {"activeDirectory": authority},
            }))
            .unwrap()
        };
        for cloud in AzureCloud::ALL {
            assert!(cli_cloud_matches(
                cloud,
                &output(cloud.cli_name(), &format!("{}/", cloud.authority()))
            ));
            for other in AzureCloud::ALL.into_iter().filter(|other| *other != cloud) {
                assert!(!cli_cloud_matches(
                    cloud,
                    &output(cloud.cli_name(), other.authority())
                ));
                assert!(!cli_cloud_matches(
                    cloud,
                    &output(other.cli_name(), cloud.authority())
                ));
            }
        }
        assert!(cli_cloud_matches(
            AzureCloud::China,
            &output("AzureChinaCloud", "https://login.chinacloudapi.cn")
        ));
        assert!(!cli_cloud_matches(
            AzureCloud::Public,
            &output("AzureCloud", "https://login.microsoftonline.com.example")
        ));
    }
}

#[cfg(test)]
#[path = "auth_token_tests.rs"]
mod token_tests;
