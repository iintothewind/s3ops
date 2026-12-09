//! Options dialog (SET-1) and the transfer conflict prompt (TRF-9).

use std::path::PathBuf;

use eframe::egui::{self, Id, Modal, RichText, TextEdit};
use s3ops_core::config::{Settings, ThemeChoice};
use s3ops_core::transfer::{ConflictChoice, TaskKind};

use crate::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    General,
    Upload,
    Download,
    Network,
}

const TABS: [(Tab, &str); 4] = [
    (Tab::General, "General"),
    (Tab::Upload, "Upload"),
    (Tab::Download, "Download"),
    (Tab::Network, "Network"),
];

type Get = fn(&Settings) -> u32;
type Set = fn(&mut Settings, u32);

/// One numeric SET-1 key: (tab, key, label, hint, getter, setter). Ranges are enforced by
/// `Settings::validate`, the single source of truth; the hint only shows them.
const FIELDS: [(Tab, &str, &str, &str, Get, Set); 18] = [
    (
        Tab::General,
        "general.list_page_size",
        "Listing page size",
        "100–10000",
        |s| s.general.list_page_size,
        |s, v| s.general.list_page_size = v,
    ),
    (
        Tab::General,
        "general.search_max_results",
        "Search result limit",
        "100–1000000",
        |s| s.general.search_max_results,
        |s, v| s.general.search_max_results = v,
    ),
    (
        Tab::General,
        "general.presign_expiry_s",
        "Presigned URL expiry (s)",
        "1–604800",
        |s| s.general.presign_expiry_s,
        |s, v| s.general.presign_expiry_s = v,
    ),
    (
        Tab::Upload,
        "upload.concurrent_files",
        "Concurrent files",
        "1–32",
        |s| s.upload.concurrent_files,
        |s, v| s.upload.concurrent_files = v,
    ),
    (
        Tab::Upload,
        "upload.parts_per_file",
        "Parts per file",
        "1–32",
        |s| s.upload.parts_per_file,
        |s, v| s.upload.parts_per_file = v,
    ),
    (
        Tab::Upload,
        "upload.multipart_threshold_mib",
        "Multipart threshold (MiB)",
        "5–5120",
        |s| s.upload.multipart_threshold_mib,
        |s, v| s.upload.multipart_threshold_mib = v,
    ),
    (
        Tab::Upload,
        "upload.part_size_mib",
        "Part size (MiB)",
        "5–5120, raised so parts ≤ 10000",
        |s| s.upload.part_size_mib,
        |s, v| s.upload.part_size_mib = v,
    ),
    (
        Tab::Download,
        "download.concurrent_files",
        "Concurrent files",
        "1–32",
        |s| s.download.concurrent_files,
        |s, v| s.download.concurrent_files = v,
    ),
    (
        Tab::Download,
        "download.ranges_per_file",
        "Ranges per file",
        "1–32",
        |s| s.download.ranges_per_file,
        |s, v| s.download.ranges_per_file = v,
    ),
    (
        Tab::Download,
        "download.multithread_threshold_mib",
        "Multi-thread threshold (MiB)",
        "1–5120",
        |s| s.download.multithread_threshold_mib,
        |s, v| s.download.multithread_threshold_mib = v,
    ),
    (
        Tab::Download,
        "download.chunk_size_mib",
        "Chunk size (MiB)",
        "1–1024",
        |s| s.download.chunk_size_mib,
        |s, v| s.download.chunk_size_mib = v,
    ),
    (
        Tab::Network,
        "network.max_retries",
        "Max retries",
        "0–20",
        |s| s.network.max_retries,
        |s, v| s.network.max_retries = v,
    ),
    (
        Tab::Network,
        "network.retry_base_ms",
        "Retry base delay (ms)",
        "100–60000",
        |s| s.network.retry_base_ms,
        |s, v| s.network.retry_base_ms = v,
    ),
    (
        Tab::Network,
        "network.retry_max_ms",
        "Retry max delay (ms)",
        "1000–300000",
        |s| s.network.retry_max_ms,
        |s, v| s.network.retry_max_ms = v,
    ),
    (
        Tab::Network,
        "network.connect_timeout_s",
        "Connect timeout (s)",
        "1–120",
        |s| s.network.connect_timeout_s,
        |s, v| s.network.connect_timeout_s = v,
    ),
    (
        Tab::Network,
        "network.read_timeout_s",
        "Read timeout (s)",
        "5–600",
        |s| s.network.read_timeout_s,
        |s, v| s.network.read_timeout_s = v,
    ),
    (
        Tab::Network,
        "network.upload_limit_kibps",
        "Upload limit (KiB/s)",
        "0 = unlimited, max 10000000",
        |s| s.network.upload_limit_kibps,
        |s, v| s.network.upload_limit_kibps = v,
    ),
    (
        Tab::Network,
        "network.download_limit_kibps",
        "Download limit (KiB/s)",
        "0 = unlimited, max 10000000",
        |s| s.network.download_limit_kibps,
        |s, v| s.network.download_limit_kibps = v,
    ),
];

pub struct OptionsDialog {
    tab: Tab,
    base: Settings,
    texts: Vec<String>,
    use_acceleration: bool,
    /// Empty = the OS Downloads directory.
    default_dir: String,
    theme: ThemeChoice,
    pub save_error: Option<String>,
}

pub enum OptionsAction {
    Save(Settings),
    Cancel,
}

impl OptionsDialog {
    pub fn new(settings: &Settings) -> Self {
        Self {
            tab: Tab::General,
            texts: FIELDS.iter().map(|f| (f.4)(settings).to_string()).collect(),
            use_acceleration: settings.upload.use_acceleration,
            default_dir: settings
                .download
                .default_dir
                .as_ref()
                .map(|d| d.display().to_string())
                .unwrap_or_default(),
            theme: settings.general.theme,
            base: settings.clone(),
            save_error: None,
        }
    }

    /// The edited settings and the keys that are invalid (unparsable or out of range).
    fn edited(&self) -> (Settings, Vec<(String, String)>) {
        let mut s = self.base.clone();
        let mut bad = Vec::new();
        for (field, text) in FIELDS.iter().zip(&self.texts) {
            match text.trim().parse::<u32>() {
                Ok(v) => (field.5)(&mut s, v),
                Err(_) => bad.push((field.1.to_owned(), "must be a whole number".to_owned())),
            }
        }
        s.upload.use_acceleration = self.use_acceleration;
        s.general.theme = self.theme;
        let dir = self.default_dir.trim();
        s.download.default_dir = (!dir.is_empty()).then(|| PathBuf::from(dir));
        for issue in s.validate() {
            if !bad.iter().any(|(k, _)| *k == issue.field) {
                bad.push((issue.field, issue.message));
            }
        }
        (s, bad)
    }

    pub fn ui(&mut self, ctx: &egui::Context) -> Option<OptionsAction> {
        let (settings, bad) = self.edited();
        let issue = |key: &str| bad.iter().find(|(k, _)| k == key).map(|(_, m)| m.as_str());
        let mut action = None;
        Modal::new(Id::unique("options")).show(ctx, |ui| {
            ui.set_width(560.0);
            ui.heading("Options");
            ui.horizontal(|ui| {
                for (tab, label) in TABS {
                    let invalid = FIELDS.iter().any(|f| f.0 == tab && issue(f.1).is_some())
                        || (tab == Tab::Download && issue("download.default_dir").is_some());
                    let text = if invalid {
                        RichText::new(label).color(theme::error(ui))
                    } else {
                        RichText::new(label)
                    };
                    ui.selectable_value(&mut self.tab, tab, text);
                }
            });
            ui.separator();
            egui::Grid::new("options_grid")
                .num_columns(3)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    for (field, text) in FIELDS.iter().zip(self.texts.iter_mut()) {
                        if field.0 != self.tab {
                            continue;
                        }
                        ui.label(field.2);
                        let mut edit = TextEdit::singleline(text).desired_width(120.0);
                        if issue(field.1).is_some() {
                            edit = edit.text_color(theme::error(ui));
                        }
                        let response = ui.add(edit);
                        match issue(field.1) {
                            Some(message) => {
                                response.on_hover_text(message);
                                ui.label(RichText::new(field.3).color(theme::error(ui)));
                            }
                            None => {
                                ui.weak(field.3);
                            }
                        }
                        ui.end_row();
                    }
                    if self.tab == Tab::General {
                        ui.label("Theme");
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut self.theme, ThemeChoice::System, "System");
                            ui.radio_value(&mut self.theme, ThemeChoice::Light, "Light");
                            ui.radio_value(&mut self.theme, ThemeChoice::Dark, "Dark");
                        });
                        ui.end_row();
                    }
                    if self.tab == Tab::Upload {
                        ui.label("Transfer Acceleration");
                        ui.checkbox(&mut self.use_acceleration, "Use by default")
                            .on_hover_text("Accounts can override this; needs Acceleration enabled on the bucket");
                        ui.end_row();
                    }
                    if self.tab == Tab::Download {
                        ui.label("Default folder");
                        let mut edit = TextEdit::singleline(&mut self.default_dir)
                            .hint_text("OS Downloads folder")
                            .desired_width(260.0);
                        if issue("download.default_dir").is_some() {
                            edit = edit.text_color(theme::error(ui));
                        }
                        ui.add(edit);
                        if ui.button("Browse…").clicked()
                            && let Some(dir) = rfd::FileDialog::new()
                                .set_title("Default download folder")
                                .pick_folder()
                        {
                            self.default_dir = dir.display().to_string();
                        }
                        ui.end_row();
                    }
                });
            ui.add_space(6.0);
            ui.weak("Changes apply to files started after Save; running transfers keep their settings.");
            if let Some(e) = &self.save_error {
                ui.label(RichText::new(e).color(theme::error(ui)));
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.add_enabled(bad.is_empty(), egui::Button::new("Save")).clicked() {
                    action = Some(OptionsAction::Save(settings.clone()));
                }
                if ui.button("Cancel").clicked() {
                    action = Some(OptionsAction::Cancel);
                }
                if !bad.is_empty() {
                    ui.label(RichText::new(format!("{} invalid value(s)", bad.len())).color(theme::error(ui)));
                }
            });
        });
        action
    }
}

// ---------------------------------------------------------------------------------------------

/// Conflict prompt (TRF-9): the target of a transfer already exists.
pub struct ConflictDialog {
    pub prompt_id: u64,
    pub kind: TaskKind,
    pub path: String,
    pub apply_all: bool,
}

impl ConflictDialog {
    pub fn ui(&mut self, ctx: &egui::Context) -> Option<(ConflictChoice, bool)> {
        let mut choice = None;
        Modal::new(Id::unique("conflict")).show(ctx, |ui| {
            ui.set_width(560.0);
            let what = match self.kind {
                TaskKind::Download => "The download target already exists:",
                // Copy/Move overwrite without asking and Delete has no prompt; defensive default.
                TaskKind::Upload | TaskKind::Copy | TaskKind::Move | TaskKind::Delete => {
                    "An object with this key already exists:"
                }
            };
            ui.heading("File exists");
            ui.label(what);
            ui.add(egui::Label::new(RichText::new(&self.path).monospace()).wrap());
            ui.checkbox(&mut self.apply_all, "Apply to all conflicts of this transfer");
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Overwrite").clicked() {
                    choice = Some(ConflictChoice::Overwrite);
                }
                if ui.button("Skip").clicked() {
                    choice = Some(ConflictChoice::Skip);
                }
                if ui
                    .button("Rename")
                    .on_hover_text("Adds “ (1)” before the extension")
                    .clicked()
                {
                    choice = Some(ConflictChoice::Rename);
                }
            });
        });
        choice.map(|c| (c, self.apply_all))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_numeric_setting_has_a_field() {
        let keys: Vec<&str> = FIELDS.iter().map(|f| f.1).collect();
        let mut s = Settings::default();
        for f in &FIELDS {
            (f.5)(&mut s, 0);
        }
        // Every key the validator knows (except the directory) is editable here.
        let mut invalid: Vec<String> = s.validate().into_iter().map(|i| i.field).collect();
        invalid.sort();
        let zero_allowed = [
            "network.download_limit_kibps",
            "network.max_retries",
            "network.upload_limit_kibps",
        ];
        let mut expected: Vec<&str> = keys.iter().copied().filter(|k| !zero_allowed.contains(k)).collect();
        expected.sort();
        assert_eq!(invalid, expected);
    }

    #[test]
    fn invalid_input_blocks_save() {
        let mut d = OptionsDialog::new(&Settings::default());
        assert!(d.edited().1.is_empty());
        // SET-1 AC: 0 concurrent uploads disables Save.
        let i = FIELDS.iter().position(|f| f.1 == "upload.concurrent_files").unwrap();
        d.texts[i] = "0".into();
        assert_eq!(d.edited().1[0].0, "upload.concurrent_files");
        d.texts[i] = "abc".into();
        assert_eq!(d.edited().1[0].0, "upload.concurrent_files");
        d.texts[i] = " 8 ".into();
        d.default_dir = "relative/dir".into();
        let (s, bad) = d.edited();
        assert_eq!(bad[0].0, "download.default_dir");
        assert_eq!(s.upload.concurrent_files, 8);
    }
}
