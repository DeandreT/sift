//! Confirmation rules shared by the desktop and headless writers.

use crate::config::ProfileEnvironment;

#[must_use]
pub const fn is_production(environment: Option<ProfileEnvironment>) -> bool {
    matches!(environment, Some(ProfileEnvironment::Prod))
}

/// Match the entity name using the desktop's typed confirmation rules.
#[must_use]
pub fn matches_typed_name(actual_name: &str, typed_name: &str) -> bool {
    !actual_name.trim().is_empty() && typed_name.trim().eq_ignore_ascii_case(actual_name)
}

/// Fill this from the resolved live endpoint and this operation's own input.
/// Callers must verify profile identity, connection generation, and entity path
/// before using it. The typed name is confirmation, never a routing key.
#[derive(Debug, Clone, Copy)]
pub struct WriteEndpoint<'a> {
    pub actual_name: &'a str,
    pub environment: Option<ProfileEnvironment>,
    pub typed_name: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    #[error("Applying a write requires explicit approval.")]
    ApplyRequired,
    #[error("A write requires a resolved source or destination.")]
    MissingEndpoint,
    #[error("The resolved source has no entity name.")]
    InvalidSource,
    #[error("The resolved destination has no entity name.")]
    InvalidDestination,
    #[error("Type the entity name to confirm the Production source.")]
    ConfirmSource,
    #[error("Type the entity name to confirm the Production destination.")]
    ConfirmDestination,
}

/// Check each participating endpoint before a mutation such as Receive,
/// Publish or Complete. Preview paths must never call a mutating operation.
pub fn authorize_apply(
    explicit_apply: bool,
    source: Option<WriteEndpoint<'_>>,
    destination: Option<WriteEndpoint<'_>>,
) -> Result<(), ApplyError> {
    if !explicit_apply {
        return Err(ApplyError::ApplyRequired);
    }
    if source.is_none() && destination.is_none() {
        return Err(ApplyError::MissingEndpoint);
    }

    for (endpoint, invalid, unconfirmed) in [
        (source, ApplyError::InvalidSource, ApplyError::ConfirmSource),
        (
            destination,
            ApplyError::InvalidDestination,
            ApplyError::ConfirmDestination,
        ),
    ] {
        let Some(endpoint) = endpoint else { continue };
        if endpoint.actual_name.trim().is_empty() {
            return Err(invalid);
        }
        if is_production(endpoint.environment)
            && !endpoint
                .typed_name
                .is_some_and(|typed| matches_typed_name(endpoint.actual_name, typed))
        {
            return Err(unconfirmed);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_rechecks_both_production_names_independently() {
        let source = WriteEndpoint {
            actual_name: "failed-orders",
            environment: Some(ProfileEnvironment::Prod),
            typed_name: Some(" FAILED-ORDERS "),
        };
        let destination = WriteEndpoint {
            actual_name: "repair-topic",
            environment: Some(ProfileEnvironment::Prod),
            typed_name: Some("repair-topic"),
        };
        assert_eq!(
            authorize_apply(false, Some(source), Some(destination)),
            Err(ApplyError::ApplyRequired)
        );
        assert_eq!(
            authorize_apply(true, Some(source), Some(destination)),
            Ok(())
        );
        let wrong_source = WriteEndpoint {
            typed_name: destination.typed_name,
            ..source
        };
        let wrong_destination = WriteEndpoint {
            typed_name: source.typed_name,
            ..destination
        };
        assert_eq!(
            authorize_apply(true, Some(wrong_source), Some(destination)),
            Err(ApplyError::ConfirmSource)
        );
        assert_eq!(
            authorize_apply(true, Some(source), Some(wrong_destination)),
            Err(ApplyError::ConfirmDestination)
        );
    }

    #[test]
    fn nonproduction_still_requires_an_explicit_apply_and_resolved_route() {
        let dev = WriteEndpoint {
            actual_name: "scratch",
            environment: Some(ProfileEnvironment::Dev),
            typed_name: None,
        };
        let blank = WriteEndpoint {
            actual_name: "  ",
            ..dev
        };
        assert_eq!(authorize_apply(true, None, Some(dev)), Ok(()));
        assert_eq!(
            authorize_apply(false, None, Some(dev)),
            Err(ApplyError::ApplyRequired)
        );
        assert_eq!(
            authorize_apply(true, None, None),
            Err(ApplyError::MissingEndpoint)
        );
        assert_eq!(
            authorize_apply(true, Some(blank), None),
            Err(ApplyError::InvalidSource)
        );
    }
}
