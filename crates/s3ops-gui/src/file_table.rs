//! File list (FIL-1): `..`, folders, files of the current page, or recursive search results
//! (FIL-4). Sortable columns, page filter, selection.

use std::collections::BTreeSet;

use eframe::egui::{self, Align, Button, Layout, Modifiers, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use s3ops_core::format::{file_type, human_size, local_time};
use s3ops_core::storage::{ObjectInfo, Page, child_name};

use crate::theme;
use crate::theme::icons;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
    Parent,
    Folder(String),
    File(String),
}

struct Row {
    kind: RowKind,
    name: String,
    /// Lower-cased name for the page filter.
    needle: String,
    size: u64,
    size_text: String,
    type_text: String,
    modified: Option<i64>,
    modified_text: String,
    class: String,
}

impl Row {
    fn parent() -> Self {
        Self::plain(RowKind::Parent, "..".into(), String::new())
    }

    fn folder(prefix: &str, folder: &str) -> Self {
        Self::plain(
            RowKind::Folder(folder.to_owned()),
            child_name(prefix, folder).to_owned(),
            "Folder".into(),
        )
    }

    fn plain(kind: RowKind, name: String, type_text: String) -> Self {
        Self {
            kind,
            needle: name.to_lowercase(),
            name,
            size: 0,
            size_text: String::new(),
            type_text,
            modified: None,
            modified_text: String::new(),
            class: String::new(),
        }
    }

    /// `name` is the file name in a listing, the path below the prefix in search results.
    fn file(object: &ObjectInfo, name: String) -> Self {
        Self {
            kind: RowKind::File(object.key.clone()),
            needle: name.to_lowercase(),
            size: object.size,
            size_text: human_size(object.size),
            type_text: file_type(&name),
            modified: object.last_modified,
            modified_text: object.last_modified.map(local_time).unwrap_or_default(),
            class: object.storage_class.clone().unwrap_or_default(),
            name,
        }
    }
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

/// What a table interaction asks the app to do (`ui` returns at most one per frame).
#[derive(Clone)]
pub enum TableEvent {
    /// Double click: open the row (folder navigation, `..`).
    Open(RowKind),
    /// Right click on a row (selection adjusted to include it) or on the empty space below the
    /// rows (selection cleared); carries the pointer position for the context menu.
    Context(egui::Pos2),
}

#[derive(Default)]
pub struct FileTable {
    rows: Vec<Row>,
    /// Indices into `rows` that pass the filter, in display order.
    visible: Vec<usize>,
    filter: String,
    sort: Option<(SortColumn, bool)>,
    selected: BTreeSet<usize>,
    anchor: Option<usize>,
    files: usize,
    folders: usize,
    bytes: u64,
    /// The last column holds file permissions (SFTP) instead of the storage class.
    pub permissions: bool,
}

impl FileTable {
    /// Rows for a listing page (display strings are computed once per page, not per frame).
    pub fn set_page(&mut self, prefix: &str, page: Option<&Page>) {
        self.rows.clear();
        if !prefix.is_empty() {
            self.rows.push(Row::parent());
        }
        if let Some(page) = page {
            self.rows.extend(page.folders.iter().map(|f| Row::folder(prefix, f)));
            self.rows.extend(
                page.objects
                    .iter()
                    .map(|o| Row::file(o, child_name(prefix, &o.key).to_owned())),
            );
        }
        self.rebuild();
    }

    /// Rows for recursive search results; names are paths below `prefix`.
    pub fn set_search_results(&mut self, prefix: &str, objects: &[ObjectInfo]) {
        self.rows.clear();
        self.rows.extend(objects.iter().map(|o| {
            let name = o.key.strip_prefix(prefix).unwrap_or(&o.key).to_owned();
            Row::file(o, name)
        }));
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.selected.clear();
        self.anchor = None;
        self.folders = self
            .rows
            .iter()
            .filter(|r| matches!(r.kind, RowKind::Folder(_)))
            .count();
        self.files = self.rows.iter().filter(|r| matches!(r.kind, RowKind::File(_))).count();
        self.bytes = self.rows.iter().map(|r| r.size).sum();
        self.apply_sort();
    }

    /// Case-insensitive substring filter over names (FIL-4 mode A); `..` always stays.
    pub fn set_filter(&mut self, filter: &str) {
        let filter = filter.trim().to_lowercase();
        if filter != self.filter {
            self.filter = filter;
            self.selected.clear();
            self.anchor = None;
            self.update_visible();
        }
    }

    fn update_visible(&mut self) {
        let filter = &self.filter;
        self.visible = (0..self.rows.len())
            .filter(|&i| {
                let r = &self.rows[i];
                filter.is_empty() || r.kind == RowKind::Parent || r.needle.contains(filter.as_str())
            })
            .collect();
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

    /// Files and size of all rows (search results).
    pub fn totals(&self) -> (usize, u64) {
        (self.files, self.bytes)
    }

    pub fn select_all(&mut self) {
        self.selected = self
            .visible
            .iter()
            .copied()
            .filter(|&i| self.rows[i].kind != RowKind::Parent)
            .collect();
    }

    /// Row that Enter opens: the last clicked one.
    pub fn focused(&self) -> Option<RowKind> {
        self.anchor.and_then(|i| self.rows.get(i)).map(|r| r.kind.clone())
    }

    /// Key of the only selected row when it is a file (drives the Properties dock, FIL-6).
    pub fn single_file(&self) -> Option<&str> {
        match (self.selected.len(), self.selected.first()) {
            (1, Some(&i)) => match &self.rows[i].kind {
                RowKind::File(key) => Some(key),
                _ => None,
            },
            _ => None,
        }
    }

    /// The selected row when it is exactly one file or folder (drives Rename).
    pub fn sole_selection(&self) -> Option<RowKind> {
        match (self.selected.len(), self.selected.first()) {
            (1, Some(&i)) if !matches!(self.rows[i].kind, RowKind::Parent) => Some(self.rows[i].kind.clone()),
            _ => None,
        }
    }

    /// Keys of all selected files.
    pub fn selected_files(&self) -> Vec<String> {
        self.selected
            .iter()
            .filter_map(|&i| match &self.rows[i].kind {
                RowKind::File(key) => Some(key.clone()),
                _ => None,
            })
            .collect()
    }

    /// True when a file or folder is selected.
    pub fn has_selection(&self) -> bool {
        self.selected.iter().any(|&i| self.rows[i].kind != RowKind::Parent)
    }

    /// Selected files as `(key, size)` and selected folders as prefixes (FIL-3).
    pub fn selected_items(&self) -> (Vec<(String, u64)>, Vec<String>) {
        let (mut files, mut folders) = (Vec::new(), Vec::new());
        for &i in &self.selected {
            match &self.rows[i].kind {
                RowKind::File(key) => files.push((key.clone(), self.rows[i].size)),
                RowKind::Folder(prefix) => folders.push(prefix.clone()),
                RowKind::Parent => {}
            }
        }
        (files, folders)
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
                SortColumn::Name => a.needle.cmp(&b.needle),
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
        self.update_visible();
    }

    fn click(&mut self, index: usize, modifiers: Modifiers) {
        if modifiers.shift {
            let from = self.anchor.unwrap_or(index);
            let (lo, hi) = (
                self.position(from).min(self.position(index)),
                self.position(from).max(self.position(index)),
            );
            self.selected = self.visible[lo..=hi].iter().copied().collect();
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

    /// Display position of row `index` (rows hidden by the filter are never clicked).
    fn position(&self, index: usize) -> usize {
        self.visible.iter().position(|&i| i == index).unwrap_or(0)
    }

    /// Draws the table; returns what to do about a double click or a right click.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> Option<TableEvent> {
        // Selectable text would swallow the row's clicks and double clicks.
        ui.style_mut().interaction.selectable_labels = false;
        let modifiers = ui.input(|i| i.modifiers);
        let weak_icon = ui.visuals().weak_text_color();
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 10.0;
        let mut sort_clicked = None;
        let mut clicked = None;
        let mut opened = None;
        let mut right_clicked = None;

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
            .header(row_height, |mut header| {
                for (column, title) in COLUMNS {
                    let title = match column {
                        SortColumn::Class if self.permissions => "Permissions",
                        _ => title,
                    };
                    header.col(|ui| {
                        let arrow = match self.sort {
                            Some((c, true)) if c == column => format!(" {}", icons::CARET_UP),
                            Some((c, false)) if c == column => format!(" {}", icons::CARET_DOWN),
                            _ => String::new(),
                        };
                        let button = Button::new(theme::semibold(ui, format!("{title}{arrow}"))).frame(false);
                        if ui.add(button).on_hover_text("Sorts the current page only").clicked() {
                            sort_clicked = Some(column);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, self.visible.len(), |mut row| {
                    let index = self.visible[row.index()];
                    let r = &self.rows[index];
                    row.set_selected(self.selected.contains(&index));
                    let glyph = match r.kind {
                        RowKind::Parent => icons::ARROW_BEND_LEFT_UP,
                        RowKind::Folder(_) => icons::FOLDER,
                        RowKind::File(_) => icons::FILE,
                    };
                    let icon_color = match r.kind {
                        RowKind::Folder(_) => theme::GOLD,
                        _ => weak_icon,
                    };
                    row.col(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(glyph).color(icon_color));
                            ui.label(&r.name);
                        });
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
                    } else if response.secondary_clicked() {
                        right_clicked = Some((index, response.interact_pointer_pos()));
                    }
                });
            });

        // Empty space below the rows (the table shrinks to its rows: egui_extras auto_shrink default).
        let blank = ui.available_rect_before_wrap();
        let mut blank_pos = None;
        if blank.height() > 0.0 {
            let response = ui.interact(blank, ui.scope_id().with("file_table_blank"), Sense::click());
            if response.secondary_clicked() {
                blank_pos = response.interact_pointer_pos();
            }
        }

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
        // A right click outside the current selection makes that row the only selection, so the
        // context menu acts on what was pointed at.
        if let Some((index, _)) = right_clicked
            && !self.selected.contains(&index)
        {
            self.selected = BTreeSet::from([index]);
            self.anchor = Some(index);
        }
        // Right click on the empty space clears the selection (Copy/Cut/Delete go disabled), like Explorer.
        if let Some(pos) = blank_pos {
            self.selected.clear();
            self.anchor = None;
            return Some(TableEvent::Context(pos));
        }
        match (opened, right_clicked) {
            (_, Some((_, Some(pos)))) => Some(TableEvent::Context(pos)),
            (Some(row), _) => Some(TableEvent::Open(row)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(key: &str, size: u64) -> ObjectInfo {
        ObjectInfo {
            key: key.into(),
            size,
            last_modified: None,
            storage_class: None,
        }
    }

    fn names(t: &FileTable) -> Vec<&str> {
        t.visible.iter().map(|&i| t.rows[i].name.as_str()).collect()
    }

    #[test]
    fn filter_keeps_parent_and_matches_case_insensitively() {
        let mut t = FileTable::default();
        let page = Page {
            folders: vec!["p/Video/".into()],
            objects: vec![object("p/clip.MP4", 1), object("p/notes.txt", 2)],
            next_token: None,
        };
        t.set_page("p/", Some(&page));
        t.set_filter("mp4");
        assert_eq!(names(&t), ["..", "clip.MP4"]);
        t.set_filter("VID");
        assert_eq!(names(&t), ["..", "Video"]);
        t.set_filter("");
        assert_eq!(names(&t).len(), 4);
    }

    #[test]
    fn search_rows_show_relative_paths_and_selection_lists_files() {
        let mut t = FileTable::default();
        t.set_search_results("p/", &[object("p/b/x.mp4", 5), object("p/a.mp4", 7)]);
        assert_eq!(names(&t), ["a.mp4", "b/x.mp4"]);
        assert_eq!(t.totals(), (2, 12));
        t.select_all();
        assert_eq!(t.selected_files(), ["p/a.mp4", "p/b/x.mp4"]);
        assert_eq!(t.single_file(), None);
        t.click(t.visible[1], Modifiers::NONE);
        assert_eq!(t.single_file(), Some("p/b/x.mp4"));
    }
}
