//! Visual theme: Inter + Phosphor fonts, Fluent-style light and dark styles (`general.theme`).

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, RichText,
    Shadow, Stroke, TextStyle, Theme, ThemePreference, Visuals,
};
use s3ops_core::config::ThemeChoice;

pub use egui_phosphor::regular as icons;

const SEMIBOLD: &str = "semibold";
/// Folder icons and the "bookmarked" star; readable on both backgrounds.
pub const GOLD: Color32 = Color32::from_rgb(0xDC, 0xA0, 0x3C);

/// Register fonts and install custom styles for both light and dark themes. Call once at
/// startup before any UI is drawn.
pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "inter".to_owned(),
        FontData::from_static(include_bytes!("../../../assets/fonts/Inter-Regular.ttf")).into(),
    );
    fonts.font_data.insert(
        "inter-semibold".to_owned(),
        FontData::from_static(include_bytes!("../../../assets/fonts/Inter-SemiBold.ttf")).into(),
    );
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);

    // Text font first, Phosphor second — egui's expected order. The bundled Inter TTFs
    // had their PUA cmap range U+E000–U+F8FF stripped once with fontTools (1490 icon
    // mappings each); otherwise egui resolves phosphor codepoints like U+E036 to
    // Inter's composed accented letters and icons render as stray text.
    let tail: Vec<String> = fonts
        .families
        .remove(&FontFamily::Proportional)
        .unwrap_or_default()
        .into_iter()
        .filter(|k| k != "inter" && k != "phosphor")
        .collect();
    let mut proportional = vec!["inter".to_owned(), "phosphor".to_owned()];
    proportional.extend(tail);
    fonts.families.insert(FontFamily::Proportional, proportional.clone());

    let mut semibold_families = proportional;
    semibold_families[0] = "inter-semibold".to_owned();
    fonts.families.insert(FontFamily::Name(SEMIBOLD.into()), semibold_families);
    ctx.set_fonts(fonts);

    ctx.set_style_of(Theme::Light, style(Theme::Light));
    ctx.set_style_of(Theme::Dark, style(Theme::Dark));
}

/// Switch between the system setting and a fixed light/dark theme.
pub fn apply(ctx: &egui::Context, choice: ThemeChoice) {
    let preference = match choice {
        ThemeChoice::System => ThemePreference::System,
        ThemeChoice::Light => ThemePreference::Light,
        ThemeChoice::Dark => ThemePreference::Dark,
    };
    ctx.set_theme(preference);
}

fn style(theme: Theme) -> egui::Style {
    let mut style = egui::Style::default();
    let proportional = FontFamily::Proportional.clone();
    let heading_family = FontFamily::Name(SEMIBOLD.into());
    style.text_styles = [
        (TextStyle::Small, FontId::new(11.0, proportional.clone())),
        (TextStyle::Body, FontId::new(13.0, proportional.clone())),
        (TextStyle::Button, FontId::new(13.0, proportional.clone())),
        (TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace)),
        (TextStyle::Heading, FontId::new(16.0, heading_family.clone())),
    ]
    .into();

    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 4.0);
    style.spacing.interact_size.y = 24.0;
    style.spacing.indent = 16.0;
    style.spacing.menu_margin = Margin::same(6);
    style.spacing.window_margin = Margin::same(16);

    let mut visuals = palette(theme);
    for widgets in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widgets.corner_radius = CornerRadius::same(4);
        widgets.expansion = 0.0;
    }
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.menu_corner_radius = CornerRadius::same(6);
    visuals.window_shadow = Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(40),
    };
    visuals.popup_shadow = Shadow {
        offset: [0, 4],
        blur: 12,
        spread: 0,
        color: Color32::from_black_alpha(30),
    };
    style.visuals = visuals;
    style
}

fn palette(theme: Theme) -> Visuals {
    let mut v = if theme == Theme::Light {
        Visuals::light()
    } else {
        Visuals::dark()
    };
    match theme {
        Theme::Light => {
            v.panel_fill = Color32::from_rgb(0xF7, 0xF7, 0xF7);
            v.window_fill = Color32::from_rgb(0xFF, 0xFF, 0xFF);
            v.extreme_bg_color = Color32::from_rgb(0xFF, 0xFF, 0xFF);
            v.faint_bg_color = Color32::from_rgb(0xFA, 0xFA, 0xFA);
            v.text_edit_bg_color = Some(Color32::from_rgb(0xFF, 0xFF, 0xFF));
            v.override_text_color = Some(Color32::from_rgb(0x1F, 0x1F, 0x1F));
            v.hyperlink_color = Color32::from_rgb(0x0F, 0x6C, 0xBD);
            v.selection.bg_fill = Color32::from_rgb(0xCF, 0xE4, 0xFA);
            v.selection.stroke = Stroke::new(1.0, Color32::from_rgb(0x0F, 0x6C, 0xBD));
            v.error_fg_color = Color32::from_rgb(0xC4, 0x2B, 0x1C);
            v.warn_fg_color = Color32::from_rgb(0x9D, 0x5D, 0x00);

            let divider = Stroke::new(1.0, Color32::from_rgb(0xE0, 0xE0, 0xE0));
            v.widgets.noninteractive.bg_stroke = divider;
            widget_state(&mut v.widgets.inactive, Color32::WHITE, Stroke::new(1.0, Color32::from_rgb(0xD1, 0xD1, 0xD1)));
            widget_state(&mut v.widgets.hovered, Color32::from_rgb(0xF0, 0xF0, 0xF0), Stroke::new(1.0, Color32::from_rgb(0xC7, 0xC7, 0xC7)));
            widget_state(&mut v.widgets.active, Color32::from_rgb(0xE0, 0xE0, 0xE0), Stroke::new(1.0, Color32::from_rgb(0xB3, 0xB3, 0xB3)));
            widget_state(&mut v.widgets.open, Color32::from_rgb(0xE0, 0xE0, 0xE0), Stroke::new(1.0, Color32::from_rgb(0xB3, 0xB3, 0xB3)));

            v.table.header_fill = Color32::from_rgb(0xF3, 0xF3, 0xF3);
            v.table.header_stroke = divider;
            v.table.hovered_row_fill = Some(Color32::from_rgb(0xF0, 0xF0, 0xF0));
            v.table.selected_row_fill = Some(Color32::from_rgb(0xCF, 0xE4, 0xFA));
            v.window_stroke = divider;
        }
        Theme::Dark => {
            v.panel_fill = Color32::from_rgb(0x20, 0x20, 0x20);
            v.window_fill = Color32::from_rgb(0x2B, 0x2B, 0x2B);
            v.extreme_bg_color = Color32::from_rgb(0x1C, 0x1C, 0x1C);
            v.faint_bg_color = Color32::from_rgb(0x26, 0x26, 0x26);
            v.text_edit_bg_color = Some(Color32::from_rgb(0x1C, 0x1C, 0x1C));
            v.override_text_color = Some(Color32::from_rgb(0xE6, 0xE6, 0xE6));
            v.hyperlink_color = Color32::from_rgb(0x60, 0xCD, 0xFF);
            v.selection.bg_fill = Color32::from_rgb(0x26, 0x4F, 0x78);
            v.selection.stroke = Stroke::new(1.0, Color32::from_rgb(0x60, 0xCD, 0xFF));
            v.error_fg_color = Color32::from_rgb(0xFF, 0x99, 0xA4);
            v.warn_fg_color = Color32::from_rgb(0xFC, 0xE1, 0x00);

            let divider = Stroke::new(1.0, Color32::from_rgb(0x3A, 0x3A, 0x3A));
            v.widgets.noninteractive.bg_stroke = divider;
            widget_state(&mut v.widgets.inactive, Color32::from_rgb(0x2D, 0x2D, 0x2D), Stroke::new(1.0, Color32::from_rgb(0x3F, 0x3F, 0x3F)));
            widget_state(&mut v.widgets.hovered, Color32::from_rgb(0x38, 0x38, 0x38), Stroke::new(1.0, Color32::from_rgb(0x4A, 0x4A, 0x4A)));
            widget_state(&mut v.widgets.active, Color32::from_rgb(0x44, 0x44, 0x44), Stroke::new(1.0, Color32::from_rgb(0x55, 0x55, 0x55)));
            widget_state(&mut v.widgets.open, Color32::from_rgb(0x44, 0x44, 0x44), Stroke::new(1.0, Color32::from_rgb(0x55, 0x55, 0x55)));

            v.table.header_fill = Color32::from_rgb(0x2B, 0x2B, 0x2B);
            v.table.header_stroke = divider;
            v.table.hovered_row_fill = Some(Color32::from_rgb(0x2A, 0x2D, 0x2E));
            v.table.selected_row_fill = Some(Color32::from_rgb(0x26, 0x4F, 0x78));
            v.window_stroke = divider;
        }
    }
    v
}

fn widget_state(state: &mut egui::style::WidgetVisuals, bg_fill: Color32, bg_stroke: Stroke) {
    state.weak_bg_fill = bg_fill;
    state.bg_fill = bg_fill;
    state.bg_stroke = bg_stroke;
}

pub fn error(ui: &egui::Ui) -> Color32 {
    ui.visuals().error_fg_color
}

pub fn warn(ui: &egui::Ui) -> Color32 {
    ui.visuals().warn_fg_color
}

pub fn success(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_rgb(0x6C, 0xCB, 0x5F)
    } else {
        Color32::from_rgb(0x0F, 0x7B, 0x0F)
    }
}

pub fn accent(ui: &egui::Ui) -> Color32 {
    ui.visuals().hyperlink_color
}

/// Semibold text: the Heading family (an `Arc` clone, no allocation).
pub fn semibold(ui: &egui::Ui, text: impl Into<String>) -> RichText {
    let family = ui.style().text_styles[&TextStyle::Heading].family.clone();
    RichText::new(text).family(family)
}

/// Full-width navigation row (bucket list, sidebar bookmarks), Explorer-style: tinted icon,
/// left-aligned label, frame only when hovered or selected, long names truncated.
pub fn nav_item(ui: &mut egui::Ui, selected: bool, icon: &str, icon_color: Color32, label: &str) -> egui::Response {
    let icon = RichText::new(icon).size(15.0).color(icon_color);
    let button = egui::Button::selectable(selected, (icon, label, egui::Atom::grow()))
        .min_size(egui::vec2(ui.available_width(), 26.0))
        .truncate();
    ui.add(button)
}
