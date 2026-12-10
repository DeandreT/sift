use std::time::Duration;

use azservicebus::core::BasicRetryPolicy;
use azservicebus::primitives::{
    service_bus_retry_options::ServiceBusRetryOptions,
    service_bus_retry_policy::{
        ServiceBusRetryPolicy, ServiceBusRetryPolicyError, ServiceBusRetryPolicyState,
    },
};

tokio::task_local! {
    pub(super) static SETTLE_ONCE: ();
}

/// The exact held receiver must settle its delivery. Keep the SDK defaults for
/// normal reads and settlement, but suppress retries inside a routed Move.
#[derive(Debug)]
pub(super) struct MessagingRetryPolicy(BasicRetryPolicy);

impl From<ServiceBusRetryOptions> for MessagingRetryPolicy {
    fn from(options: ServiceBusRetryOptions) -> Self {
        Self(options.into())
    }
}

impl ServiceBusRetryPolicy for MessagingRetryPolicy {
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
        last_error: &dyn ServiceBusRetryPolicyError,
        attempt_count: u32,
    ) -> Option<Duration> {
        if SETTLE_ONCE.try_with(|()| ()).is_ok() {
            return None;
        }
        self.0.calculate_retry_delay(last_error, attempt_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("test timeout")]
    struct Retryable;

    impl ServiceBusRetryPolicyError for Retryable {
        fn should_try_recover(&self) -> bool {
            true
        }
        fn is_scope_disposed(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn routed_settlement_disables_retries_without_reconfiguring_the_receiver() {
        let policy = MessagingRetryPolicy::from(ServiceBusRetryOptions::default());
        assert!(policy.calculate_retry_delay(&Retryable, 1).is_some());
        SETTLE_ONCE
            .scope((), async {
                assert!(policy.calculate_retry_delay(&Retryable, 1).is_none());
            })
            .await;
        assert!(policy.calculate_retry_delay(&Retryable, 1).is_some());
    }
}
