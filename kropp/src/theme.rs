use eframe::egui::{
    self, Color32, FontFamily, FontId, Margin, Response, RichText, Rounding, Stroke, TextStyle, Ui,
    Vec2,
};

// Stripped-down dark matte palette
pub const BG: Color32 = Color32::from_rgb(0x0E, 0x0F, 0x12);
pub const SURFACE: Color32 = Color32::from_rgb(0x15, 0x17, 0x1C);
pub const SURFACE_HOVER: Color32 = Color32::from_rgb(0x1C, 0x1F, 0x26);
pub const BORDER: Color32 = Color32::from_rgb(0x23, 0x26, 0x2E);
pub const BORDER_HOVER: Color32 = Color32::from_rgb(0x36, 0x3C, 0x48);
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xE6, 0xED, 0xF3);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x8B, 0x94, 0x9E);
pub const ACCENT: Color32 = Color32::from_rgb(0x58, 0xA6, 0xFF);
pub const ACCENT_FILL: Color32 = Color32::from_rgb(0x17, 0x26, 0x3A);
pub const STATUS_RUNNING: Color32 = Color32::from_rgb(0x3F, 0xB9, 0x50);
pub const STATUS_STOPPED: Color32 = Color32::from_rgb(0x6E, 0x76, 0x81);
pub const ERROR: Color32 = Color32::from_rgb(0xF8, 0x51, 0x49);

pub const RADIUS: Rounding = Rounding::same(2.0);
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

    let mut v = egui::Visuals::dark();
    v.dark_mode = true;
    v.panel_fill = BG;
    v.window_fill = BG;
    v.extreme_bg_color = BG;
    v.faint_bg_color = SURFACE;
    v.code_bg_color = BG;
    v.override_text_color = Some(TEXT_PRIMARY);
    v.hyperlink_color = ACCENT;
    v.warn_fg_color = ERROR;
    v.error_fg_color = ERROR;
    v.window_rounding = Rounding::ZERO;
    v.window_shadow = egui::epaint::Shadow::NONE;
    v.popup_shadow = egui::epaint::Shadow::NONE;
    v.window_stroke = Stroke::new(1.0_f32, BORDER);

    v.selection.bg_fill = ACCENT_FILL;
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT);

    v.widgets.noninteractive.bg_fill = SURFACE;
    v.widgets.noninteractive.weak_bg_fill = SURFACE;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.noninteractive.rounding = RADIUS;

    v.widgets.inactive.bg_fill = BG;
    v.widgets.inactive.weak_bg_fill = SURFACE;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.rounding = RADIUS;

    v.widgets.hovered.bg_fill = SURFACE_HOVER;
    v.widgets.hovered.weak_bg_fill = SURFACE_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_HOVER);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.hovered.rounding = RADIUS;
    v.widgets.hovered.expansion = 0.0;

    v.widgets.active.bg_fill = ACCENT_FILL;
    v.widgets.active.weak_bg_fill = ACCENT_FILL;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.active.rounding = RADIUS;
    v.widgets.active.expansion = 0.0;

    v.widgets.open.bg_fill = SURFACE_HOVER;
    v.widgets.open.weak_bg_fill = SURFACE_HOVER;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.open.rounding = RADIUS;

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
        (BG, Stroke::new(1.0_f32, BORDER), TEXT_MUTED)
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
        (BG, Stroke::new(1.0_f32, BORDER), TEXT_PRIMARY)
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
