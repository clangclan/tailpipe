//! System Korean fonts, Phosphor icons, and light and dark palettes.

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Stroke, TextStyle, Theme,
    Visuals,
};
use std::sync::{Arc, OnceLock};

/// Height of a tree or table row.
pub const ROW_H: f32 = 26.0;
/// Indent per tree level.
pub const INDENT: f32 = 18.0;

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub accent: Color32,
    /// Fill of accent buttons and checked boxes (white text on it).
    pub accent_fill: Color32,
    pub accent_soft: Color32,
    pub folder: Color32,
    pub file: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub guide: Color32,
    pub danger: Color32,
    pub ok: Color32,
    pub panel: Color32,
    pub surface: Color32,
    pub border: Color32,
    pub hover: Color32,
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            accent: Color32::from_rgb(0x5B, 0x9B, 0xFF),
            accent_fill: Color32::from_rgb(0x2F, 0x6B, 0xD8),
            accent_soft: Color32::from_rgb(0x23, 0x34, 0x52),
            folder: Color32::from_rgb(0x6C, 0xA6, 0xFF),
            file: Color32::from_rgb(0x9A, 0xA1, 0xAB),
            text: Color32::from_rgb(0xE6, 0xE8, 0xEB),
            muted: Color32::from_rgb(0x8E, 0x95, 0x9F),
            guide: Color32::from_rgb(0x44, 0x49, 0x52),
            danger: Color32::from_rgb(0xF2, 0x6B, 0x6B),
            ok: Color32::from_rgb(0x43, 0xBF, 0x72),
            panel: Color32::from_rgb(0x1B, 0x1D, 0x21),
            surface: Color32::from_rgb(0x23, 0x26, 0x2B),
            border: Color32::from_rgb(0x34, 0x38, 0x3F),
            hover: Color32::from_rgb(0x2B, 0x2F, 0x35),
        }
    } else {
        Palette {
            accent: Color32::from_rgb(0x25, 0x63, 0xEB),
            accent_fill: Color32::from_rgb(0x25, 0x63, 0xEB),
            accent_soft: Color32::from_rgb(0xDF, 0xEA, 0xFD),
            folder: Color32::from_rgb(0x3B, 0x7D, 0xF0),
            file: Color32::from_rgb(0x8A, 0x91, 0x9C),
            text: Color32::from_rgb(0x1F, 0x23, 0x28),
            muted: Color32::from_rgb(0x6B, 0x72, 0x7D),
            guide: Color32::from_rgb(0xD3, 0xD7, 0xDE),
            danger: Color32::from_rgb(0xD9, 0x30, 0x30),
            ok: Color32::from_rgb(0x1E, 0x9E, 0x55),
            panel: Color32::from_rgb(0xF5, 0xF6, 0xF8),
            surface: Color32::WHITE,
            border: Color32::from_rgb(0xE1, 0xE4, 0xE9),
            hover: Color32::from_rgb(0xF0, 0xF2, 0xF5),
        }
    }
}

/// The palette for the theme `ctx` is drawing with.
pub fn current(ctx: &egui::Context) -> Palette {
    palette(ctx.theme() == Theme::Dark)
}

fn visuals(dark: bool) -> Visuals {
    let p = palette(dark);
    let mut v = if dark { Visuals::dark() } else { Visuals::light() };
    let r = CornerRadius::same(6);
    v.panel_fill = p.panel;
    v.window_fill = p.surface;
    v.extreme_bg_color = p.surface;
    v.faint_bg_color = p.hover;
    v.window_stroke = Stroke::new(1.0, p.border);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.hyperlink_color = p.accent;
    v.selection.bg_fill = p.accent_soft;
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.error_fg_color = p.danger;
    v.indent_has_left_vline = false;
    let w = &mut v.widgets;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    w.noninteractive.bg_fill = p.surface;
    w.noninteractive.weak_bg_fill = p.surface;
    let (idle, hover, press) = if dark {
        (Color32::from_rgb(0x2C, 0x30, 0x36), Color32::from_rgb(0x35, 0x3A, 0x41), Color32::from_rgb(0x3E, 0x44, 0x4C))
    } else {
        (Color32::from_rgb(0xEC, 0xEE, 0xF2), Color32::from_rgb(0xE3, 0xE6, 0xEB), Color32::from_rgb(0xD8, 0xDC, 0xE2))
    };
    for (wv, fill) in [(&mut w.inactive, idle), (&mut w.hovered, hover), (&mut w.active, press), (&mut w.open, hover)] {
        wv.bg_fill = fill;
        wv.weak_bg_fill = fill;
        wv.corner_radius = r;
        wv.fg_stroke = Stroke::new(1.0, p.text);
        wv.expansion = 0.0;
    }
    w.inactive.bg_stroke = Stroke::NONE;
    w.hovered.bg_stroke = Stroke::new(1.0, p.border);
    w.active.bg_stroke = Stroke::new(1.0, p.accent);
    w.noninteractive.corner_radius = r;
    v
}

#[cfg(windows)]
fn korean_font_path() -> std::path::PathBuf {
    let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    dir.join(r"Fonts\malgun.ttf")
}

#[cfg(target_os = "macos")]
fn korean_font_path() -> std::path::PathBuf {
    // The collection's first face is Apple SD Gothic Neo Regular.
    "/System/Library/Fonts/AppleSDGothicNeo.ttc".into()
}

fn add_korean_font(fonts: &mut FontDefinitions) {
    static SYSTEM_FONT: OnceLock<Option<Arc<FontData>>> = OnceLock::new();
    let font =
        SYSTEM_FONT.get_or_init(|| std::fs::read(korean_font_path()).ok().map(FontData::from_owned).map(Arc::new));
    let Some(font) = font else { return };
    let name = "system-korean";
    fonts.font_data.insert(name.into(), font.clone());
    if let Some(f) = fonts.families.get_mut(&FontFamily::Proportional) {
        f.insert(0, name.into());
    }
    // Monospace keeps its own Latin glyphs and borrows Hangul from the system font.
    if let Some(f) = fonts.families.get_mut(&FontFamily::Monospace) {
        f.push(name.into());
    }
}

/// Fonts, text sizes, spacing and both themes.
pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    add_korean_font(&mut fonts);
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    ctx.set_fonts(fonts);
    ctx.all_styles_mut(|s| {
        s.text_styles = [
            (TextStyle::Heading, FontId::proportional(17.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Small, FontId::proportional(12.5)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
        ]
        .into();
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(10.0, 4.0);
        s.spacing.interact_size.y = 26.0;
        s.spacing.window_margin = Margin::same(16);
        s.spacing.menu_margin = Margin::same(6);
    });
    ctx.set_visuals_of(Theme::Light, visuals(false));
    ctx.set_visuals_of(Theme::Dark, visuals(true));
}
