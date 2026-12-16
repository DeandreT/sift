//! Native archive dialog and worker. A loaded job freezes row indices, not
//! bodies. The UI supplies one bounded page on demand and detects stale rows.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use sift_backend::archive::reader::{self, Bounds, Page, Rows, Stop};
use sift_backend::archive::{self, Format, Progress, Report, Scope, Source};
use sift_backend::{MessageSource, MessageSubQueue, NamespaceId, RouteConnection};
use uuid::Uuid;

use super::{CommandPort, SiftApp, ToastKind};
use crate::state::{MessagesView, ScopedEntity};
use crate::ui::message_table;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Loaded,
    Filtered,
    Selected,
    Peek,
}

struct Snapshot {
    generation: Uuid,
    revision: u64,
    indices: Vec<usize>,
}

impl Snapshot {
    fn new(view: &mut MessagesView, mode: Mode) -> Result<(Scope, Self), Stop> {
        let mut indices: Vec<_> = match mode {
            Mode::Loaded => (0..view.rows.len()).collect(),
            Mode::Filtered => {
                message_table::export_visible_rows(view, time::OffsetDateTime::now_utc()).to_vec()
            }
            Mode::Selected => (0..view.rows.len())
                .filter(|&i| view.row_selection.contains(&view.rows[i].sequence_number))
                .collect(),
            Mode::Peek => unreachable!(),
        };
        indices.sort_unstable_by_key(|&i| view.rows[i].sequence_number);
        let id = archive::selection_id(indices.iter().map(|&i| view.rows[i].sequence_number));
        if indices.is_empty() {
            return Err(Stop::SourceError);
        }
        let scope = match mode {
            Mode::Loaded => Scope::Loaded(id),
            Mode::Filtered => Scope::Filtered(id),
            Mode::Selected => Scope::Selected(id),
            Mode::Peek => unreachable!(),
        };
        if indices
            .windows(2)
            .any(|pair| view.rows[pair[0]].sequence_number == view.rows[pair[1]].sequence_number)
            || view.rows[indices[0]].sequence_number < 0
        {
            return Err(Stop::InvalidPage);
        }
        Ok((
            scope,
            Self {
                generation: view.body_generation,
                revision: view.rows_revision,
                indices,
            },
        ))
    }

    fn page(&self, view: &MessagesView, page: Page) -> Rows {
        if self.generation != view.body_generation || self.revision != view.rows_revision {
            return Err(Stop::SourceError);
        }
        let start = self
            .indices
            .partition_point(|&i| view.rows[i].sequence_number < page.from);
        let mut rows = Vec::new();
        let mut bytes = 0;
        for &i in self.indices[start..].iter().take(page.count as usize) {
            let row = &view.rows[i];
            bytes += row.body.bytes.len();
            if bytes > reader::PAGE_BYTES {
                if rows.is_empty() {
                    return Err(Stop::UnsupportedBody);
                }
                break;
            }
            rows.push(archive::loaded(row.clone())?);
        }
        Ok(rows)
    }
}

#[test]
fn snapshots_freeze_filtered_and_hidden_selected_rows_but_reject_replaced_payloads() {
    let mut view = MessagesView::new(10);
    let mut first = sift_backend::demo::sample_message(10, "sample", false);
    first.message_id = Some("visible-identifier".into());
    let second = sift_backend::demo::sample_message(20, "sample", false);
    view.replace_rows(vec![second, first]);
    view.row_selection.insert(20);
    view.table.query = "visible-identifier".into();
    let page = Page { from: 0, count: 10 };
    let (_, filtered) = Snapshot::new(&mut view, Mode::Filtered).expect("matching row");
    let (_, selected) = Snapshot::new(&mut view, Mode::Selected).expect("hidden row");
    let (_, loaded) = Snapshot::new(&mut view, Mode::Loaded).expect("all rows");
    let sequences = |snapshot: &Snapshot| {
        snapshot
            .page(&view, page)
            .expect("page")
            .iter()
            .map(|row| row.metadata.sequence_number)
            .collect::<Vec<_>>()
    };
    assert_eq!(sequences(&filtered), [10]);
    assert_eq!(sequences(&selected), [20]);
    assert_eq!(sequences(&loaded), [10, 20]);
    view.replace_rows(Vec::new());
    assert_eq!(loaded.page(&view, page).unwrap_err(), Stop::SourceError);
}

struct Job {
    snapshot: Option<Snapshot>,
    requests: Receiver<(Page, Sender<Rows>)>,
    updates: Receiver<Progress>,
    done: Receiver<Result<Report, Stop>>,
    cancel: Sender<()>,
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = self.cancel.try_send(());
    }
}

pub(super) struct Dialog {
    route: RouteConnection,
    source: Source,
    mode: Mode,
    from: String,
    count: u32,
    mib: u64,
    seconds: u64,
    resume: bool,
    continuing: bool,
    subset: Option<usize>,
    pub(super) folder: Option<PathBuf>,
    job: Option<Job>,
    progress: Progress,
    stop: Option<Stop>,
}

impl SiftApp {
    pub(super) fn open_archive(&mut self, ns: NamespaceId, source: MessageSource) {
        if self.archive.is_some() {
            self.toast(ToastKind::Info, "Close the open archive dialog first.");
            return;
        }
        let Some(connection) = self.connection(ns) else {
            return;
        };
        let host = connection
            .info
            .as_ref()
            .and_then(|info| info.namespace_host.as_deref())
            .and_then(archive::namespace_host);
        let Some(namespace_host) = host else {
            self.toast(
                ToastKind::Error,
                "Cannot verify the archive namespace host.",
            );
            return;
        };
        self.archive = Some(Dialog {
            route: RouteConnection {
                ns,
                generation: connection.generation,
            },
            source: Source {
                profile: ns,
                namespace_host,
                source,
                scope: Scope::Peek,
                format: Format::Pairs,
                start: 0,
            },
            mode: Mode::Loaded,
            from: String::new(),
            count: 1000,
            mib: 64,
            seconds: 120,
            resume: false,
            continuing: false,
            subset: None,
            folder: None,
            job: None,
            progress: Progress::default(),
            stop: None,
        });
    }

    pub(super) fn show_archive(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.archive.take() else {
            return;
        };
        dialog.poll(self, ctx);
        let mut close = false;
        egui::Window::new("Archive messages")
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(format!(
                    "{} · {}",
                    dialog.source.namespace_host, dialog.source.source
                ));
                ui.label("Read only · original bytes and metadata, never rendered previews.");
                ui.weak("Archives can contain sensitive data. Choose a private folder.");
                if dialog.job.is_none() && dialog.stop.is_none() {
                    dialog.options(ui, self);
                } else {
                    dialog.status(ui);
                }
                if dialog.job.is_none() {
                    close = ui.button("Close archive").clicked();
                }
            });
        if !close {
            self.archive = Some(dialog);
        }
    }
}

impl Dialog {
    fn status(&mut self, ui: &mut egui::Ui) {
        self.scope_summary(ui);
        ui.label(format!(
            "Run limits: {} messages · {} MiB of bodies · {} s",
            self.count, self.mib, self.seconds
        ));
        if let Some(path) = &self.folder {
            ui.label(path.display().to_string());
        }
        let p = self.progress;
        ui.label(format!(
            "Archive total: {} messages · {} original bytes · {} pages",
            p.messages, p.body_bytes, p.pages
        ));
        if self.job.is_some() {
            ui.spinner();
            ui.label("Capture in progress. Coverage is incomplete.");
            if ui.button("Cancel archive").clicked() {
                self.cancel();
            }
            return;
        }
        let Some(stop) = self.stop else {
            return;
        };
        let complete = matches!(stop, Stop::EmptyPage | Stop::SequenceEnd);
        if complete && self.mode == Mode::Peek {
            ui.label("Reached the current end of the broker. Messages can change during Peek.");
        } else if complete {
            ui.label("Loaded subset complete. No broker pages were requested.");
        } else {
            ui.label(format!("Incomplete · {}", stop.label()));
        }
        if let Some(next) = p.next {
            ui.label(format!("Next sequence: {next}"));
            if !complete && ui.button("Continue archive").clicked() {
                self.resume = true;
                self.continuing = true;
                self.stop = None;
            }
        }
        self.new_archive(ui);
    }

    fn scope_summary(&self, ui: &mut egui::Ui) {
        let scope = match self.mode {
            Mode::Loaded => "Loaded rows",
            Mode::Filtered => "Filtered rows",
            Mode::Selected => "Selected rows",
            Mode::Peek => "Broker Peek",
        };
        let range = self.subset.map_or_else(
            || format!("from sequence {}", self.source.start),
            |count| format!("{count} requested"),
        );
        ui.label(format!("{scope} · {range} · {:?}", self.source.format));
    }

    fn new_archive(&mut self, ui: &mut egui::Ui) {
        if ui.button("Start new archive").clicked() {
            self.continuing = false;
            self.resume = false;
            self.folder = None;
            self.subset = None;
            self.stop = None;
            self.progress = Progress::default();
        }
    }

    #[cfg(test)]
    pub(super) fn start_partial(&mut self, app: &mut SiftApp, cancel: bool) {
        self.count = 1;
        self.start(app).expect("start");
        if cancel {
            let job = self.job.as_ref().expect("worker");
            self.progress = job
                .updates
                .recv_timeout(Duration::from_secs(10))
                .expect("initialized archive");
            assert!(self.cancel());
        }
    }

    pub(super) fn cancel(&self) -> bool {
        if let Some(job) = &self.job {
            let _ = job.cancel.try_send(());
            return true;
        }
        false
    }

    fn view<'a>(&self, app: &'a mut SiftApp) -> Option<&'a mut MessagesView> {
        let source = &self.source.source;
        let connection = app.connection(self.route.ns)?;
        if connection.generation != self.route.generation
            || !connection.allows_entity(&source.entity)
        {
            return None;
        }
        let key = ScopedEntity::new(self.route.ns, source.entity.clone());
        Some(app.open_entities.get_mut(&key)?.view_mut(source.sub_queue))
    }

    fn options(&mut self, ui: &mut egui::Ui, app: &mut SiftApp) {
        let Some(view) = self.view(app) else {
            ui.label("Source changed. Reopen the archive dialog.");
            return;
        };
        if self.continuing {
            self.scope_summary(ui);
            ui.label("Review limits for additional rows. The source and folder stay the same.");
            self.limits(ui);
            self.submit(ui, true, app);
            self.new_archive(ui);
            return;
        }
        let now = time::OffsetDateTime::now_utc();
        let filtered = message_table::export_visible_rows(view, now).len();
        let loaded = view.rows.len();
        let selected = view.row_selection.len();
        let mut available = true;
        ui.horizontal_wrapped(|ui| {
            for (mode, label, count) in [
                (Mode::Loaded, "Loaded", loaded),
                (Mode::Filtered, "Filtered", filtered),
                (Mode::Selected, "Selected", selected),
            ] {
                ui.radio_value(&mut self.mode, mode, format!("{label} ({count})"));
            }
        });
        ui.radio_value(&mut self.mode, Mode::Peek, "Peek multiple pages");
        if self.mode == Mode::Peek {
            ui.horizontal(|ui| {
                ui.label("From");
                ui.add(egui::TextEdit::singleline(&mut self.from).hint_text("Front or sequence"));
            });
            ui.weak("Reads the broker, ignoring table filters. Blank starts at the front.");
            if !self.from.trim().is_empty() && MessagesView::sequence(&self.from).is_none() {
                available = false;
                ui.label("Enter a non-negative decimal sequence.");
            }
            if self.source.source.sub_queue == MessageSubQueue::Main
                && app.connection(self.route.ns).is_some_and(|connection| {
                    connection.scope.is_some() && connection.scoped_session_required
                })
            {
                available = false;
                ui.label("This scoped session source cannot be peeked.");
            }
        } else {
            available = match self.mode {
                Mode::Loaded => loaded,
                Mode::Filtered => filtered,
                Mode::Selected => selected,
                Mode::Peek => unreachable!(),
            } > 0;
            ui.weak("Keep the rows open and unchanged until finished. Includes hidden selections.");
        }
        ui.horizontal(|ui| {
            ui.radio_value(
                &mut self.source.format,
                Format::Pairs,
                "Body + JSON sidecar",
            );
            ui.radio_value(&mut self.source.format, Format::Jsonl, "JSONL (base64)");
        });
        self.limits(ui);
        self.destination(ui, available, app);
    }

    fn limits(&mut self, ui: &mut egui::Ui) {
        ui.label("Limits for this run");
        ui.horizontal(|ui| {
            ui.add(
                egui::DragValue::new(&mut self.count)
                    .range(1..=reader::MAX_COUNT)
                    .suffix(" messages"),
            );
            ui.add(
                egui::DragValue::new(&mut self.mib)
                    .range(1..=4096)
                    .suffix(" MiB"),
            );
            ui.add(
                egui::DragValue::new(&mut self.seconds)
                    .range(1..=3600)
                    .suffix(" s"),
            );
        });
    }

    fn destination(&mut self, ui: &mut egui::Ui, available: bool, app: &mut SiftApp) {
        if ui
            .checkbox(&mut self.resume, "Resume an existing archive")
            .changed()
        {
            self.folder = None;
        }
        let label = if self.resume {
            "Choose archive folder…"
        } else {
            "Choose parent folder…"
        };
        if ui.button(label).clicked()
            && let Some(path) = rfd::FileDialog::new().pick_folder()
        {
            self.folder = Some(if self.resume {
                path
            } else {
                path.join(format!("archive-{}", Uuid::new_v4()))
            });
        }
        self.submit(ui, available, app);
    }

    fn submit(&mut self, ui: &mut egui::Ui, available: bool, app: &mut SiftApp) {
        if let Some(path) = &self.folder {
            ui.label(path.display().to_string());
        }
        let label = if self.resume {
            "Resume archive"
        } else {
            "Start archive"
        };
        if ui
            .add_enabled(available && self.folder.is_some(), egui::Button::new(label))
            .clicked()
        {
            ui.ctx().request_repaint();
            self.progress = Progress::default();
            if let Err(stop) = self.start(app) {
                self.stop = Some(stop);
            }
        }
    }

    fn start(&mut self, app: &mut SiftApp) -> Result<(), Stop> {
        let root = self.folder.clone().ok_or(Stop::OutputError)?;
        let route = self.route;
        let (handle, snapshot) = if self.mode == Mode::Peek {
            self.source.start = if self.from.trim().is_empty() {
                0
            } else {
                MessagesView::sequence(&self.from).ok_or(Stop::InvalidLimits)?
            };
            self.source.scope = Scope::Peek;
            match &app.backend {
                CommandPort::Live(live) => (Some(live.clone()), None),
                #[cfg(test)]
                CommandPort::Fixture(_) => return Err(Stop::SourceError),
            }
        } else {
            let view = self.view(app).ok_or(Stop::SourceError)?;
            let (scope, snapshot) = Snapshot::new(view, self.mode)?;
            if self.continuing && scope != self.source.scope {
                return Err(Stop::SourceError);
            }
            self.subset = Some(snapshot.indices.len());
            self.source.scope = scope;
            self.source.start = 0;
            (None, Some(snapshot))
        };
        let (cancel, cancelled) = bounded(1);
        let bounds = Bounds {
            count: self.count,
            bytes: self.mib * 1024 * 1024,
            until: Instant::now() + Duration::from_secs(self.seconds),
            cancel: cancelled,
        };
        let source = self.source.clone();
        let target = source.clone();
        let resume = self.resume;
        let (request, requests) = bounded(1);
        let (update, updates) = bounded(1);
        let (finish, done) = bounded(1);
        std::thread::Builder::new()
            .name("sift-archive".into())
            .spawn(move || {
                let mut peek = handle
                    .as_ref()
                    .map(|handle| reader::peeker(handle, route, &target, &bounds));
                let result = archive::capture(
                    &root,
                    source,
                    resume,
                    &bounds,
                    |page| {
                        if let Some(peek) = &mut peek {
                            return peek(page);
                        }
                        let (tx, rx) = bounded(1);
                        request
                            .try_send((page, tx))
                            .map_err(|_| Stop::SourceError)?;
                        bounds.wait(&rx)?
                    },
                    |progress| {
                        let _ = update.try_send(progress);
                        Ok(())
                    },
                );
                let _ = finish.send(result);
            })
            .map_err(|_| Stop::OutputError)?;
        self.job = Some(Job {
            snapshot,
            requests,
            updates,
            done,
            cancel,
        });
        Ok(())
    }

    fn poll(&mut self, app: &mut SiftApp, ctx: &egui::Context) {
        let Some(job) = &self.job else {
            return;
        };
        if let Some(snapshot) = &job.snapshot
            && let Ok((page, reply)) = job.requests.try_recv()
        {
            let rows = self
                .view(app)
                .ok_or(Stop::SourceError)
                .and_then(|view| snapshot.page(view, page));
            let _ = reply.try_send(rows);
        }
        if let Ok(progress) = job.updates.try_recv() {
            self.progress = progress;
        }
        match job.done.try_recv() {
            Ok(Ok(report)) => {
                self.progress = report.progress;
                self.stop = Some(report.stop);
            }
            Ok(Err(stop)) => self.stop = Some(stop),
            Err(TryRecvError::Disconnected) => self.stop = Some(Stop::OutputError),
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(30));
                return;
            }
        }
        self.job = None;
    }
}
