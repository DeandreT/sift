use std::io::{Read as _, Write as _};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use egui_toast::ToastKind;
use sift_backend::{BatchProgress, BatchSendReport, Command, EntityPath, NamespaceId, OpId};
use sift_core::message_batch::{BatchPreflight, ExportFormat, ExportRows, MAX_BATCH_FILE_BYTES};

use super::SiftApp;
use crate::state::Loadable;
use crate::ui::dialogs::PendingConfirm;
use crate::ui::send_dialog::SendDialog;

type FileJob<T> = Receiver<Result<T, String>>;

#[derive(Default)]
pub(super) struct BatchMessages {
    import: Option<FileJob<(String, BatchPreflight)>>,
    export: Option<FileJob<String>>,
    export_request: Option<(ExportFormat, ExportRows)>,
    pending: Option<Pending>,
    finished: Option<(String, BatchSendReport)>,
}

struct Pending {
    op: OpId,
    ns: NamespaceId,
    target: EntityPath,
    destination: String,
    count: usize,
    cancel_requested: bool,
}

impl BatchMessages {
    pub(super) fn blocks_close(&self) -> bool {
        self.pending.is_some() || self.finished.is_some()
    }
}

pub(super) fn review_batch(dialog: &SendDialog) -> Option<PendingConfirm> {
    let batch = dialog.reviewable_batch()?;
    Some(PendingConfirm::SendImportedBatch {
        ns: dialog.ns,
        target: dialog.target.clone(),
        count: batch.items().len(),
    })
}

impl SiftApp {
    pub(super) fn queue_batch_export(
        &mut self,
        format: ExportFormat,
        rows: Result<ExportRows, String>,
    ) {
        if self.batch_messages.export.is_some() || self.batch_messages.export_request.is_some() {
            self.toast(ToastKind::Info, "Wait for the current export to finish.");
        } else {
            match rows {
                Ok(rows) => self.batch_messages.export_request = Some((format, rows)),
                Err(error) => self.toast(ToastKind::Error, error),
            }
        }
    }

    pub(super) fn open_batch_file(&mut self, ctx: &egui::Context, dialog: &mut SendDialog) {
        let Some(path) = self.pick_batch_file() else {
            return;
        };
        let job = start_file_job(ctx, move || {
            let file_name = path.file_name().map_or_else(
                || "Batch".into(),
                |name| name.to_string_lossy().into_owned(),
            );
            let mut bytes = Vec::new();
            let preflight = match std::fs::File::open(&path).and_then(|file| {
                file.take(MAX_BATCH_FILE_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
            }) {
                Ok(_) => BatchPreflight::inspect(&file_name, &bytes),
                Err(error) => {
                    BatchPreflight::unreadable(format!("Could not read the file: {error}"))
                }
            };
            Ok((file_name, preflight))
        });
        match job {
            Ok(job) => {
                self.batch_messages.import = Some(job);
                dialog.batch_loading = true;
            }
            Err(error) => dialog.load_batch(String::new(), BatchPreflight::unreadable(error)),
        }
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))] // Test port supplies the file-picking result.
    fn pick_batch_file(&self) -> Option<std::path::PathBuf> {
        #[cfg(test)]
        if let super::CommandPort::Fixture(fixture) = &self.backend {
            return fixture.pick_import_file();
        }
        rfd::FileDialog::new()
            .set_title("Open a replayable JSONL or JSON batch — CSV is display only")
            .add_filter(
                "Replayable Sift message batch (JSONL or JSON)",
                &["jsonl", "json", "ndjson"],
            )
            .pick_file()
    }

    pub(super) fn update_batch_files(&mut self, ctx: &egui::Context) {
        if let Some(result) = completed(&mut self.batch_messages.import) {
            self.apply_batch_file(result);
        }
        if let Some(result) = completed(&mut self.batch_messages.export) {
            match result {
                Ok(file_name) => self.toast(ToastKind::Success, format!("Saved {file_name}")),
                Err(error) => self.toast(ToastKind::Error, error),
            }
        }
        if let Some((format, rows)) = self.batch_messages.export_request.take()
            && let Err(error) = self.start_batch_export(ctx, format, rows)
        {
            self.toast(ToastKind::Error, error);
        }
    }

    fn apply_batch_file(&mut self, result: Result<(String, BatchPreflight), String>) {
        if let Some(dialog) = self
            .send_dialog
            .as_mut()
            .filter(|dialog| dialog.batch_loading)
        {
            match result {
                Ok((file_name, preflight)) => dialog.load_batch(file_name, preflight),
                Err(error) => dialog.load_batch(String::new(), BatchPreflight::unreadable(error)),
            }
        }
    }

    #[cfg(test)]
    pub(super) fn finish_fixture_batch_file(&mut self) {
        if let Some(job) = self.batch_messages.import.take() {
            let result = job
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("fixture batch file read must finish");
            self.apply_batch_file(result);
        }
    }

    fn start_batch_export(
        &mut self,
        ctx: &egui::Context,
        format: ExportFormat,
        rows: ExportRows,
    ) -> Result<(), String> {
        let name = format!("messages.{}", format.extension());
        let Some(path) = rfd::FileDialog::new()
            .set_title("Export message rows")
            .add_filter("Message export", &[format.extension()])
            .set_file_name(&name)
            .save_file()
        else {
            return Ok(());
        };
        self.batch_messages.export = Some(start_file_job(ctx, move || {
            let output = rows.encode(format)?;
            let write = || -> std::io::Result<()> {
                let parent = path
                    .parent()
                    .filter(|path| !path.as_os_str().is_empty())
                    .unwrap_or_else(|| std::path::Path::new("."));
                let mut file = tempfile::NamedTempFile::new_in(parent)?;
                file.write_all(&output)?;
                file.persist(&path).map_err(|error| error.error)?;
                Ok(())
            };
            write().map_err(|error| format!("Could not write '{}': {error}", path.display()))?;
            Ok(path
                .file_name()
                .map_or(name, |name| name.to_string_lossy().into_owned()))
        })?);
        Ok(())
    }

    pub(super) fn send_imported_batch(
        &mut self,
        ns: NamespaceId,
        target: &EntityPath,
        count: usize,
    ) {
        let Some(connection) = self
            .connection(ns)
            .filter(|connection| connection.allows_entity(target))
        else {
            return;
        };
        let namespace = connection
            .info
            .as_ref()
            .map_or(connection.name.as_str(), |info| info.name.as_str());
        let destination = format!("{namespace} / {target}");
        let route = sift_backend::RouteConnection {
            ns,
            generation: connection.generation,
        };
        let requires_session = connection.scoped_session_required
            || match (&connection.tree.queues, target) {
                (Loadable::Loaded(queues), EntityPath::Queue(name)) => queues.iter().any(|queue| {
                    queue.properties.name == *name && queue.properties.requires_session
                }),
                _ => false,
            };
        let Some(dialog) = self
            .send_dialog
            .as_mut()
            .filter(|dialog| dialog.ns == ns && &dialog.target == target && !dialog.batch_loading)
        else {
            return;
        };
        let Some(batch) = dialog
            .reviewable_batch()
            .filter(|batch| batch.items().len() == count)
        else {
            return;
        };
        if requires_session
            && let Some(item) = batch.items().iter().find(|item| {
                item.message
                    .session_id
                    .as_ref()
                    .is_none_or(String::is_empty)
            })
        {
            dialog.error = Some(format!(
                "{}: the destination requires a session ID.",
                item.location
            ));
            return;
        }
        let Some((file_name, batch)) = dialog.take_reviewable_batch() else {
            return;
        };
        let op = self.backend.next_op();
        if self.backend.try_send(Command::SendImportedBatch {
            op,
            route,
            target: target.clone(),
            batch,
            progress: BatchProgress::default(),
        }) {
            self.send_dialog = None;
            self.batch_messages.pending = Some(Pending {
                op,
                ns,
                target: target.clone(),
                destination,
                count,
                cancel_requested: false,
            });
        } else {
            dialog.load_batch(
                file_name,
                BatchPreflight::unreadable("The backend is unavailable."),
            );
        }
    }

    pub(super) fn finish_batch_send(
        &mut self,
        op: OpId,
        ns: NamespaceId,
        target: &EntityPath,
        report: BatchSendReport,
    ) {
        if self.batch_messages.pending.as_ref().is_some_and(|pending| {
            pending.op == op && pending.ns == ns && &pending.target == target
        }) && let Some(pending) = self.batch_messages.pending.take()
        {
            self.batch_messages.finished = Some((pending.destination, report));
        }
    }

    pub(super) fn batch_backend_stopped(&mut self) {
        if let Some(pending) = self.batch_messages.pending.take() {
            self.batch_messages.finished = Some((
                pending.destination,
                BatchSendReport {
                    sent: 0,
                    not_sent: 0,
                    unknown: pending.count,
                    detail: Some(
                        "The backend stopped before reporting which messages were sent.".into(),
                    ),
                },
            ));
        }
    }

    pub(super) fn defer_close_for_batch_send(&mut self) -> bool {
        if let Some(pending) = self.batch_messages.pending.as_mut() {
            if !pending.cancel_requested {
                self.backend.send(Command::CancelOp(pending.op));
                pending.cancel_requested = true;
            }
            true
        } else {
            self.batch_messages.finished.is_some()
        }
    }

    pub(super) fn show_batch_send(&mut self, ctx: &egui::Context) {
        if let Some(pending) = &self.batch_messages.pending {
            let stop = egui::Modal::new(egui::Id::new("batch-send-progress"))
                .show(ctx, |ui| {
                    ui.set_width(450.0);
                    ui.heading("Sending message batch");
                    ui.label(format!(
                        "{} messages to {}",
                        pending.count, pending.destination
                    ));
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(if pending.cancel_requested {
                            "Stopping after the current transfer…"
                        } else {
                            "Waiting for the broker…"
                        });
                    });
                    ui.add_enabled(
                        !pending.cancel_requested,
                        egui::Button::new("Stop after current transfer"),
                    )
                    .clicked()
                })
                .inner;
            if stop {
                self.defer_close_for_batch_send();
            }
        }
        if let Some((destination, report)) = &self.batch_messages.finished {
            let modal = egui::Modal::new(egui::Id::new("batch-send-report")).show(ctx, |ui| {
                ui.set_width(450.0);
                ui.heading("Batch send result");
                ui.label(format!("Destination: {destination}"));
                ui.strong(format!(
                    "Sent: {} · Not sent: {} · Unknown: {}",
                    report.sent, report.not_sent, report.unknown
                ));
                let mut index = 1;
                for (label, count) in [
                    ("Sent", report.sent),
                    ("Unknown", report.unknown),
                    ("Not sent", report.not_sent),
                ] {
                    if count > 0 {
                        ui.label(format!(
                            "{label}: file messages {index}–{}",
                            index + count - 1
                        ));
                        index += count;
                    }
                }
                if let Some(detail) = &report.detail {
                    ui.label(detail);
                }
                if report.unknown > 0 {
                    ui.label(
                        "Check the destination before sending any of the unknown messages again.",
                    );
                }
                ui.button("Close report").clicked()
            });
            if modal.inner || modal.should_close() {
                self.batch_messages.finished = None;
            }
        }
    }
}

fn start_file_job<T: Send + 'static>(
    ctx: &egui::Context,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<FileJob<T>, String> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("sift-message-file".into())
        .spawn(move || {
            let _ = tx.send(work());
            ctx.request_repaint();
        })
        .map_err(|error| format!("Could not start file operation: {error}"))?;
    Ok(rx)
}

fn completed<T>(job: &mut Option<FileJob<T>>) -> Option<Result<T, String>> {
    let result = match job.as_ref()?.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Empty) => return None,
        Err(TryRecvError::Disconnected) => Err("The file operation stopped unexpectedly.".into()),
    };
    *job = None;
    Some(result)
}
