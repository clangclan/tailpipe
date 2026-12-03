//! Small drawing helpers shared by the views.

use eframe::egui::text::{LayoutJob, TextFormat, TextWrapping};
use eframe::egui::{
    self, Align2, Color32, FontId, Id, Margin, Pos2, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui, pos2,
    vec2,
};

use super::theme::Palette;

/// Draw `text` on one line inside `rect` (aligned by `align`, vertically centred), cut with
/// "…" when it does not fit. Returns true if it was cut.
pub fn text(ui: &Ui, rect: Rect, text: &str, font: FontId, color: Color32, align: Align2) -> bool {
    let mut job = LayoutJob::single_section(text.to_owned(), TextFormat::simple(font, color));
    job.wrap = TextWrapping::truncate_at_width(rect.width().max(1.0));
    let galley = ui.painter().layout_job(job);
    let elided = galley.elided;
    let pos = align.align_size_within_rect(galley.size(), rect).min;
    ui.painter_at(rect.expand(1.0)).galley(pos, galley, color);
    elided
}

/// A thin rounded progress bar.
pub fn bar(ui: &Ui, rect: Rect, fraction: f32, track: Color32, fill: Color32) {
    let r = rect.height() / 2.0;
    let p = ui.painter();
    p.rect_filled(rect, r, track);
    let f = fraction.clamp(0.0, 1.0);
    if f > 0.0 {
        let w = (rect.width() * f).max(rect.height());
        p.rect_filled(Rect::from_min_size(rect.min, vec2(w, rect.height())), r, fill);
    }
}

/// A status dot; `hollow` draws only the ring.
pub fn dot(ui: &Ui, center: Pos2, color: Color32, hollow: bool) {
    if hollow {
        ui.painter().circle_stroke(center, 3.5, Stroke::new(1.5, color));
    } else {
        ui.painter().circle_filled(center, 4.0, color);
    }
}

/// The white card the panes are drawn on.
pub fn pane(pal: &Palette) -> egui::Frame {
    egui::Frame::new().fill(pal.surface).stroke(Stroke::new(1.0, pal.border)).corner_radius(8).inner_margin(Margin {
        left: 6,
        right: 6,
        top: 6,
        bottom: 6,
    })
}

/// A pane's title line: an icon and a title on the left, `right` (drawn right to left) on the right.
pub fn header(ui: &mut Ui, pal: &Palette, glyph: &str, title: &str, right: impl FnOnce(&mut Ui)) {
    egui::Sides::new().height(30.0).shrink_left().truncate().show(
        ui,
        |ui| {
            ui.add_space(4.0);
            ui.label(RichText::new(glyph).size(17.0).color(pal.accent));
            ui.label(RichText::new(title).size(15.0).strong().color(pal.text));
        },
        right,
    );
}

/// A muted one-line note under a pane title.
pub fn subline(ui: &mut Ui, pal: &Palette, text: &str) {
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        ui.add(egui::Label::new(RichText::new(text).size(12.5).color(pal.muted)).truncate());
    });
}

/// A line across the pane.
pub fn rule(ui: &mut Ui, pal: &Palette) {
    let r = ui.available_rect_before_wrap();
    let y = ui.cursor().top() + 3.0;
    ui.painter().hline(r.left()..=r.right(), y.round() + 0.5, Stroke::new(1.0, pal.border));
    ui.add_space(6.0);
}

/// The accent button.
pub fn primary<'a>(label: impl Into<String>, pal: &Palette) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label.into()).color(Color32::WHITE).strong())
        .fill(pal.accent_fill)
        .stroke(Stroke::NONE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    On,
    Off,
    /// Some of a group.
    Mixed,
}

/// A 16 px checkbox centred on `center`; click it to toggle.
pub fn check(ui: &mut Ui, center: Pos2, id: Id, state: Check, pal: &Palette) -> Response {
    let resp = ui.interact(Rect::from_center_size(center, vec2(22.0, 22.0)), id, Sense::click());
    draw_check(ui, center, state, resp.hovered(), pal);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A row with a widget mark at the left and `label` after it; returns the clicked row.
fn mark_row(
    ui: &mut Ui,
    pal: &Palette,
    label: &str,
    kind: egui::WidgetType,
    selected: bool,
    mark: impl FnOnce(&Ui, Pos2, bool),
) -> Response {
    let galley = ui.painter().layout_no_wrap(label.to_string(), FontId::proportional(14.0), pal.text);
    let size = vec2(28.0 + galley.size().x, galley.size().y.max(24.0));
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    mark(ui, pos2(rect.left() + 9.0, rect.center().y), resp.hovered());
    let top = rect.center().y - galley.size().y / 2.0;
    ui.painter().galley(pos2(rect.left() + 26.0, top), galley, pal.text);
    resp.widget_info(|| egui::WidgetInfo::selected(kind, ui.is_enabled(), selected, label));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A checkbox with a label; a click anywhere on the row toggles `value`.
pub fn checkbox(ui: &mut Ui, pal: &Palette, value: &mut bool, label: &str) -> Response {
    let state = if *value { Check::On } else { Check::Off };
    let mut resp = mark_row(ui, pal, label, egui::WidgetType::Checkbox, *value, |ui, c, hovered| {
        draw_check(ui, c, state, hovered, pal)
    });
    if resp.clicked() {
        *value = !*value;
        resp.mark_changed();
    }
    resp
}

/// A radio button with a label.
pub fn radio(ui: &mut Ui, pal: &Palette, selected: bool, label: &str) -> Response {
    mark_row(ui, pal, label, egui::WidgetType::RadioButton, selected, |ui, c, hovered| {
        let p = ui.painter();
        if selected {
            p.circle_filled(c, 8.0, pal.accent_fill);
            p.circle_filled(c, 3.2, Color32::WHITE);
        } else {
            let edge = if hovered { pal.accent } else { pal.file };
            p.circle(c, 7.4, pal.surface, Stroke::new(1.2, edge));
        }
    })
}

/// An on/off switch; `label` names it for screen readers (the visible title sits beside it).
pub fn toggle(ui: &mut Ui, pal: &Palette, on: &mut bool, label: &str) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(38.0, 22.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *on, label));
    let p = ui.painter();
    let track = if *on { pal.accent_fill } else { pal.guide };
    p.rect_filled(rect, 11.0, track);
    let x = if *on { rect.right() - 11.0 } else { rect.left() + 11.0 };
    p.circle_filled(pos2(x, rect.center().y), 8.0, Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A section title in a form.
pub fn section(ui: &mut Ui, pal: &Palette, title: &str) {
    ui.label(RichText::new(title).size(14.5).strong().color(pal.text));
}

/// A wrapped muted help line.
pub fn help(ui: &mut Ui, pal: &Palette, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).size(12.5).color(pal.muted)).wrap());
}

/// A tinted box with an icon and a wrapped message (errors, notes).
pub fn notice(ui: &mut Ui, pal: &Palette, glyph: &str, tint: Color32, text: &str) {
    egui::Frame::new()
        .fill(tint.gamma_multiply(0.07))
        .stroke(Stroke::new(1.0, tint.gamma_multiply(0.35)))
        .corner_radius(6)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.label(RichText::new(glyph).size(15.0).color(tint));
                ui.add(egui::Label::new(RichText::new(text).size(13.0).color(pal.text)).wrap());
            });
        });
}

fn draw_check(ui: &Ui, center: Pos2, state: Check, hovered: bool, pal: &Palette) {
    let b = Rect::from_center_size(center, vec2(16.0, 16.0));
    let p = ui.painter();
    let mark = Stroke::new(1.8, Color32::WHITE);
    match state {
        Check::Off => {
            let edge = if hovered { pal.accent } else { pal.file };
            p.rect(b, 4.0, pal.surface, Stroke::new(1.2, edge), StrokeKind::Inside);
        }
        Check::On => {
            p.rect_filled(b, 4.0, pal.accent_fill);
            let pts = vec![
                pos2(b.left() + 3.8, b.center().y + 0.3),
                pos2(b.left() + 6.6, b.bottom() - 4.3),
                pos2(b.right() - 3.6, b.top() + 4.6),
            ];
            p.line(pts, mark);
        }
        Check::Mixed => {
            p.rect_filled(b, 4.0, pal.accent_fill);
            p.line_segment([pos2(b.left() + 4.0, b.center().y), pos2(b.right() - 4.0, b.center().y)], mark);
        }
    }
}

/// A one-line text field with a visible border (accent while typing).
pub fn input(ui: &mut Ui, pal: &Palette, id: Id, text: &mut String, hint: &str, width: f32) -> Response {
    input_masked(ui, pal, id, text, hint, width, false)
}

/// [`input`] that shows dots instead of the text when `masked`.
pub fn input_masked(
    ui: &mut Ui,
    pal: &Palette,
    id: Id,
    text: &mut String,
    hint: &str,
    width: f32,
    masked: bool,
) -> Response {
    let focused = ui.memory(|m| m.has_focus(id));
    let edge = if focused { pal.accent } else { pal.border };
    let frame = egui::Frame::new()
        .fill(pal.surface)
        .stroke(Stroke::new(1.0, edge))
        .corner_radius(6)
        .inner_margin(Margin::symmetric(8, 4));
    let edit = egui::TextEdit::singleline(text).id(id).hint_text(hint).desired_width(width - 18.0).frame(frame);
    ui.add(edit.password(masked))
}

/// A small icon-only button.
pub fn icon_button<'a>(glyph: &str) -> egui::Button<'a> {
    egui::Button::new(RichText::new(glyph).size(15.0)).frame(false).min_size(vec2(26.0, 26.0))
}
