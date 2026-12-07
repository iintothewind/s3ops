//! File list of the current page (FIL-1): `..`, folders, files; sortable columns; selection.

use std::collections::BTreeSet;

use eframe::egui::{self, Align, Button, Layout, Modifiers, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use s3ops_core::format::{file_type, human_size, local_time};
use s3ops_core::s3::{Page, child_name};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
    Parent,
    Folder(String),
    File(String),
}

struct Row {
    kind: RowKind,
    name: String,
    size: u64,
    size_text: String,
    type_text: String,
    modified: Option<i64>,
    modified_text: String,
    class: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortColumn {
    Name,
    Size,
    Type,
    Modified,
    Class,
}

const COLUMNS: [(SortColumn, &str); 5] = [
    (SortColumn::Name, "Name"),
    (SortColumn::Size, "Size"),
    (SortColumn::Type, "Type"),
    (SortColumn::Modified, "Last Modified"),
    (SortColumn::Class, "Storage Class"),
];

#[derive(Default)]
pub struct FileTable {
    rows: Vec<Row>,
    sort: Option<(SortColumn, bool)>,
    selected: BTreeSet<usize>,
    anchor: Option<usize>,
    files: usize,
    folders: usize,
    bytes: u64,
}

impl FileTable {
    /// Rebuilds rows for `page` (display strings are computed once per page, not per frame).
    pub fn set_page(&mut self, prefix: &str, page: Option<&Page>) {
        self.rows.clear();
        self.selected.clear();
        self.anchor = None;
        (self.files, self.folders, self.bytes) = (0, 0, 0);
        if !prefix.is_empty() {
            self.rows.push(Row {
                kind: RowKind::Parent,
                name: "..".into(),
                size: 0,
                size_text: String::new(),
                type_text: String::new(),
                modified: None,
                modified_text: String::new(),
                class: String::new(),
            });
        }
        let Some(page) = page else { return };
        for folder in &page.folders {
            self.rows.push(Row {
                kind: RowKind::Folder(folder.clone()),
                name: child_name(prefix, folder).to_owned(),
                size: 0,
                size_text: String::new(),
                type_text: "Folder".into(),
                modified: None,
                modified_text: String::new(),
                class: String::new(),
            });
        }
        for object in &page.objects {
            let name = child_name(prefix, &object.key).to_owned();
            self.rows.push(Row {
                kind: RowKind::File(object.key.clone()),
                size: object.size,
                size_text: human_size(object.size),
                type_text: file_type(&name),
                modified: object.last_modified,
                modified_text: object.last_modified.map(local_time).unwrap_or_default(),
                class: object.storage_class.clone().unwrap_or_default(),
                name,
            });
            self.bytes += object.size;
        }
        self.folders = page.folders.len();
        self.files = page.objects.len();
        self.apply_sort();
    }

    /// `N files (X) and M folders on this page`.
    pub fn summary(&self) -> String {
        format!(
            "{} files ({}) and {} folders on this page",
            self.files,
            human_size(self.bytes),
            self.folders
        )
    }

    pub fn select_all(&mut self) {
        let first = usize::from(self.rows.first().is_some_and(|r| r.kind == RowKind::Parent));
        self.selected = (first..self.rows.len()).collect();
    }

    /// Row that Enter opens: the last clicked one.
    pub fn focused(&self) -> Option<RowKind> {
        self.anchor.and_then(|i| self.rows.get(i)).map(|r| r.kind.clone())
    }

    fn apply_sort(&mut self) {
        let (column, ascending) = self.sort.unwrap_or((SortColumn::Name, true));
        let rank = |k: &RowKind| match k {
            RowKind::Parent => 0,
            RowKind::Folder(_) => 1,
            RowKind::File(_) => 2,
        };
        self.rows.sort_by(|a, b| {
            let by_column = match column {
                SortColumn::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                SortColumn::Size => a.size.cmp(&b.size),
                SortColumn::Type => a.type_text.cmp(&b.type_text),
                SortColumn::Modified => a.modified.cmp(&b.modified),
                SortColumn::Class => a.class.cmp(&b.class),
            };
            let by_column = if ascending { by_column } else { by_column.reverse() };
            rank(&a.kind)
                .cmp(&rank(&b.kind))
                .then(by_column)
                .then_with(|| a.name.cmp(&b.name))
        });
    }

    fn click(&mut self, index: usize, modifiers: Modifiers) {
        if modifiers.shift {
            let from = self.anchor.unwrap_or(index);
            self.selected = (from.min(index)..=from.max(index)).collect();
        } else if modifiers.command {
            if !self.selected.remove(&index) {
                self.selected.insert(index);
            }
            self.anchor = Some(index);
        } else {
            self.selected = BTreeSet::from([index]);
            self.anchor = Some(index);
        }
    }

    /// Draws the table; returns the row to open (double click).
    pub fn ui(&mut self, ui: &mut egui::Ui) -> Option<RowKind> {
        // Selectable text would swallow the row's clicks and double clicks.
        ui.style_mut().interaction.selectable_labels = false;
        let modifiers = ui.input(|i| i.modifiers);
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let mut sort_clicked = None;
        let mut clicked = None;
        let mut opened = None;

        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::initial(380.0).at_least(120.0).clip(true))
            .column(Column::initial(100.0).at_least(60.0))
            .column(Column::initial(100.0).at_least(60.0).clip(true))
            .column(Column::initial(150.0).at_least(100.0))
            .column(Column::remainder().at_least(90.0).clip(true))
            .header(row_height + 4.0, |mut header| {
                for (column, title) in COLUMNS {
                    header.col(|ui| {
                        let arrow = match self.sort {
                            Some((c, true)) if c == column => " ⏶",
                            Some((c, false)) if c == column => " ⏷",
                            _ => "",
                        };
                        let button = Button::new(RichText::new(format!("{title}{arrow}")).strong()).frame(false);
                        if ui.add(button).on_hover_text("Sorts the current page only").clicked() {
                            sort_clicked = Some(column);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, self.rows.len(), |mut row| {
                    let index = row.index();
                    let r = &self.rows[index];
                    row.set_selected(self.selected.contains(&index));
                    let icon = match r.kind {
                        RowKind::Parent => "⬆",
                        RowKind::Folder(_) => "📁",
                        RowKind::File(_) => "📄",
                    };
                    row.col(|ui| {
                        ui.label(format!("{icon} {}", r.name));
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.label(&r.size_text));
                    });
                    row.col(|ui| {
                        ui.label(&r.type_text);
                    });
                    row.col(|ui| {
                        ui.label(&r.modified_text);
                    });
                    row.col(|ui| {
                        ui.label(&r.class);
                    });
                    let response = row.response();
                    if response.double_clicked() {
                        opened = Some(r.kind.clone());
                    } else if response.clicked() {
                        clicked = Some(index);
                    }
                });
            });

        if let Some(column) = sort_clicked {
            let ascending = !matches!(self.sort, Some((c, true)) if c == column);
            self.sort = Some((column, ascending));
            let keep: Vec<RowKind> = self.selected.iter().map(|&i| self.rows[i].kind.clone()).collect();
            self.apply_sort();
            self.selected = (0..self.rows.len())
                .filter(|&i| keep.contains(&self.rows[i].kind))
                .collect();
            self.anchor = None;
        }
        if let Some(index) = clicked {
            self.click(index, modifiers);
        }
        opened
    }
}
