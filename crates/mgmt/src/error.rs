//! Error type for management API calls, mapping HTTP statuses to the
//! conditions users actually need to distinguish.

#[cfg(not(target_arch = "wasm32"))]
use reqwest::StatusCode;

#[derive(Debug, thiserror::Error)]
pub enum MgmtError {
    #[error(
        "unauthorized: check the SAS key or credential (clock skew also invalidates SAS tokens)"
    )]
    Unauthorized { detail: String },
    #[error(
        "forbidden: the credential lacks management permissions; use a SAS policy with Manage rights or the Azure Service Bus Data Owner role for Entra ID"
    )]
    Forbidden { detail: String },
    #[error("authentication failed: {0}")]
    Authentication(String),
    #[error("'{path}' was not found")]
    NotFound { path: String },
    #[error("conflict: the entity already exists or a conflicting operation is in progress")]
    Conflict { detail: String },
    #[error("the entity revision changed")]
    StaleRevision,
    #[error("the service did not provide a strong entity revision")]
    RevisionUnavailable,
    #[error("the service does not provide atomic replacement of existing rules")]
    RuleReplacementUnavailable,
    #[error("the service creates a default rule before import can set its custom filter or action")]
    InitialRuleUnavailable,
    #[error("the request was rejected as invalid: {detail}")]
    BadRequest { detail: String },
    #[error("the service is throttling requests; retry later")]
    Throttled { detail: String },
    #[error("the service returned HTTP {status}: {detail}")]
    Server { status: u16, detail: String },
    #[cfg(not(target_arch = "wasm32"))]
    #[error("request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[cfg(target_arch = "wasm32")]
    #[error("request failed: {0}")]
    Http(String),
    #[error("could not parse the service response: {0}")]
    Xml(String),
    #[error("invalid management URL: {0}")]
    Url(#[from] url::ParseError),
}

impl MgmtError {
    /// Map a non-success HTTP response to an error. `detail` is the raw
    /// response body (the service returns an XML `<Error>` document).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn from_status(status: StatusCode, path: &str, detail: String) -> Self {
        match status {
            StatusCode::UNAUTHORIZED => Self::Unauthorized { detail },
            StatusCode::FORBIDDEN => Self::Forbidden { detail },
            StatusCode::NOT_FOUND => Self::NotFound {
                path: path.to_owned(),
            },
            StatusCode::CONFLICT => Self::Conflict { detail },
            StatusCode::PRECONDITION_FAILED => Self::StaleRevision,
            StatusCode::BAD_REQUEST => Self::BadRequest { detail },
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                Self::Throttled { detail }
            }
            other => Self::Server {
                status: other.as_u16(),
                detail,
            },
        }
    }

    /// Whether retrying the same request may succeed.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Throttled { .. } => true,
            Self::Server { status, .. } => *status >= 500,
            #[cfg(not(target_arch = "wasm32"))]
            Self::Http(e) => e.is_timeout() || e.is_connect(),
            #[cfg(target_arch = "wasm32")]
            Self::Http(_) => false,
            _ => false,
        }
    }
}
