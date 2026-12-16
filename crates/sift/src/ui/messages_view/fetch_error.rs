use sift_backend::{BackendError, EntityPath, MessageSource, MessageSubQueue, ReceiveMode};

use crate::state::{MessageFetch, PeekRead};

#[derive(Debug, PartialEq, Eq)]
enum Cause {
    ListenRequired,
    Access,
    Unknown,
}

/// Keep only presentation-safe facts, never the broker description or resource URI.
#[derive(Debug)]
pub(crate) struct FetchError {
    title: String,
    cause: Cause,
    details: String,
    pub(crate) destructive: bool,
    pub(crate) retry: Option<PeekRead>,
}

impl FetchError {
    pub(crate) fn new(fetch: &MessageFetch, source: &MessageSource, error: &BackendError) -> Self {
        let operation = match fetch {
            MessageFetch::Peek(_) => "peek messages".to_owned(),
            MessageFetch::Receive(ReceiveMode::PeekLock) => "receive messages".to_owned(),
            MessageFetch::Receive(ReceiveMode::ReceiveAndDelete) => {
                "receive and delete messages".to_owned()
            }
            MessageFetch::Deferred(seq) => format!("retrieve deferred message #{seq}"),
            MessageFetch::TrackedDeferred(_) => "retrieve deferred messages".to_owned(),
        };
        let entity = match source.entity {
            EntityPath::Subscription { .. } => "Subscription",
            EntityPath::Queue(_) => "Queue",
            _ => "Entity",
        };
        let queue = match source.sub_queue {
            MessageSubQueue::Main => "",
            MessageSubQueue::DeadLetter => " dead-letter queue (DLQ)",
            MessageSubQueue::TransferDeadLetter => " transfer dead-letter queue",
        };
        let title = format!("Can’t {operation} · {entity}{queue}");
        let mut fields = std::iter::once(error.message.as_str()).chain(error.detail.as_deref());
        let listen = fields.clone().any(|field| {
            let text = field.trim_start().to_ascii_lowercase();
            text.starts_with("'listen' claim(s) are required")
                || text.contains("unauthorized access. 'listen' claim(s) are required")
        });
        let (cause, reason) = if listen {
            (Cause::ListenRequired, "Access denied: Listen required")
        } else if error.authorization_denied() {
            (Cause::Access, "Authentication or authorization failed")
        } else {
            (Cause::Unknown, "Message read failed")
        };
        let mut details = format!("{title}\n{reason}");
        if error.message.contains("AmqpError(UnauthorizedAccess)") {
            details.push_str("\nAMQP: UnauthorizedAccess");
        }
        if let Some(id) = fields.find_map(tracking_id) {
            details.push_str("\nTracking ID: ");
            details.push_str(id);
        }
        let retry = match fetch {
            MessageFetch::Peek(read) if cause == Cause::Unknown => Some(*read),
            _ => None,
        };
        Self {
            title,
            cause,
            details,
            retry,
            destructive: matches!(fetch, MessageFetch::Receive(ReceiveMode::ReceiveAndDelete)),
        }
    }

    fn guidance(&self) -> &'static str {
        // The saved profile may have been edited since this connection opened.
        match self.cause {
            Cause::ListenRequired => {
                "Listen permission is required. For Microsoft Entra ID, ask for Azure Service Bus Data Receiver or equivalent access. For SAS, check the policy’s Listen permission."
            }
            Cause::Access => "Check that this connection has access to the selected source.",
            Cause::Unknown => "Check the connection and confirm the selected source is available.",
        }
    }

    pub(super) fn show(&self, ui: &mut egui::Ui) {
        let title = egui::RichText::new(&self.title)
            .strong()
            .color(ui.visuals().error_fg_color);
        ui.add(egui::Label::new(title).wrap());
        if self.destructive {
            ui.add(egui::Label::new("Some messages may already have been removed. Check the queue before receiving again.").wrap());
        }
        ui.add(egui::Label::new(self.guidance()).wrap());
        egui::CollapsingHeader::new("Technical details")
            .id_salt(("fetch-error", &self.details))
            .show(ui, |ui| {
                if ui.small_button("Copy details").clicked() {
                    ui.ctx().copy_text(self.details.clone());
                }
                ui.add(egui::Label::new(&self.details).wrap().selectable(true));
            });
    }
}

// Service Bus tracking IDs are UUIDs, sometimes followed by a gateway suffix.
// Reject unexpected values wholesale rather than attempting to redact free text.
fn tracking_id(field: &str) -> Option<&str> {
    let (_, rest) = field.split_once("TrackingId:")?;
    let id = rest.split(',').next()?.trim();
    let uuid = if let Some((uuid, gateway)) = id.split_once("_G") {
        if !(1..=4).contains(&gateway.len()) || !gateway.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        uuid
    } else {
        id
    };
    (matches!(uuid.len(), 32 | 36) && uuid::Uuid::try_parse(uuid).is_ok()).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_other_access_failures_do_not_infer_listen_or_echo_private_text() {
        let source = MessageSource::main(EntityPath::Queue("private".into()));
        for (message, cause) in [
            ("private: listen timed out", Cause::Unknown),
            ("Forbidden: 'Send' claim(s) are required", Cause::Access),
            ("AmqpError(UnauthorizedAccess)", Cause::Access),
        ] {
            let mut error = BackendError::new(message);
            error.detail = Some("TrackingId:private@example.org, body: private".into());
            let failure = FetchError::new(
                &MessageFetch::Receive(ReceiveMode::PeekLock),
                &source,
                &error,
            );
            assert_eq!(failure.cause, cause);
            assert!(failure.title.starts_with("Can’t receive messages"));
            assert!(!failure.guidance().contains("Listen"));
            assert!(!failure.details.contains("private"));
            assert!(!failure.details.contains("Tracking ID"));
        }
    }

    #[test]
    fn explicit_claim_guidance_does_not_assume_saved_auth_is_live() {
        let source = MessageSource::main(EntityPath::Queue("orders".into()));
        let mut error = BackendError::new("Unauthorized: access denied");
        error.detail = Some("'Listen' claim(s) are required to perform this operation.".into());
        let failure = FetchError::new(&MessageFetch::Deferred(42), &source, &error);
        assert!(failure.title.contains("deferred message #42"));
        assert!(failure.guidance().contains("For SAS"));
        assert!(
            failure
                .guidance()
                .contains("Azure Service Bus Data Receiver")
        );
        assert!(failure.retry.is_none());
    }

    #[test]
    fn destructive_receive_warns_and_never_retries() {
        let failure = FetchError::new(
            &MessageFetch::Receive(ReceiveMode::ReceiveAndDelete),
            &MessageSource::main(EntityPath::Queue("orders".into())),
            &BackendError::new("timeout"),
        );
        assert!(failure.destructive && failure.title.contains("receive and delete"));
        assert!(failure.retry.is_none());
    }
}
