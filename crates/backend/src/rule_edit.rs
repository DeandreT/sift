//! Rule replacement with recovery of the original filter if replacement fails.

use std::future::Future;

use sift_mgmt::{MgmtError, RuleInfo, RuleProperties};

use crate::bridge::{BackendError, ManagementFailure};

pub(crate) fn snapshot_error(error: MgmtError) -> BackendError {
    let mut error = BackendError::from(error);
    if error.management_failure == Some(ManagementFailure::Uncertain) {
        error.management_failure = Some(ManagementFailure::RuleReadFailed);
    }
    error
}

pub(crate) async fn replace<Delete, DeleteFuture, Create, CreateFuture, Read, ReadFuture>(
    original: RuleProperties,
    replacement: RuleProperties,
    delete: Delete,
    mut create: Create,
    read: Read,
) -> Result<RuleInfo, BackendError>
where
    Delete: FnOnce() -> DeleteFuture,
    DeleteFuture: Future<Output = Result<(), MgmtError>>,
    Create: FnMut(RuleProperties) -> CreateFuture,
    CreateFuture: Future<Output = Result<RuleInfo, MgmtError>>,
    Read: FnOnce() -> ReadFuture,
    ReadFuture: Future<Output = Result<Option<RuleInfo>, MgmtError>>,
{
    for filter in [&original.filter, &replacement.filter] {
        filter
            .validate()
            .map_err(|error| BackendError::management(ManagementFailure::Rejected, error))?;
    }
    delete().await.map_err(|error| {
        BackendError::management(
            ManagementFailure::from(&error),
            format!("Could not delete the existing rule: {error}. Replacement was not attempted; refresh to check its state."),
        )
    })?;
    match create(replacement).await {
        Ok(rule) => Ok(rule),
        Err(replacement_error) => {
            if let Err(restore_error) = create(original.clone()).await {
                if ManagementFailure::from(&restore_error) == ManagementFailure::Uncertain {
                    return Err(BackendError::management(
                        ManagementFailure::Uncertain,
                        "Could not confirm the rollback. Refresh the subscription before retrying.",
                    ));
                }
                return Err(BackendError::management(
                    ManagementFailure::RuleRestorationFailed,
                    format!(
                        "Rule replacement failed: {replacement_error}. Restoring the original rule also failed: {restore_error}. Refresh the subscription and restore its routing before retrying."
                    ),
                ));
            }
            if !matches!(read().await, Ok(Some(rule)) if rule.properties == original) {
                return Err(BackendError::management(
                    ManagementFailure::Uncertain,
                    "Could not verify the original rule after replacement failed. Refresh the subscription before retrying.",
                ));
            }
            Err(BackendError::management(
                ManagementFailure::RuleRestored,
                format!(
                    "Rule replacement failed: {replacement_error}. The original rule was restored; your edits remain available."
                ),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future::ready;
    use std::rc::Rc;

    use sift_mgmt::RuleFilter;

    use super::*;

    fn properties(expression: &str) -> RuleProperties {
        RuleProperties {
            topic: "events".into(),
            subscription: "audit".into(),
            name: "rule".into(),
            filter: RuleFilter::Sql {
                expression: expression.into(),
            },
            action: None,
        }
    }

    fn run<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime")
            .block_on(future)
    }

    fn rejected() -> MgmtError {
        MgmtError::BadRequest {
            detail: "invalid filter".into(),
        }
    }

    fn unexpected_read() -> std::future::Ready<Result<Option<RuleInfo>, MgmtError>> {
        panic!("only an acknowledged rollback needs verification")
    }

    #[test]
    fn invalid_original_or_replacement_is_rejected_before_deletion() {
        let mut invalid = properties("1=1");
        invalid.filter = RuleFilter::Correlation {
            correlation_id: None,
            message_id: None,
            to: None,
            reply_to: None,
            subject: None,
            session_id: None,
            reply_to_session_id: None,
            content_type: None,
            properties: vec![("enabled".into(), "not-a-boolean".into())],
            property_types: [(
                "enabled".into(),
                sift_mgmt::CorrelationPropertyType::Boolean,
            )]
            .into_iter()
            .collect(),
        };
        for (original, replacement) in [
            (invalid.clone(), properties("1=1")),
            (properties("1=1"), invalid),
        ] {
            let result = run(replace(
                original,
                replacement,
                || -> std::future::Ready<Result<(), MgmtError>> {
                    panic!("invalid rule must not be deleted")
                },
                |_| -> std::future::Ready<Result<RuleInfo, MgmtError>> {
                    panic!("invalid rule must not be created")
                },
                unexpected_read,
            ));
            assert!(
                result
                    .expect_err("invalid value")
                    .message
                    .contains("boolean")
            );
        }
    }

    #[test]
    fn failed_deletion_never_attempts_creation() {
        let result = run(replace(
            properties("1=1"),
            properties("priority > 3"),
            || ready(Err(rejected())),
            |_| -> std::future::Ready<Result<RuleInfo, MgmtError>> {
                panic!("creation must not follow failed deletion")
            },
            unexpected_read,
        ));
        assert!(
            result
                .expect_err("deletion rejected")
                .message
                .contains("Replacement was not attempted")
        );
    }

    #[test]
    fn successful_replacement_does_not_restore() {
        let mut calls = 0;
        let replacement = properties("priority > 3");
        let result = run(replace(
            properties("1=1"),
            replacement.clone(),
            || ready(Ok(())),
            |properties| {
                calls += 1;
                ready(Ok(RuleInfo {
                    properties,
                    created_at: None,
                }))
            },
            unexpected_read,
        ));
        assert_eq!(result.expect("replaced").properties, replacement);
        assert_eq!(calls, 1);
    }

    #[test]
    fn rejected_replacement_restores_the_exact_original() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&calls);
        let mut original = properties("1=1");
        original.filter = RuleFilter::empty_correlation();
        let RuleFilter::Correlation {
            subject,
            properties: match_properties,
            property_types,
            ..
        } = &mut original.filter
        else {
            unreachable!();
        };
        *subject = Some(" order.created ".into());
        match_properties.push(("enabled".into(), "1".into()));
        property_types.insert(
            "enabled".into(),
            sift_mgmt::CorrelationPropertyType::Boolean,
        );
        original.action = Some("SET restored = true".into());
        let replacement = properties("invalid SQL");
        let result = run(replace(
            original.clone(),
            replacement.clone(),
            || ready(Ok(())),
            move |properties| {
                recorded.borrow_mut().push(properties.clone());
                if recorded.borrow().len() == 1 {
                    ready(Err(rejected()))
                } else {
                    ready(Ok(RuleInfo {
                        properties,
                        created_at: None,
                    }))
                }
            },
            || {
                ready(Ok(Some(RuleInfo {
                    properties: original.clone(),
                    created_at: None,
                })))
            },
        ));
        assert_eq!(*calls.borrow(), vec![replacement, original]);
        assert!(
            result
                .expect_err("replacement rejected")
                .message
                .contains("original rule was restored")
        );
    }

    #[test]
    fn restoration_failure_reports_both_failures() {
        let result = run(replace(
            properties("1=1"),
            properties("invalid SQL"),
            || ready(Ok(())),
            |_| ready(Err(rejected())),
            unexpected_read,
        ));
        assert!(
            result
                .expect_err("restoration rejected")
                .message
                .contains("Restoring the original rule also failed")
        );
    }
}
