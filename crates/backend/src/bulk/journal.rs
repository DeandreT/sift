use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use serde::Serialize;
use sift_core::config::NamespaceProfile;
use sift_core::write_confirmation::{WriteEndpoint, authorize_apply};
use tokio_util::sync::CancellationToken;

use super::{CHANGED, Plan, Result, Row};
use crate::{EntityPath, RouteConnection};

const JOURNAL: &str = "Receipt write failed. Stop and reconcile unknown rows before any resend.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Cancelled,
    Retired,
    Unavailable,
    Unknown,
    Incomplete,
    Journal,
}

impl StopReason {
    fn detail(self) -> &'static str {
        match self {
            Self::Cancelled => "Cancelled. Check the journal before resending.",
            Self::Retired => "Connection retired. Review again.",
            Self::Unavailable => "Profile, scope or destination unavailable. Review again.",
            Self::Unknown => "Delivery unknown. Reconcile the journal; no automatic retry.",
            Self::Incomplete => "Job incomplete. Check the remaining rows and review again.",
            Self::Journal => JOURNAL,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Report {
    pub reason: Option<StopReason>,
    pub sent: usize,
    pub rejected: usize,
    pub unknown: usize,
    pub not_started: usize,
    pub detail: Option<&'static str>,
}

#[derive(Debug)]
pub struct Monitor {
    done: Receiver<Report>,
    progress: Arc<AtomicUsize>,
    cancel: CancellationToken,
}

impl Monitor {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn completed(&self) -> usize {
        self.progress.load(Ordering::Relaxed)
    }

    pub fn poll(&self) -> Result<Option<Report>> {
        match self.done.try_recv() {
            Ok(report) => Ok(Some(report)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                Err("Worker stopped. Reconcile the receipt journal.")
            }
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub struct Job {
    pub(crate) plan: Plan,
    pub(crate) route: RouteConnection,
    pub(crate) cancel: CancellationToken,
    pub(crate) report: Report,
    done: Sender<Report>,
    progress: Arc<AtomicUsize>,
    file: File,
    #[cfg(test)]
    pub(crate) after_intent: Option<fn(&Job, &CancellationToken)>,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdvancedBulk").finish_non_exhaustive()
    }
}

impl Plan {
    pub fn confirm(&self, profile: &NamespaceProfile, names: &[String]) -> Result<()> {
        if !self.ready() || !self.current() || &self.profile != profile {
            return Err(CHANGED);
        }
        if names.len() != self.groups.len() {
            return Err("Confirm every destination in review order.");
        }
        for (group, typed) in self.groups.iter().zip(names) {
            let (EntityPath::Queue(name) | EntityPath::Topic(name)) = &group.path else {
                return Err(CHANGED);
            };
            let endpoint = WriteEndpoint {
                actual_name: name,
                typed_name: Some(typed),
                environment: profile.environment,
            };
            if name != typed || authorize_apply(true, None, Some(endpoint)).is_err() {
                return Err("Type each exact destination name in review order.");
            }
        }
        Ok(())
    }

    /// Create a new, complete baseline before handing the job to the backend.
    pub fn approve(
        self,
        profile: &NamespaceProfile,
        names: &[String],
        route: RouteConnection,
        receipts: &Path,
    ) -> Result<(Box<Job>, Monitor)> {
        self.confirm(profile, names)?;
        if route.ns != profile.id {
            return Err(CHANGED);
        }
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .open(receipts)
            .map_err(|_| "Choose a new receipt file.")?;
        let mut report = Report::default();
        for row in &self.rows {
            let state = if row.error.is_some() {
                report.rejected += 1;
                "rejected"
            } else {
                report.not_started += 1;
                "not_started"
            };
            append(&mut file, row, state, &self)?;
        }
        file.sync_all().map_err(|_| JOURNAL)?;
        let (done, rx) = bounded(1);
        let monitor = Monitor {
            done: rx,
            progress: Arc::new(AtomicUsize::new(report.rejected)),
            cancel: CancellationToken::new(),
        };
        let job = Job {
            plan: self,
            route,
            cancel: monitor.cancel.clone(),
            report,
            progress: monitor.progress.clone(),
            done,
            file,
            #[cfg(test)]
            after_intent: None,
        };
        Ok((Box::new(job), monitor))
    }
}

fn append(file: &mut File, row: &Row, status: &str, plan: &Plan) -> Result<()> {
    let value = serde_json::json!({
        "version":1, "review":plan.token(), "record":row, "status":status,
        "profile_id":plan.profile.id, "environment":plan.profile.environment,
    });
    writeln!(file, "{value}").map_err(|_| JOURNAL)
}

impl Job {
    #[cfg(test)]
    pub(crate) fn break_journal(&mut self, path: &Path) {
        self.file = File::open(path).expect("read-only receipt");
    }

    pub(crate) fn mark(&mut self, index: usize, status: &str) -> Result<()> {
        append(&mut self.file, &self.plan.rows[index], status, &self.plan)
    }

    pub(crate) fn sync(&self) -> Result<()> {
        self.file.sync_data().map_err(|_| JOURNAL)?;
        self.progress.store(
            self.report.sent + self.report.rejected + self.report.unknown,
            Ordering::Relaxed,
        );
        Ok(())
    }

    pub(crate) fn finish(mut self, reason: Option<StopReason>) {
        self.report.reason = if self.report.unknown > 0 {
            Some(StopReason::Unknown)
        } else if reason.is_none() && self.report.not_started > 0 {
            Some(StopReason::Incomplete)
        } else {
            reason
        };
        self.report.detail = self.report.reason.map(StopReason::detail);
        let _ = self.done.send(self.report);
    }
}
