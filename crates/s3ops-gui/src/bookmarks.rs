//! Manage Bookmarks dialog (FIL-8): rename, reorder and delete the active account's bookmarks.

use eframe::egui::{self, Id, Modal, RichText, TextEdit};
use s3ops_core::config::{Bookmark, default_bookmark_name};

use crate::theme::icons;

pub struct BookmarksDialog {
    pub account_name: String,
    items: Vec<Bookmark>,
}

pub enum BookmarksAction {
    Save(Vec<Bookmark>),
    Cancel,
}

impl BookmarksDialog {
    /// Edits a copy; nothing changes until Save.
    pub fn new(account_name: String, bookmarks: &[Bookmark]) -> Self {
        Self {
            account_name,
            items: bookmarks.to_vec(),
        }
    }

    pub fn ui(&mut self, ctx: &egui::Context) -> Option<BookmarksAction> {
        let mut action = None;
        let mut moved: Option<(usize, usize)> = None;
        let mut removed = None;
        Modal::new(Id::unique("manage_bookmarks")).show(ctx, |ui| {
            ui.set_width(640.0);
            ui.heading(format!("Bookmarks — {}", self.account_name));
            ui.add_space(4.0);
            if self.items.is_empty() {
                ui.weak("No bookmarks. Open a folder and press the star next to the path (Ctrl+D) to add one.");
            }
            egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                egui::Grid::new("bookmarks_grid")
                    .num_columns(3)
                    .striped(true)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        let last = self.items.len().saturating_sub(1);
                        for (i, b) in self.items.iter_mut().enumerate() {
                            let hint = default_bookmark_name(&b.bucket, &b.prefix);
                            // Grid cells otherwise shrink the field to its text.
                            ui.add_sized([180.0, 20.0], TextEdit::singleline(&mut b.name).hint_text(hint));
                            ui.label(RichText::new(b.location()).monospace());
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(i > 0, egui::Button::new(icons::ARROW_UP))
                                    .on_hover_text("Move up")
                                    .clicked()
                                {
                                    moved = Some((i, i - 1));
                                }
                                if ui
                                    .add_enabled(i < last, egui::Button::new(icons::ARROW_DOWN))
                                    .on_hover_text("Move down")
                                    .clicked()
                                {
                                    moved = Some((i, i + 1));
                                }
                                if ui.button(icons::X).on_hover_text("Delete").clicked() {
                                    removed = Some(i);
                                }
                            });
                            ui.end_row();
                        }
                    });
            });
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    action = Some(BookmarksAction::Save(finalized(&self.items)));
                }
                if ui.button("Cancel").clicked() {
                    action = Some(BookmarksAction::Cancel);
                }
            });
        });
        if let Some((from, to)) = moved {
            self.items.swap(from, to);
        }
        if let Some(i) = removed {
            self.items.remove(i);
        }
        action
    }
}

/// Trimmed names; a blank name falls back to the folder name.
fn finalized(items: &[Bookmark]) -> Vec<Bookmark> {
    items
        .iter()
        .map(|b| {
            let name = b.name.trim();
            Bookmark {
                name: if name.is_empty() {
                    default_bookmark_name(&b.bucket, &b.prefix)
                } else {
                    name.to_owned()
                },
                ..b.clone()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_names_fall_back_to_the_folder_name() {
        let mut a = Bookmark::new("bk", "p/clips/");
        a.name = "  ".into();
        let mut b = Bookmark::new("bk", "");
        b.name = " Root ".into();
        let names: Vec<String> = finalized(&[a, b]).into_iter().map(|b| b.name).collect();
        assert_eq!(names, ["clips", "Root"]);
    }
}
