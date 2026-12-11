//! Non-session lock mutations must run on their owning receiver without SDK retry.

use std::future::Future;
use std::time::Duration;

use azservicebus::core::BasicRetryPolicy;
use azservicebus::primitives::service_bus_retry_policy::{
    ServiceBusRetryPolicyError, ServiceBusRetryPolicyState,
};
use azservicebus::{ServiceBusRetryOptions, ServiceBusRetryPolicy};
use time::OffsetDateTime;

use super::{DeadLetterOptions, SbRuntime, amqp_err};
use crate::bridge::{
    BackendError, Disposition, HeldDelivery, LockAction, LockOutcome, MessageSource,
    authorization_denied,
};

tokio::task_local! {
    static SINGLE_ATTEMPT: ();
    static STOP_ON_DENIAL: ();
}

pub(super) async fn single_attempt<T>(operation: impl Future<Output = T>) -> T {
    SINGLE_ATTEMPT.scope((), operation).await
}

pub(crate) async fn stop_on_denial<T>(operation: impl Future<Output = T>) -> T {
    STOP_ON_DENIAL.scope((), operation).await
}

/// Retry policy is inherited from the client. Scope the override to a future
/// so session operations and ordinary data-link reads keep the default policy.
#[derive(Debug)]
pub(super) struct RuntimeRetry(BasicRetryPolicy);

impl From<ServiceBusRetryOptions> for RuntimeRetry {
    fn from(options: ServiceBusRetryOptions) -> Self {
        Self(options.into())
    }
}

impl ServiceBusRetryPolicy for RuntimeRetry {
    fn options(&self) -> &ServiceBusRetryOptions {
        self.0.options()
    }

    fn state(&self) -> &dyn ServiceBusRetryPolicyState {
        self.0.state()
    }

    fn state_mut(&mut self) -> &mut dyn ServiceBusRetryPolicyState {
        self.0.state_mut()
    }

    fn calculate_try_timeout(&self, attempt_count: u32) -> Duration {
        self.0.calculate_try_timeout(attempt_count)
    }

    fn calculate_retry_delay(
        &self,
        error: &dyn ServiceBusRetryPolicyError,
        attempt_count: u32,
    ) -> Option<Duration> {
        if SINGLE_ATTEMPT.try_with(|()| ()).is_ok() {
            return None;
        }
        if STOP_ON_DENIAL.try_with(|()| ()).is_ok() && authorization_denied(&error.to_string()) {
            return None;
        }
        self.0.calculate_retry_delay(error, attempt_count)
    }
}

impl SbRuntime {
    pub(super) fn finish_receiver_management<T>(
        &mut self,
        source: &MessageSource,
        result: azure_core::Result<T>,
    ) -> Result<T, BackendError> {
        result.map_err(|error| {
            let error = amqp_err(error);
            // The SDK erases the status type behind private transparent wrappers.
            // This pinned Display prefix is emitted only for a consumed status
            // reply. Other errors might leave a late, uncorrelated reply queued.
            if error.message.starts_with("StatusError {code: ") {
                return error;
            }
            self.retire_delivery_receiver(source);
            BackendError::new(format!(
                "{}. The receiver was closed; receive again to acquire new locks.",
                error.message.trim_end()
            ))
        })
    }

    fn lock_failure(&self, source: &MessageSource, error: BackendError) -> LockOutcome {
        if self.has_delivery_receiver(source) {
            LockOutcome::Uncertain(error.message)
        } else {
            LockOutcome::ReceiverLost(error.message)
        }
    }

    pub(crate) async fn act_on_lock(
        &mut self,
        source: &MessageSource,
        delivery: &HeldDelivery,
        action: &LockAction,
    ) -> LockOutcome {
        let token = &delivery.lock_token;
        let Some(locked) = self.locked.get(token).filter(|locked| {
            &locked.source == source && locked.message.sequence_number() == delivery.sequence_number
        }) else {
            return LockOutcome::Unavailable(
                "This delivery is no longer held on this source.".into(),
            );
        };
        let previous = locked.message.locked_until();
        if let Some(until) = previous.filter(|&until| until <= OffsetDateTime::now_utc()) {
            self.locked.remove(token);
            return LockOutcome::Expired(until);
        }
        if previous.is_none() && *action == LockAction::Renew {
            return LockOutcome::NotAttempted("The broker did not provide a lock deadline.".into());
        }
        let Some(receiver) = self.receivers.get_mut(source) else {
            return LockOutcome::Unavailable("The owning receiver is gone.".into());
        };
        // Only a renewal with a verified deadline gives back a usable handle.
        // Do not let later submissions reuse an unconfirmed mutation.
        let Some(mut locked) = self.locked.remove(token) else {
            return LockOutcome::Unavailable("This delivery is no longer held.".into());
        };
        let message = &mut locked.message;
        match action {
            LockAction::Renew => {
                // The SDK futures carry AMQP recovery state even with retries off.
                let result = single_attempt(Box::pin(receiver.renew_message_lock(message))).await;
                match self.finish_receiver_management(source, result) {
                    Ok(()) => {
                        // SDK 0.25.1 also returns Ok for an empty expiration array.
                        match message
                            .locked_until()
                            .filter(|&until| Some(until) != previous)
                        {
                            Some(until) if until > OffsetDateTime::now_utc() => {
                                self.locked.insert(token.clone(), locked);
                                LockOutcome::Renewed(until)
                            }
                            Some(until) => LockOutcome::Expired(until),
                            None => LockOutcome::Uncertain(
                                "The broker reply did not verify a new deadline.".into(),
                            ),
                        }
                    }
                    Err(error) => self.lock_failure(source, error),
                }
            }
            LockAction::Settle(disposition) => {
                let result = single_attempt(Box::pin(async {
                    match disposition {
                        Disposition::Complete => receiver.complete_message(message).await,
                        Disposition::Abandon => receiver.abandon_message(message, None).await,
                        Disposition::Defer => receiver.defer_message(message, None).await,
                        Disposition::DeadLetter {
                            reason,
                            description,
                        } => {
                            receiver
                                .dead_letter_message(
                                    message,
                                    DeadLetterOptions {
                                        dead_letter_reason: reason.clone(),
                                        dead_letter_error_description: description.clone(),
                                        properties_to_modify: None,
                                    },
                                )
                                .await
                        }
                    }
                }))
                .await;
                let result = if locked.management_settlement {
                    self.finish_receiver_management(source, result)
                } else {
                    result.map_err(amqp_err)
                };
                match result {
                    Ok(()) if locked.management_settlement => LockOutcome::Settled,
                    Ok(()) => LockOutcome::Submitted,
                    Err(error) => self.lock_failure(source, error),
                }
            }
        }
    }
}
