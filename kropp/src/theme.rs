use eframe::egui::{
    self, Color32, FontFamily, FontId, Margin, Response, RichText, Rounding, Stroke, TextStyle, Ui,
    Vec2,
};

// Crisp minimal light palette (zero-radius architectural utility style)
pub const BG: Color32 = Color32::from_rgb(0xF6, 0xF7, 0xF8);
pub const SURFACE: Color32 = Color32::from_rgb(0xFF, 0xFF, 0xFF);
pub const SURFACE_HOVER: Color32 = Color32::from_rgb(0xEC, 0xEE, 0xF2);
pub const BORDER: Color32 = Color32::from_rgb(0xD0, 0xD4, 0xDC);
pub const BORDER_HOVER: Color32 = Color32::from_rgb(0x88, 0x90, 0x9E);
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0x14, 0x16, 0x1A);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x5C, 0x63, 0x70);
pub const ACCENT: Color32 = Color32::from_rgb(0x09, 0x69, 0xDA);
pub const ACCENT_FILL: Color32 = Color32::from_rgb(0xEA, 0xF2, 0xFC);
pub const STATUS_RUNNING: Color32 = Color32::from_rgb(0x1A, 0x7F, 0x37);
pub const STATUS_STOPPED: Color32 = Color32::from_rgb(0x8C, 0x95, 0x9F);
pub const ERROR: Color32 = Color32::from_rgb(0xCF, 0x22, 0x2E);

pub const RADIUS: Rounding = Rounding::ZERO;
pub const LABEL_COL_WIDTH: f32 = 84.0;

const JP_FALLBACK_FONT_NAME: &str = "jp_fallback";
const WINDOWS_JP_FONT_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\YuGothM.ttc",
    r"C:\Windows\Fonts\meiryo.ttc",
    r"C:\Windows\Fonts\YuGothR.ttc",
    r"C:\Windows\Fonts\msgothic.ttc",
    r"C:\Windows\Fonts\BIZ-UDGothicR.ttc",
];

fn configure_japanese_fallback_font(ctx: &egui::Context) {
    let Some(font_bytes) = WINDOWS_JP_FONT_CANDIDATES
        .iter()
        .find_map(|path| std::fs::read(path).ok())
    else {
        return;
    };

    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        JP_FALLBACK_FONT_NAME.to_owned(),
        egui::FontData::from_owned(font_bytes),
    );
    if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
        family.push(JP_FALLBACK_FONT_NAME.to_owned());
    }
    if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
        family.push(JP_FALLBACK_FONT_NAME.to_owned());
    }
    ctx.set_fonts(fonts);
}

pub fn apply_theme(ctx: &egui::Context) {
    configure_japanese_fallback_font(ctx);

    let mut style = (*ctx.style()).clone();

    // Zero animations -> zero wasted repaint frames
    style.animation_time = 0.0;

    style.text_styles = [
        (TextStyle::Heading, FontId::new(13.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(12.0, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(11.5, FontFamily::Monospace)),
        (TextStyle::Button, FontId::new(11.5, FontFamily::Proportional)),
        (TextStyle::Small, FontId::new(10.5, FontFamily::Proportional)),
    ]
    .into();

    style.spacing.item_spacing = Vec2::new(6.0, 5.0);
    style.spacing.button_padding = Vec2::new(7.0, 2.5);
    style.spacing.interact_size = Vec2::new(24.0, 22.0);
    style.spacing.slider_width = 128.0;
    style.spacing.indent = 0.0;

    let mut v = egui::Visuals::light();
    v.dark_mode = false;
    v.panel_fill = BG;
    v.window_fill = SURFACE;
    v.extreme_bg_color = SURFACE;
    v.faint_bg_color = BG;
    v.code_bg_color = BG;
    v.override_text_color = Some(TEXT_PRIMARY);
    v.hyperlink_color = ACCENT;
    v.warn_fg_color = ERROR;
    v.error_fg_color = ERROR;
    v.window_rounding = Rounding::ZERO;
    v.menu_rounding = Rounding::ZERO;
    v.window_shadow = egui::epaint::Shadow::NONE;
    v.popup_shadow = egui::epaint::Shadow::NONE;
    v.window_stroke = Stroke::new(1.0_f32, BORDER);

    v.selection.bg_fill = ACCENT_FILL;
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT);

    v.widgets.noninteractive.bg_fill = SURFACE;
    v.widgets.noninteractive.weak_bg_fill = SURFACE;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.noninteractive.rounding = Rounding::ZERO;

    v.widgets.inactive.bg_fill = SURFACE;
    v.widgets.inactive.weak_bg_fill = SURFACE;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.rounding = Rounding::ZERO;

    v.widgets.hovered.bg_fill = SURFACE_HOVER;
    v.widgets.hovered.weak_bg_fill = SURFACE_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_HOVER);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.hovered.rounding = Rounding::ZERO;
    v.widgets.hovered.expansion = 0.0;

    v.widgets.active.bg_fill = ACCENT_FILL;
    v.widgets.active.weak_bg_fill = ACCENT_FILL;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.active.rounding = Rounding::ZERO;
    v.widgets.active.expansion = 0.0;

    v.widgets.open.bg_fill = SURFACE_HOVER;
    v.widgets.open.weak_bg_fill = SURFACE_HOVER;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.open.rounding = Rounding::ZERO;

    style.visuals = v;
    ctx.set_style(style);
}

pub fn section_card(ui: &mut Ui, title: &str, add_contents: impl FnOnce(&mut Ui)) {
    egui::Frame::none()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .rounding(RADIUS)
        .inner_margin(Margin::symmetric(10.0, 7.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 5.0;
            ui.label(
                RichText::new(title)
                    .size(10.5)
                    .strong()
                    .color(TEXT_MUTED),
            );
            add_contents(ui);
        });
}

pub fn field_row(ui: &mut Ui, label: &str, add_contents: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.add_sized(
            [LABEL_COL_WIDTH, 22.0],
            egui::Label::new(RichText::new(label).color(TEXT_MUTED)).truncate(),
        );
        add_contents(ui);
    });
}

pub fn text_input(ui: &mut Ui, value: &mut String, width: f32) -> Response {
    ui.add_sized(
        [width, 22.0],
        egui::TextEdit::singleline(value)
            .font(TextStyle::Monospace)
            .margin(Margin::symmetric(6.0, 3.0))
            .text_color(TEXT_PRIMARY),
    )
}

pub fn preset_pill(ui: &mut Ui, label: &str, selected: bool) -> Response {
    let (fill, stroke, text_color) = if selected {
        (ACCENT_FILL, Stroke::new(1.0_f32, ACCENT), ACCENT)
    } else {
        (SURFACE, Stroke::new(1.0_f32, BORDER), TEXT_MUTED)
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(11.0).color(text_color))
            .fill(fill)
            .stroke(stroke)
            .rounding(RADIUS)
            .min_size(Vec2::new(0.0, 22.0)),
    )
}

pub fn flat_button(ui: &mut Ui, label: &str, accent: bool, enabled: bool) -> Response {
    let (fill, stroke, text_color) = if !enabled {
        (BG, Stroke::new(1.0_f32, BORDER), STATUS_STOPPED)
    } else if accent {
        (ACCENT_FILL, Stroke::new(1.0_f32, ACCENT), ACCENT)
    } else {
        (SURFACE, Stroke::new(1.0_f32, BORDER), TEXT_PRIMARY)
    };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label).size(11.5).color(text_color))
            .fill(fill)
            .stroke(stroke)
            .rounding(RADIUS)
            .min_size(Vec2::new(0.0, 22.0)),
    )
}

pub fn muted_unit(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(11.0).color(TEXT_MUTED));
}

/// Crisp sharp-edged black-filled slider for light theme visibility.
/// Returns the `Response` (use `.changed()` for edits and `.drag_stopped() || .clicked()` for commit).
pub fn black_slider(
    ui: &mut Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    width: f32,
) -> Response {
    let enabled = ui.is_enabled();
    let sense = if enabled {
        egui::Sense::click_and_drag()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(width, 20.0), sense);

    let min = *range.start();
    let max = *range.end();
    let span = (max - min).max(1e-6);

    let thumb_w = 10.0_f32;
    let track_left = rect.left() + thumb_w * 0.5;
    let track_right = rect.right() - thumb_w * 0.5;
    let track_w = (track_right - track_left).max(1.0);

    if enabled && (resp.dragged() || resp.clicked()) {
        if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
            let frac = ((pos.x - track_left) / track_w).clamp(0.0, 1.0);
            let snapped = ((min + frac * span) * 100.0).round() / 100.0;
            let clamped = snapped.clamp(min, max);
            if (clamped - *value).abs() > 1e-5 {
                *value = clamped;
                resp.mark_changed();
            }
        }
    }

    let frac = ((*value - min) / span).clamp(0.0, 1.0);
    let thumb_x = track_left + frac * track_w;
    let cy = rect.center().y;

    let painter = ui.painter();
    let rail_h = 4.0_f32;
    let rail_rect = egui::Rect::from_min_max(
        egui::Pos2::new(track_left, cy - rail_h * 0.5),
        egui::Pos2::new(track_right, cy + rail_h * 0.5),
    );
    let filled_rect = egui::Rect::from_min_max(
        egui::Pos2::new(track_left, cy - rail_h * 0.5),
        egui::Pos2::new(thumb_x, cy + rail_h * 0.5),
    );

    let bar_color = if enabled { TEXT_PRIMARY } else { STATUS_STOPPED };
    let rail_bg = if enabled { BORDER } else { SURFACE_HOVER };

    painter.rect_filled(rail_rect, Rounding::ZERO, rail_bg);
    painter.rect_filled(filled_rect, Rounding::ZERO, bar_color);

    let thumb_rect = egui::Rect::from_center_size(
        egui::Pos2::new(thumb_x, cy),
        Vec2::new(thumb_w, 14.0),
    );
    painter.rect_filled(thumb_rect, Rounding::ZERO, bar_color);

    resp
}
