//! Tracing setup: a standard stderr layer plus a ring buffer feeding the
//! in-app log panel.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

use crate::diagnostics::{Diagnostics, ErrorCategory};

const CAPACITY: usize = 10_000;
const MAX_LOCAL_ERROR_BYTES: usize = 4096;

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub time: OffsetDateTime,
    pub level: tracing::Level,
    pub target: String,
    pub message: String,
    pub(crate) category: Option<ErrorCategory>,
    pub(crate) local_error: Option<String>,
}

#[derive(Debug, Default)]
struct LogState {
    entries: VecDeque<Arc<LogEntry>>,
    revision: u64,
    diagnostics: Diagnostics,
}

impl LogState {
    fn push(&mut self, entry: LogEntry) {
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(Arc::new(entry));
        self.revision = self.revision.wrapping_add(1);
    }
}

/// Bounded, shared buffer of recent log entries.
#[derive(Debug, Clone, Default)]
pub struct LogBuffer {
    state: Arc<Mutex<LogState>>,
}

impl LogBuffer {
    fn push(&self, entry: LogEntry) {
        self.lock().push(entry);
    }

    #[cfg(test)]
    pub(crate) fn with_test_subscriber(&self, emit: impl FnOnce()) {
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(BufferLayer(self.clone())),
            emit,
        );
    }

    pub(crate) fn snapshot_if_changed(
        &self,
        seen_revision: Option<u64>,
    ) -> Option<(u64, Vec<Arc<LogEntry>>)> {
        let state = self.lock();
        (seen_revision != Some(state.revision))
            .then(|| (state.revision, state.entries.iter().cloned().collect()))
    }

    pub(crate) fn record_error(&self, category: ErrorCategory, message: Option<&str>) {
        let time = OffsetDateTime::now_utc();
        let local_error = message.map(|message| {
            let end = message.floor_char_boundary(MAX_LOCAL_ERROR_BYTES);
            if end < message.len() {
                format!("{}…", &message[..end])
            } else {
                message.to_owned()
            }
        });
        let mut state = self.lock();
        state.diagnostics.record(time, category);
        state.push(LogEntry {
            time,
            level: tracing::Level::ERROR,
            target: "Sift".to_owned(),
            message: category.label().to_owned(),
            category: Some(category),
            local_error,
        });
    }

    pub(crate) fn observe_connection_mode(&self, profile: &sift_core::config::NamespaceProfile) {
        self.lock().diagnostics.observe_mode(profile);
    }

    pub(crate) fn diagnostic_report(&self) -> String {
        self.lock().diagnostics.report()
    }

    pub fn clear(&self) {
        let mut state = self.lock();
        state.entries.clear();
        state.diagnostics.clear_errors();
        state.revision = state.revision.wrapping_add(1);
    }

    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LogState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct BufferLayer(LogBuffer);

impl<S: tracing::Subscriber> Layer<S> for BufferLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        struct MessageVisitor(String);
        impl tracing::field::Visit for MessageVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    let _ = write!(self.0, "{value:?}");
                } else {
                    if !self.0.is_empty() {
                        self.0.push(' ');
                    }
                    let _ = write!(self.0, "{}={value:?}", field.name());
                }
            }
        }

        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        let metadata = event.metadata();
        self.0.push(LogEntry {
            time: OffsetDateTime::now_utc(),
            level: *metadata.level(),
            target: metadata.target().to_owned(),
            message: visitor.0,
            category: None,
            local_error: None,
        });
    }
}

/// Install the global subscriber and return the buffer the UI reads.
pub fn init() -> LogBuffer {
    let buffer = LogBuffer::default();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(
            "info,sift=debug,sift_backend=debug,sift_mgmt=debug,sift_core=debug",
        )
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_target(true))
        .with(BufferLayer(buffer.clone()))
        .init();
    buffer
}
