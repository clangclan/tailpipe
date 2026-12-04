//! The bottom panel: every transfer with its progress, oldest first.

use std::collections::HashSet;

use eframe::egui::text::{LayoutJob, TextFormat, TextWrapping};
use eframe::egui::{self, Align2, Color32, FontId, Rect, RichText, Sense, Ui, UiBuilder, pos2, vec2};
use egui_phosphor::regular as icon;

use super::fmt;
use super::paint;
use super::queue::{Direction, JobSpec, JobState, JobView};
use super::theme::Palette;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobAction {
    Cancel(u64),
    Retry(u64),
    /// Show or hide the failed files.
    Toggle(u64),
    ClearFinished,
}

const LINE_H: f32 = 32.0;
const SUB_H: f32 = 20.0;
const MAX_FAILURES: usize = 50;

/// What moves and where to, e.g. `보고서.pdf` and `HOME-NAS /backup/2026`.
pub fn describe(j: &JobView) -> (String, String) {
    describe_spec(&j.spec)
}

/// [`describe`] for a job's spec.
pub fn describe_spec(spec: &JobSpec) -> (String, String) {
    match spec.dir {
        Direction::Push => {
            let what = spec
                .local
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| spec.local.display().to_string());
            (what, format!("{} /{}", spec.host_label, spec.remote))
        }
        Direction::Pull => {
            let what = spec.remote.rsplit('/').next().unwrap_or(&spec.remote).to_string();
            (what, spec.local.display().to_string())
        }
    }
}

fn status(j: &JobView, pal: &Palette) -> (String, Color32) {
    match &j.state {
        JobState::Waiting => ("대기 중".into(), pal.muted),
        JobState::Connecting => ("연결 중…".into(), pal.muted),
        JobState::NeedsAnswer => ("확인 필요".into(), pal.accent),
        JobState::Running => (format!("{:.0}%", j.fraction() * 100.0), pal.text),
        JobState::Done => ("완료".into(), pal.ok),
        JobState::PartlyFailed => (format!("실패 {}개", j.failures().len()), pal.danger),
        JobState::Failed(_) => ("실패".into(), pal.danger),
        JobState::Cancelled => ("취소됨".into(), pal.muted),
    }
}

fn info(j: &JobView) -> String {
    match &j.state {
        JobState::Running => {
            let mut s = format!("{}/{}개", j.files_done, j.files_total);
            if j.speed > 1.0 {
                s += &format!(" · {}", fmt::speed(j.speed));
            }
            if let Some(eta) = j.eta {
                s += &format!(" · 남은 시간 {}", fmt::eta(eta));
            }
            s
        }
        JobState::NeedsAnswer => "같은 이름의 파일이 있습니다".into(),
        JobState::Done | JobState::PartlyFailed => match &j.summary {
            Some(s) => {
                let mut t = format!("{}개 · {}", s.files_transferred, fmt::size(s.data_bytes));
                if s.files_up_to_date > 0 {
                    t += &format!(" · 최신 {}개", s.files_up_to_date);
                }
                if s.files_skipped > 0 {
                    t += &format!(" · 건너뜀 {}개", s.files_skipped);
                }
                t
            }
            None => String::new(),
        },
        JobState::Failed(msg) => msg.clone(),
        _ => String::new(),
    }
}

/// The header note, e.g. `진행 2개 · 완료 5개 · 실패 1개` (cancelled jobs are not counted).
pub fn header_note(jobs: &[JobView]) -> String {
    let count = |f: fn(&JobState) -> bool| jobs.iter().filter(|j| f(&j.state)).count();
    let parts = [
        ("진행", count(|s| !s.is_finished())),
        ("완료", count(|s| *s == JobState::Done)),
        ("실패", count(|s| matches!(s, JobState::Failed(_) | JobState::PartlyFailed))),
    ];
    let shown: Vec<String> = parts.iter().filter(|(_, n)| *n > 0).map(|(t, n)| format!("{t} {n}개")).collect();
    shown.join(" · ")
}

/// How tall a job's row is (one line, plus its failed files when expanded).
fn row_height(j: &JobView, expanded: bool) -> f32 {
    let listed = if expanded {
        j.failures().len().min(MAX_FAILURES) + usize::from(j.failures().len() > MAX_FAILURES)
    } else {
        0
    };
    LINE_H + listed as f32 * SUB_H
}

/// Draw the queue. `expanded` holds the jobs whose failed files are listed.
pub fn show(ui: &mut Ui, pal: &Palette, jobs: &[JobView], expanded: &HashSet<u64>) -> Vec<JobAction> {
    let mut out = Vec::new();
    let finished = jobs.iter().filter(|j| j.state.is_finished()).count();
    egui::Sides::new().height(26.0).show(
        ui,
        |ui| {
            ui.label(RichText::new("전송 대기열").size(14.0).strong().color(pal.text));
            let note = header_note(jobs);
            if !note.is_empty() {
                ui.label(RichText::new(note).size(12.5).color(pal.muted));
            }
        },
        |ui| {
            let b = egui::Button::new(RichText::new("완료 지우기").size(12.5)).small();
            if ui.add_enabled(finished > 0, b).clicked() {
                out.push(JobAction::ClearFinished);
            }
        },
    );
    paint::rule(ui, pal);
    if jobs.is_empty() {
        ui.add_space(10.0);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("전송할 항목이 없습니다. 파일이나 폴더를 끌어다 놓거나 보내기·받기를 누르세요.")
                    .size(12.5)
                    .color(pal.muted),
            );
        });
        return out;
    }
    // Only the rows in view are laid out, so thousands of jobs stay cheap.
    let tops: Vec<f32> = jobs
        .iter()
        .scan(0.0, |y, j| {
            let top = *y;
            *y += row_height(j, expanded.contains(&j.id));
            Some(top)
        })
        .collect();
    let total = jobs.last().map_or(0.0, |j| tops[tops.len() - 1] + row_height(j, expanded.contains(&j.id)));
    egui::ScrollArea::vertical().id_salt("queue-rows").auto_shrink([false, false]).stick_to_bottom(true).show_viewport(
        ui,
        |ui, view| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.set_height(total);
            let origin = ui.max_rect().min;
            let width = ui.max_rect().width();
            let first = tops.partition_point(|&t| t <= view.min.y).saturating_sub(1);
            for (i, j) in jobs.iter().enumerate().skip(first) {
                if tops[i] > view.max.y {
                    break;
                }
                let open = expanded.contains(&j.id);
                let rect = Rect::from_min_size(origin + vec2(0.0, tops[i]), vec2(width, row_height(j, open)));
                ui.scope_builder(UiBuilder::new().max_rect(rect).id_salt(("job-row", j.id)), |ui| {
                    job_row(ui, pal, j, open, &mut out)
                });
            }
        },
    );
    out
}

fn job_row(ui: &mut Ui, pal: &Palette, j: &JobView, expanded: bool, out: &mut Vec<JobAction>) {
    let h = row_height(j, expanded);
    let listed = expanded && h > LINE_H;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
    let line = Rect::from_min_size(rect.min, vec2(rect.width(), LINE_H));
    if resp.hovered() {
        ui.painter().rect_filled(line.shrink2(vec2(0.0, 1.0)), 5.0, pal.hover);
    }
    let cy = line.center().y;
    let small = FontId::proportional(12.5);

    // Right to left: button, status, info, bar; the description takes the rest.
    let btn =
        Rect::from_min_max(pos2(line.right() - 64.0, line.top() + 4.0), pos2(line.right() - 4.0, line.bottom() - 4.0));
    let status_r = Rect::from_min_max(pos2(btn.left() - 86.0, line.top()), pos2(btn.left() - 8.0, line.bottom()));
    let info_r =
        Rect::from_min_max(pos2(status_r.left() - 262.0, line.top()), pos2(status_r.left() - 12.0, line.bottom()));
    let bar_r = Rect::from_center_size(pos2(info_r.left() - 12.0 - 70.0, cy), vec2(140.0, 6.0));
    let x0 = line.left() + 10.0;

    let finished = j.state.is_finished();
    let tint = match &j.state {
        JobState::Done => pal.ok,
        JobState::Failed(_) | JobState::PartlyFailed => pal.danger,
        JobState::Cancelled => pal.muted,
        _ => pal.accent,
    };
    let glyph = if j.spec.dir == Direction::Push { icon::ARROW_UP } else { icon::ARROW_DOWN };
    ui.painter().text(pos2(x0, cy), Align2::LEFT_CENTER, glyph, FontId::proportional(16.0), tint);

    let (what, dest) = describe(j);
    let text_r = Rect::from_min_max(pos2(x0 + 26.0, line.top()), pos2(bar_r.left() - 14.0, line.bottom()));
    let mut job = LayoutJob::default();
    job.append(&what, 0.0, TextFormat::simple(FontId::proportional(14.0), pal.text));
    job.append(
        &format!("  {}  {dest}", icon::ARROW_RIGHT),
        0.0,
        TextFormat::simple(FontId::proportional(13.0), pal.muted),
    );
    job.wrap = TextWrapping::truncate_at_width(text_r.width().max(1.0));
    let galley = ui.painter().layout_job(job);
    let cut = galley.elided;
    ui.painter_at(text_r).galley(pos2(text_r.left(), cy - galley.size().y / 2.0), galley, pal.text);
    if cut {
        ui.interact(text_r, ui.id().with(("job-text", j.id)), Sense::hover()).on_hover_text(format!("{what} → {dest}"));
    }

    if !matches!(j.state, JobState::Failed(_) | JobState::Cancelled) {
        let fill = match j.state {
            JobState::Done => pal.ok,
            JobState::PartlyFailed => pal.danger,
            _ => pal.accent,
        };
        let frac = if matches!(j.state, JobState::Done | JobState::PartlyFailed) { 1.0 } else { j.fraction() };
        paint::bar(ui, bar_r, frac, pal.guide, fill);
    }

    let info_text = info(j);
    let info_color = if matches!(j.state, JobState::Failed(_)) { pal.danger } else { pal.muted };
    if paint::text(ui, info_r, &info_text, small.clone(), info_color, Align2::LEFT_CENTER) {
        ui.interact(info_r, ui.id().with(("job-info", j.id)), Sense::hover()).on_hover_text(&info_text);
    }

    let (st, st_color) = status(j, pal);
    if j.state == JobState::PartlyFailed && !j.failures().is_empty() {
        let caret = if expanded { icon::CARET_UP } else { icon::CARET_DOWN };
        let r = ui.interact(status_r, ui.id().with(("job-status", j.id)), Sense::click());
        paint::text(ui, status_r, &format!("{st} {caret}"), small.clone(), st_color, Align2::RIGHT_CENTER);
        if r.on_hover_text("실패한 파일 보기").clicked() {
            out.push(JobAction::Toggle(j.id));
        }
    } else {
        paint::text(ui, status_r, &st, small.clone(), st_color, Align2::RIGHT_CENTER);
    }

    let action = match &j.state {
        _ if !finished => Some(("취소", JobAction::Cancel(j.id))),
        JobState::Failed(_) | JobState::Cancelled | JobState::PartlyFailed => Some(("다시", JobAction::Retry(j.id))),
        _ => None,
    };
    if let Some((label, a)) = action {
        let b = egui::Button::new(RichText::new(label).size(12.5)).small();
        if ui.put(btn, b).clicked() {
            out.push(a);
        }
    }

    if listed {
        let mut y = line.bottom();
        for (rel, why) in j.failures().iter().take(MAX_FAILURES) {
            let r = Rect::from_min_max(pos2(x0 + 26.0, y), pos2(info_r.right(), y + SUB_H));
            paint::text(ui, r, &format!("{rel}  —  {why}"), small.clone(), pal.danger, Align2::LEFT_CENTER);
            y += SUB_H;
        }
        if j.failures().len() > MAX_FAILURES {
            let r = Rect::from_min_max(pos2(x0 + 26.0, y), pos2(info_r.right(), y + SUB_H));
            let more = format!("외 {}개", j.failures().len() - MAX_FAILURES);
            paint::text(ui, r, &more, small, pal.muted, Align2::LEFT_CENTER);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::queue::JobSpec;

    fn job(id: u64, state: JobState) -> JobView {
        let spec = JobSpec {
            dir: Direction::Push,
            host: "h".into(),
            host_label: "h".into(),
            local: "a".into(),
            remote: "".into(),
        };
        JobView {
            id,
            spec,
            state,
            done_bytes: 0,
            total_bytes: 0,
            files_done: 0,
            files_total: 0,
            speed: 0.0,
            eta: None,
            summary: None,
        }
    }

    #[test]
    fn header_counts_only_done_as_finished() {
        let jobs = vec![
            job(1, JobState::Done),
            job(2, JobState::Failed("x".into())),
            job(3, JobState::PartlyFailed),
            job(4, JobState::Cancelled),
            job(5, JobState::Running),
        ];
        assert_eq!(header_note(&jobs), "진행 1개 · 완료 1개 · 실패 2개");
        assert_eq!(header_note(&jobs[3..4]), "");
        assert_eq!(header_note(&jobs[..1]), "완료 1개");
    }

    #[test]
    fn info_tells_up_to_date_files_from_chosen_skips() {
        use crate::session::Summary;
        use std::sync::Arc;
        let mut j = job(1, JobState::Done);
        j.summary = Some(Arc::new(Summary { files_up_to_date: 7, ..Default::default() }));
        assert_eq!(info(&j), "0개 · 0 B · 최신 7개");
        j.summary = Some(Arc::new(Summary {
            files_transferred: 2,
            files_up_to_date: 3,
            files_skipped: 1,
            ..Default::default()
        }));
        assert!(info(&j).ends_with(" · 최신 3개 · 건너뜀 1개"), "{}", info(&j));
    }
}
