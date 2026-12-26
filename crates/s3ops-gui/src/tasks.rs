//! Tasks tab (TRF-1, TRF-8): one row per transfer with progress, speed, ETA and controls.

use std::collections::BTreeMap;

use eframe::egui::{self, Align, Layout, ProgressBar, RichText};
use egui_extras::{Column, TableBuilder};
use s3ops_core::events::Command;
use s3ops_core::format::human_size;
use s3ops_core::transfer::{TaskAction, TaskAllAction, TaskId, TaskInfo, TaskKind, TaskState};

use crate::theme::{self, icons};

pub struct TaskRow {
    pub info: TaskInfo,
    pub state: TaskState,
    pub error: Option<String>,
    pub done: u64,
    pub speed: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Running,
    Queued,
    Stopped,
    Failed,
    Completed,
    All,
}

impl Filter {
    const ALL: [Filter; 6] = [
        Filter::Running,
        Filter::Queued,
        Filter::Stopped,
        Filter::Failed,
        Filter::Completed,
        Filter::All,
    ];

    fn label(self) -> &'static str {
        match self {
            Filter::Running => "Running",
            Filter::Queued => "Queued",
            Filter::Stopped => "Stopped",
            Filter::Failed => "Failed",
            Filter::Completed => "Completed",
            Filter::All => "All",
        }
    }

    fn accepts(self, state: TaskState) -> bool {
        match self {
            Filter::Running => state == TaskState::Running,
            Filter::Queued => state == TaskState::Queued,
            Filter::Stopped => matches!(state, TaskState::Paused | TaskState::Cancelled),
            Filter::Failed => state == TaskState::Failed,
            Filter::Completed => state == TaskState::Completed,
            Filter::All => true,
        }
    }
}

fn state_label(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "Queued",
        TaskState::Running => "Running",
        TaskState::Paused => "Stopped",
        TaskState::Completed => "Completed",
        TaskState::Failed => "Failed",
        TaskState::Cancelled => "Cancelled",
    }
}

/// `h:mm:ss` or `m:ss`.
pub fn format_eta(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// True when a task changes what `{bucket}/{prefix}` shows: any of its keys (source or
/// destination) is inside — or above — the listed prefix. Folder keys end in `/`, so sibling
/// folders like `p/a/` and `p/ab/` never match each other.
pub(crate) fn affects_listing(bucket: &str, prefix: &str, info: &TaskInfo) -> bool {
    if info.bucket != bucket {
        return false;
    }
    let mut keys = vec![info.key.as_str()];
    if let Some(dest) = &info.dest {
        keys.push(&dest.key);
    }
    // Either direction counts: deleting `p/a/` empties the listed `p/a/x/`, and moving a file
    // out of the listing removes it here.
    keys.into_iter()
        .any(|key| key.starts_with(prefix) || prefix.starts_with(key))
}

pub struct Tasks {
    rows: BTreeMap<TaskId, TaskRow>,
    filter: Filter,
}

impl Default for Tasks {
    fn default() -> Self {
        Self {
            rows: BTreeMap::new(),
            filter: Filter::All,
        }
    }
}

impl Tasks {
    pub fn added(&mut self, info: TaskInfo) {
        self.rows.insert(
            info.id,
            TaskRow {
                info,
                state: TaskState::Queued,
                error: None,
                done: 0,
                speed: 0.0,
            },
        );
    }

    /// Key or local path changed (conflict Rename).
    pub fn updated(&mut self, info: TaskInfo) {
        if let Some(row) = self.rows.get_mut(&info.id) {
            row.info = info;
        }
    }

    pub fn progress(&mut self, id: TaskId, done: u64, speed: f64) {
        if let Some(row) = self.rows.get_mut(&id) {
            row.done = done;
            row.speed = speed;
        }
    }

    /// Returns the task when it exists.
    pub fn state(&mut self, id: TaskId, state: TaskState, error: Option<String>) -> Option<&TaskRow> {
        let row = self.rows.get_mut(&id)?;
        row.state = state;
        row.error = error;
        if state != TaskState::Running {
            row.speed = 0.0;
        }
        Some(row)
    }

    pub fn removed(&mut self, ids: &[TaskId]) {
        for id in ids {
            self.rows.remove(id);
        }
    }

    /// True while a server-side write (Copy/Move/Delete) affecting `{bucket}/{prefix}` is queued
    /// or running, so a batch of such writes refreshes once at the end. Uploads never block:
    /// each upload refreshes the listing when it completes, so deferring on it only kept the
    /// list stale until the upload finished. Downloads never block either.
    pub fn writes_pending_for(&self, bucket: &str, prefix: &str) -> bool {
        self.rows.values().any(|r| {
            matches!(r.info.kind, TaskKind::Copy | TaskKind::Move | TaskKind::Delete)
                && matches!(r.state, TaskState::Queued | TaskState::Running)
                && affects_listing(bucket, prefix, &r.info)
        })
    }

    /// Draws the tab; returns the commands for the clicked controls.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> Vec<Command> {
        let mut commands = Vec::new();
        ui.horizontal(|ui| {
            for filter in Filter::ALL {
                let count = self.rows.values().filter(|r| filter.accepts(r.state)).count();
                ui.selectable_value(&mut self.filter, filter, format!("{} ({count})", filter.label()));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                for (label, action) in [
                    ("Clear completed", TaskAllAction::ClearCompleted),
                    ("Cancel All", TaskAllAction::CancelAll),
                    ("Stop All", TaskAllAction::StopAll),
                    ("Start All", TaskAllAction::StartAll),
                ] {
                    if ui.button(label).clicked() {
                        commands.push(Command::TaskCtlAll(action));
                    }
                }
            });
        });
        ui.separator();

        let rows: Vec<&TaskRow> = self.rows.values().filter(|r| self.filter.accepts(r.state)).collect();
        if rows.is_empty() {
            ui.weak("No tasks.");
            return commands;
        }
        ui.style_mut().interaction.selectable_labels = false;
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 10.0;
        TableBuilder::new(ui)
            .id_salt("tasks_table")
            .striped(true)
            .resizable(true)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::remainder().at_least(220.0).clip(true))
            .column(Column::initial(90.0))
            .column(Column::initial(50.0))
            .column(Column::initial(150.0))
            .column(Column::initial(90.0).clip(true))
            .column(Column::initial(90.0))
            .column(Column::initial(70.0))
            .column(Column::initial(70.0))
            .header(row_height, |mut header| {
                for title in ["Task", "Size", "%", "Progress", "Status", "Speed", "ETA", ""] {
                    header.col(|ui| {
                        ui.label(theme::semibold(ui, title));
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, rows.len(), |mut row| {
                    let r = rows[row.index()];
                    // Delete progress counts objects, not bytes: no meaningful fraction until done.
                    let fraction = if r.info.kind == TaskKind::Delete || r.info.size == 0 {
                        f32::from(u8::from(r.state == TaskState::Completed))
                    } else {
                        (r.done as f64 / r.info.size as f64).min(1.0) as f32
                    };
                    let arrow = match r.info.kind {
                        TaskKind::Upload => icons::UPLOAD_SIMPLE,
                        TaskKind::Download => icons::DOWNLOAD_SIMPLE,
                        TaskKind::Copy => icons::COPY,
                        TaskKind::Move => icons::SCISSORS,
                        TaskKind::Delete => icons::TRASH,
                    };
                    let dest = r.info.dest.as_ref().map(|d| format!("{}/{}", d.bucket, d.key));
                    row.col(|ui| {
                        match &dest {
                            Some(dest) => ui
                                .label(format!("{arrow} {}/{} → {dest}", r.info.bucket, r.info.key))
                                .on_hover_text(dest.clone()),
                            None => ui
                                .label(format!("{arrow} {}/{}", r.info.bucket, r.info.key))
                                .on_hover_text(r.info.local_path.display().to_string()),
                        };
                    });
                    row.col(|ui| {
                        // Folder deletes have no known byte total: show a dash, not "0 B".
                        if r.info.kind == TaskKind::Delete && r.info.size == 0 {
                            ui.label("—");
                        } else {
                            ui.label(human_size(r.info.size));
                        }
                    });
                    row.col(|ui| {
                        ui.label(format!("{:.0}%", fraction * 100.0));
                    });
                    row.col(|ui| {
                        ui.add(ProgressBar::new(fraction).desired_height(row_height - 14.0));
                    });
                    row.col(|ui| match &r.error {
                        Some(e) => {
                            ui.label(RichText::new(state_label(r.state)).color(theme::error(ui)))
                                .on_hover_text(e);
                        }
                        None => {
                            ui.label(state_label(r.state));
                        }
                    });
                    let running = r.state == TaskState::Running;
                    row.col(|ui| {
                        if running {
                            match r.info.kind {
                                // Delete counts objects: show a per-second object rate.
                                TaskKind::Delete => {
                                    ui.label(format!("{:.0}/s", r.speed));
                                }
                                _ => {
                                    ui.label(format!("{}/s", human_size(r.speed as u64)));
                                }
                            }
                        }
                    });
                    row.col(|ui| {
                        // No ETA for deletes: the object total is unknown until listing finishes.
                        if running && r.info.kind != TaskKind::Delete && r.speed > 0.0 {
                            let remaining = r.info.size.saturating_sub(r.done) as f64;
                            ui.label(format_eta((remaining / r.speed) as u64));
                        }
                    });
                    row.col(|ui| {
                        let id = r.info.id;
                        let mut act = |ui: &mut egui::Ui, icon: &str, tip: &str, action: TaskAction| {
                            if ui.small_button(icon).on_hover_text(tip).clicked() {
                                commands.push(Command::TaskCtl { id, action });
                            }
                        };
                        match r.state {
                            TaskState::Queued | TaskState::Running => {
                                act(ui, icons::PAUSE, "Pause", TaskAction::Pause);
                                act(ui, icons::X, "Cancel", TaskAction::Cancel);
                            }
                            TaskState::Paused => {
                                act(ui, icons::PLAY, "Resume", TaskAction::Resume);
                                act(ui, icons::X, "Cancel", TaskAction::Cancel);
                            }
                            TaskState::Failed => {
                                act(ui, icons::ARROW_CLOCKWISE, "Retry", TaskAction::Retry);
                                act(ui, icons::X, "Cancel", TaskAction::Cancel);
                            }
                            TaskState::Cancelled => act(ui, icons::ARROW_CLOCKWISE, "Retry", TaskAction::Retry),
                            TaskState::Completed => {}
                        }
                    });
                });
            });
        commands
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn eta_format() {
        assert_eq!(format_eta(5), "0:05");
        assert_eq!(format_eta(65), "1:05");
        assert_eq!(format_eta(3_725), "1:02:05");
    }

    #[test]
    fn stopped_filter_covers_paused_and_cancelled() {
        assert!(Filter::Stopped.accepts(TaskState::Paused));
        assert!(Filter::Stopped.accepts(TaskState::Cancelled));
        assert!(!Filter::Stopped.accepts(TaskState::Failed));
    }

    fn info(id: TaskId, kind: TaskKind, bucket: &str, key: &str) -> TaskInfo {
        TaskInfo {
            id,
            kind,
            bucket: bucket.into(),
            key: key.into(),
            local_path: PathBuf::new(),
            size: 0,
            dest: None,
        }
    }

    #[test]
    fn writes_pending_only_counts_current_listing() {
        let mut tasks = Tasks::default();
        // Upload running in another prefix must not block refreshing `b/p/`.
        tasks.added(info(1, TaskKind::Upload, "b", "other/x"));
        tasks.state(1, TaskState::Running, None);
        assert!(!tasks.writes_pending_for("b", "p/"));
        // A delete queued under the listed prefix does block.
        tasks.added(info(2, TaskKind::Delete, "b", "p/a.txt"));
        assert!(tasks.writes_pending_for("b", "p/"));
        // Downloads never block, and finished writes do not either.
        tasks.added(info(3, TaskKind::Download, "b", "p/a.txt"));
        tasks.state(3, TaskState::Running, None);
        tasks.state(2, TaskState::Completed, None);
        assert!(!tasks.writes_pending_for("b", "p/"));
        // An upload running into the listed prefix itself must not block either: it
        // refreshes the listing when it completes.
        tasks.added(info(4, TaskKind::Upload, "b", "p/new.txt"));
        tasks.state(4, TaskState::Running, None);
        assert!(!tasks.writes_pending_for("b", "p/"));
    }
}
