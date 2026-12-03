//! "같은 이름의 파일이 있습니다": choose which same-name files to overwrite before a transfer.

use eframe::egui::{self, Align2, FontId, Margin, Rect, RichText, Sense, Stroke, pos2, vec2};

use super::paint::Check;
use super::queue::{ConflictAsk, Direction};
use super::theme::{Palette, ROW_H};
use super::{fmt, paint};
use crate::conflict::CANCELLED;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    OverwriteAll,
    SkipAll,
    AsChecked,
    Cancel,
}

pub struct ConflictDialog {
    pub ask: ConflictAsk,
    /// One per conflict: overwrite it?
    pub overwrite: Vec<bool>,
    /// `Some(ticked)` when the job's batch has more jobs: "apply to the rest" is offered.
    pub rest: Option<bool>,
    /// The button that answered.
    chosen: Option<Choice>,
}

impl ConflictDialog {
    /// Files whose sending side is newer start checked.
    pub fn new(ask: ConflictAsk) -> Self {
        let overwrite = ask.conflicts.iter().map(|c| c.src_mtime_ns > c.dst_mtime_ns).collect();
        ConflictDialog { ask, overwrite, rest: None, chosen: None }
    }

    /// Offer "같은 전송의 나머지 항목에도 적용" when `more` jobs of the same batch follow.
    pub fn with_rest(mut self, more: bool) -> Self {
        self.rest = more.then_some(false);
        self
    }

    /// After an answer: `Some(overwrite)` if "overwrite all" / "skip all" should answer the
    /// rest of the batch too. A per-file selection applies to its own job only.
    pub fn rest_answer(&self) -> Option<bool> {
        match (self.rest, self.chosen) {
            (Some(true), Some(Choice::OverwriteAll)) => Some(true),
            (Some(true), Some(Choice::SkipAll)) => Some(false),
            _ => None,
        }
    }

    pub fn decide(&mut self, c: Choice) -> Result<Vec<bool>, String> {
        self.chosen = Some(c);
        let n = self.overwrite.len();
        match c {
            Choice::OverwriteAll => Ok(vec![true; n]),
            Choice::SkipAll => Ok(vec![false; n]),
            Choice::AsChecked => Ok(self.overwrite.clone()),
            Choice::Cancel => Err(CANCELLED.to_string()),
        }
    }

    /// Draw the dialog; returns the answer once a button (or Esc) decides it.
    pub fn show(&mut self, ctx: &egui::Context, pal: &Palette) -> Option<Result<Vec<bool>, String>> {
        let mut choice = None;
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            choice = Some(Choice::Cancel);
        }
        let n = self.overwrite.len();
        let frame = egui::Frame::new()
            .fill(pal.surface)
            .stroke(Stroke::new(1.0, pal.border))
            .corner_radius(12)
            .inner_margin(Margin::same(22))
            .shadow(ctx.global_style().visuals.popup_shadow);
        egui::Modal::new(egui::Id::new(("conflicts", self.ask.job))).frame(frame).show(ctx, |ui| {
            ui.set_width(780.0);
            ui.label(RichText::new(format!("같은 이름의 파일이 있습니다 ({n}개)")).size(18.0).strong().color(pal.text));
            ui.add_space(2.0);
            let lead = match self.ask.dir {
                Direction::Push => {
                    format!("{}(으)로 보내는 파일 중 받는 쪽에 이미 있는 파일입니다.", self.ask.host_label)
                }
                Direction::Pull => format!("{}에서 받는 파일 중 이 PC에 이미 있는 파일입니다.", self.ask.host_label),
            };
            ui.label(
                RichText::new(format!("{lead} 체크한 파일만 덮어쓰고 나머지는 건너뜁니다."))
                    .size(13.0)
                    .color(pal.muted),
            );
            ui.add_space(12.0);
            self.table(ui, pal);
            if let Some(rest) = self.rest.as_mut() {
                ui.add_space(8.0);
                ui.checkbox(rest, RichText::new("같은 전송의 나머지 항목에도 적용").size(13.0).color(pal.text))
                    .on_hover_text("모두 덮어쓰기·모두 건너뛰기를 누르면 이어지는 항목에도 묻지 않고 적용합니다.");
            }
            ui.add_space(14.0);
            let checked = self.overwrite.iter().filter(|b| **b).count();
            let picked = egui::Sides::new().show(
                ui,
                |ui| {
                    let mut c = None;
                    if ui.button("모두 덮어쓰기").clicked() {
                        c = Some(Choice::OverwriteAll);
                    }
                    if ui.button("모두 건너뛰기").clicked() {
                        c = Some(Choice::SkipAll);
                    }
                    ui.add_space(6.0);
                    let note = format!("덮어쓰기 {checked}개 · 건너뛰기 {}개", n - checked);
                    ui.label(RichText::new(note).size(12.5).color(pal.muted));
                    c
                },
                |ui| {
                    let mut c = None;
                    if ui.add(paint::primary("선택한 대로 진행", pal).min_size(vec2(0.0, 30.0))).clicked() {
                        c = Some(Choice::AsChecked);
                    }
                    if ui.add(egui::Button::new("전송 취소").min_size(vec2(0.0, 30.0))).clicked() {
                        c = Some(Choice::Cancel);
                    }
                    c
                },
            );
            let (l, r) = picked;
            choice = choice.or(l).or(r);
        });
        self.chosen = choice.or(self.chosen);
        choice.map(|c| self.decide(c))
    }

    fn table(&mut self, ui: &mut egui::Ui, pal: &Palette) {
        let n = self.overwrite.len();
        let w = ui.available_width();
        let (check_w, side_w) = (34.0, 196.0);
        let cols = |r: Rect| {
            let check = Rect::from_min_size(r.min, vec2(check_w, r.height()));
            let dst = Rect::from_min_max(pos2(r.right() - side_w, r.top()), r.max);
            let src =
                Rect::from_min_max(pos2(dst.left() - side_w - 12.0, r.top()), pos2(dst.left() - 12.0, r.bottom()));
            let name = Rect::from_min_max(pos2(check.right() + 4.0, r.top()), pos2(src.left() - 12.0, r.bottom()));
            (check, name, src, dst)
        };
        let small = FontId::proportional(12.5);

        let (head, _) = ui.allocate_exact_size(vec2(w, 28.0), Sense::hover());
        let (c0, c1, c2, c3) = cols(head);
        let checked = self.overwrite.iter().filter(|b| **b).count();
        let state = match checked {
            0 => Check::Off,
            c if c == n => Check::On,
            _ => Check::Mixed,
        };
        if paint::check(ui, c0.center(), ui.id().with("check-all"), state, pal).on_hover_text("모두 선택").clicked()
        {
            let to = checked != n;
            self.overwrite.iter_mut().for_each(|b| *b = to);
        }
        for (r, t) in [(c1, "이름"), (c2, "보내는 파일"), (c3, "받는 쪽 파일")] {
            paint::text(ui, r, t, small.clone(), pal.muted, Align2::LEFT_CENTER);
        }
        paint::rule(ui, pal);

        let body = FontId::proportional(14.0);
        egui::ScrollArea::vertical().id_salt("conflict-rows").max_height(330.0).auto_shrink([false, true]).show_rows(
            ui,
            ROW_H,
            n,
            |ui, range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for i in range {
                    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(rect, 5.0, pal.hover);
                    }
                    let (c0, c1, c2, c3) = cols(rect);
                    let state = if self.overwrite[i] { Check::On } else { Check::Off };
                    let cb = paint::check(ui, c0.center(), ui.id().with(("check", i)), state, pal);
                    if cb.clicked() || resp.clicked() {
                        self.overwrite[i] = !self.overwrite[i];
                    }
                    let c = &self.ask.conflicts[i];
                    if paint::text(ui, c1, &c.rel, body.clone(), pal.text, Align2::LEFT_CENTER) {
                        resp.on_hover_text(&c.rel);
                    }
                    let (src_color, dst_color) = match c.src_mtime_ns.cmp(&c.dst_mtime_ns) {
                        std::cmp::Ordering::Greater => (pal.accent, pal.muted),
                        std::cmp::Ordering::Less => (pal.muted, pal.accent),
                        std::cmp::Ordering::Equal => (pal.muted, pal.muted),
                    };
                    let side = |size, t| format!("{} · {}", fmt::size(size), fmt::time(t));
                    paint::text(
                        ui,
                        c2,
                        &side(c.src_size, c.src_mtime_ns),
                        small.clone(),
                        src_color,
                        Align2::LEFT_CENTER,
                    );
                    paint::text(
                        ui,
                        c3,
                        &side(c.dst_size, c.dst_mtime_ns),
                        small.clone(),
                        dst_color,
                        Align2::LEFT_CENTER,
                    );
                }
            },
        );
        paint::rule(ui, pal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conflict::Conflict;
    use crate::gui::queue::Direction;

    fn ask() -> ConflictAsk {
        let c = |rel: &str, src_mtime_ns, dst_mtime_ns| Conflict {
            rel: rel.into(),
            src_size: 10,
            src_mtime_ns,
            dst_size: 20,
            dst_mtime_ns,
        };
        ConflictAsk {
            job: 7,
            host_label: "HOME-NAS".into(),
            dir: Direction::Push,
            conflicts: vec![c("newer.txt", 200, 100), c("older.txt", 100, 200)],
            reply: crossbeam_channel::bounded(1).0,
        }
    }

    #[test]
    fn newer_sources_start_checked() {
        assert_eq!(ConflictDialog::new(ask()).overwrite, [true, false]);
    }

    #[test]
    fn choices_answer_every_file() {
        let mut d = ConflictDialog::new(ask());
        assert_eq!(d.decide(Choice::OverwriteAll), Ok(vec![true, true]));
        assert_eq!(d.decide(Choice::SkipAll), Ok(vec![false, false]));
        d.overwrite[1] = true;
        assert_eq!(d.decide(Choice::AsChecked), Ok(vec![true, true]));
        assert_eq!(d.decide(Choice::Cancel), Err(CANCELLED.to_string()));
    }

    #[test]
    fn rest_of_batch_takes_only_all_answers() {
        let mut d = ConflictDialog::new(ask());
        assert_eq!(d.rest, None, "no other jobs: no checkbox");
        d.decide(Choice::OverwriteAll).unwrap();
        assert_eq!(d.rest_answer(), None);
        let mut d = ConflictDialog::new(ask()).with_rest(true);
        assert_eq!(d.rest, Some(false), "offered, unticked");
        d.decide(Choice::OverwriteAll).unwrap();
        assert_eq!(d.rest_answer(), None, "not ticked");
        d.rest = Some(true);
        d.decide(Choice::OverwriteAll).unwrap();
        assert_eq!(d.rest_answer(), Some(true));
        d.decide(Choice::SkipAll).unwrap();
        assert_eq!(d.rest_answer(), Some(false));
        d.decide(Choice::AsChecked).unwrap();
        assert_eq!(d.rest_answer(), None, "a per-file choice stays with its job");
        let _ = d.decide(Choice::Cancel);
        assert_eq!(d.rest_answer(), None);
    }
}
