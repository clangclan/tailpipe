//! The 전송 현황 window's content (auto-tune spec §7): the legend with the current values, a
//! five-minute line chart of network vs. effective throughput, and a table of the live jobs.
//! [`show`] draws into any `Ui`, so the app hosts it in its own OS window and tests draw it
//! directly.

use std::time::Instant;

use eframe::egui::{self, Align2, Color32, FontId, Margin, Rect, RichText, Sense, Shape, Stroke, Ui, pos2, vec2};
use egui_phosphor::regular as icon;

use super::fmt;
use super::history::{CAPACITY, History, STEP};
use super::paint;
use super::queue::{Direction, JobSpec};
use super::queue_panel::describe_spec;
use super::theme::Palette;
use crate::telemetry::Snapshot;

/// The window's title and size.
pub const TITLE: &str = "전송 현황";
pub const SIZE: [f32; 2] = [760.0, 460.0];

/// Samples averaged for each drawn point.
const SMOOTH: usize = 3;
/// Seconds the legend's ratios look back.
const RATIO_WINDOW: usize = 10;

/// One live job in the table.
#[derive(Debug, Clone, PartialEq)]
pub struct JobRow {
    pub dir: Direction,
    /// What moves, e.g. `backup`.
    pub what: String,
    /// Where to, e.g. `HOME-NAS /backup`.
    pub dest: String,
    pub net_bps: f64,
    pub data_bps: f64,
    /// 0 = unknown.
    pub rtt_ms: f64,
    pub retrans_pct: Option<f64>,
    pub streams: u64,
    /// Bytes.
    pub slab: u64,
    /// 0 = not compressing here.
    pub zstd: u64,
}

/// The table rows for the live jobs, with their rates over the last second.
pub fn rows(live: &[(u64, JobSpec, Snapshot)], hist: &History) -> Vec<JobRow> {
    live.iter()
        .map(|(id, spec, s)| {
            let r = hist.job_rate(*id).unwrap_or_default();
            let (what, dest) = describe_spec(spec);
            JobRow {
                dir: spec.dir,
                what,
                dest,
                net_bps: r.net_bps,
                data_bps: r.data_bps,
                rtt_ms: s.rtt_us as f64 / 1000.0,
                retrans_pct: (r.tcp_out_bps > 0.0).then(|| r.tcp_retrans_bps / r.tcp_out_bps * 100.0),
                streams: s.streams,
                slab: s.slab,
                zstd: s.zstd_level,
            }
        })
        .collect()
}

/// `4 · 4 MiB · zstd 3`; unknown parts are "—".
pub fn params_text(streams: u64, slab: u64, zstd: u64) -> String {
    let dash = || "—".to_string();
    let streams = if streams > 0 { streams.to_string() } else { dash() };
    let slab = if slab > 0 { format!("{} MiB", (slab as f64 / (1 << 20) as f64).round().max(1.0)) } else { dash() };
    let zstd = if zstd > 0 { zstd.to_string() } else { dash() };
    format!("{streams} · {slab} · zstd {zstd}")
}

/// The legend's numbers, from the record.
#[derive(Debug, Clone, PartialEq)]
pub struct Legend {
    pub net: String,
    pub data: String,
    pub saved: String,
    pub retrans: String,
    pub rtt: String,
    pub cpu: String,
}

impl Legend {
    pub fn of(hist: &History, cpu_pct: Option<f64>) -> Legend {
        let now = hist.smoothed(SMOOTH).last().copied().unwrap_or_default();
        let w = hist.recent_sum(RATIO_WINDOW);
        let dash = || "—".to_string();
        let saved = if w.raw_bps > 0.0 {
            format!("{:.0}%", ((1.0 - w.payload_bps / w.raw_bps) * 100.0).max(0.0))
        } else {
            dash()
        };
        let retrans =
            if w.tcp_out_bps > 0.0 { format!("{:.1}%", w.tcp_retrans_bps / w.tcp_out_bps * 100.0) } else { dash() };
        let rtt = if w.rtt_ms > 0.0 { format!("{:.0} ms", w.rtt_ms) } else { dash() };
        Legend {
            net: fmt::speed(now.net_bps),
            data: fmt::speed(now.data_bps),
            saved,
            retrans,
            rtt,
            cpu: cpu_pct.map_or_else(dash, |c| format!("{c:.0}%")),
        }
    }
}

/// Draw the window's content into `ui`.
pub fn show(ui: &mut Ui, pal: &Palette, hist: &History, rows: &[JobRow], cpu_pct: Option<f64>) {
    let frame = egui::Frame::new().fill(pal.surface).inner_margin(Margin::symmetric(16, 12));
    frame.show(ui, |ui| {
        ui.set_min_size(ui.available_size());
        legend(ui, pal, &Legend::of(hist, cpu_pct));
        ui.add_space(8.0);
        let h = (ui.available_height() * 0.6).clamp(150.0, 320.0);
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
        chart(ui, pal, rect, &hist.smoothed(SMOOTH));
        ui.add_space(10.0);
        table(ui, pal, rows);
    });
}

fn swatch(ui: &mut Ui, color: Color32) {
    let (r, _) = ui.allocate_exact_size(vec2(16.0, 14.0), Sense::hover());
    ui.painter().line_segment([pos2(r.left(), r.center().y), pos2(r.right(), r.center().y)], Stroke::new(3.0, color));
}

fn legend(ui: &mut Ui, pal: &Palette, l: &Legend) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let value = |ui: &mut Ui, t: &str| ui.label(RichText::new(t).size(14.0).strong().color(pal.text));
        let name = |ui: &mut Ui, t: &str| ui.label(RichText::new(t).size(13.0).color(pal.muted));
        swatch(ui, pal.accent);
        name(ui, "네트워크");
        value(ui, &l.net);
        ui.add_space(8.0);
        swatch(ui, pal.ok);
        name(ui, "실질");
        value(ui, &l.data);
        for (k, v) in [("압축으로 아낀 양", &l.saved), ("재전송", &l.retrans), ("RTT", &l.rtt), ("CPU", &l.cpu)]
        {
            name(ui, "·");
            name(ui, k);
            value(ui, v);
        }
    });
}

/// The y-axis top and step for values up to `max` (bytes/s), in steps that `fmt::speed`
/// shows exactly.
pub fn y_scale(max: f64) -> (f64, f64) {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * KIB;
    // Below 1 MiB/s `fmt::speed` shows whole KB, above it whole MB: keep KB steps under 1 MiB.
    let unit = if max > 768.0 * KIB { MIB } else { KIB };
    let raw = (max.max(KIB * 64.0) / unit / 4.0).max(1.0);
    let mag = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0].into_iter().map(|m| m * mag).find(|s| *s >= raw).unwrap_or(10.0 * mag) * unit;
    let top = (max / step).ceil().max(1.0) * step;
    (top, step)
}

fn chart(ui: &Ui, pal: &Palette, rect: Rect, pts: &[super::history::Sample]) {
    let small = FontId::proportional(11.5);
    let plot =
        Rect::from_min_max(pos2(rect.left() + 72.0, rect.top() + 6.0), pos2(rect.right() - 6.0, rect.bottom() - 20.0));
    let p = ui.painter();
    p.rect_filled(plot, 4.0, pal.panel);
    let max = pts.iter().map(|s| s.net_bps.max(s.data_bps)).fold(0.0, f64::max);
    let (top, step) = y_scale(max);
    let grid = Stroke::new(1.0, pal.border);
    let y_of = |v: f64| plot.bottom() - (v / top) as f32 * plot.height();
    let mut v = 0.0;
    while v <= top + step * 0.01 {
        let y = y_of(v).round() + 0.5;
        p.hline(plot.left()..=plot.right(), y, grid);
        let label = if v == 0.0 { "0".to_string() } else { fmt::speed(v) };
        p.text(pos2(plot.left() - 8.0, y), Align2::RIGHT_CENTER, label, small.clone(), pal.muted);
        v += step;
    }
    let minutes = (CAPACITY as u64 * STEP.as_secs() / 60) as usize;
    for m in 0..=minutes {
        let x = plot.left() + plot.width() * m as f32 / minutes as f32;
        let x = x.round() + 0.5;
        if m > 0 && m < minutes {
            p.vline(x, plot.top()..=plot.bottom(), grid);
        }
        let label = if m == minutes { "지금".to_string() } else { format!("{}분 전", minutes - m) };
        let align = match m {
            0 => Align2::LEFT_TOP,
            _ if m == minutes => Align2::RIGHT_TOP,
            _ => Align2::CENTER_TOP,
        };
        p.text(pos2(x, plot.bottom() + 4.0), align, label, small.clone(), pal.muted);
    }
    // The newest sample sits at the right edge.
    let n = pts.len();
    let x_of = |i: usize| plot.right() - (n - 1 - i) as f32 / (CAPACITY - 1) as f32 * plot.width();
    for (color, pick) in [(pal.accent, 0), (pal.ok, 1)] {
        let line: Vec<_> = pts
            .iter()
            .enumerate()
            .map(|(i, s)| pos2(x_of(i), y_of(if pick == 0 { s.net_bps } else { s.data_bps })))
            .collect();
        if line.len() >= 2 {
            ui.painter_at(plot.expand(2.0)).add(Shape::line(line, Stroke::new(2.0, color)));
        }
    }
}

fn table(ui: &mut Ui, pal: &Palette, rows: &[JobRow]) {
    let w = ui.available_width();
    // Column widths; the first takes what is left.
    let fixed = [92.0, 92.0, 64.0, 64.0, 150.0];
    let first = (w - fixed.iter().sum::<f32>()).max(120.0);
    let widths = [first, fixed[0], fixed[1], fixed[2], fixed[3], fixed[4]];
    let line = |ui: &mut Ui, cells: [(String, Color32); 6], font: FontId, h: f32| {
        let (r, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
        let mut x = r.left();
        for (i, ((t, c), cw)) in cells.into_iter().zip(widths).enumerate() {
            let cell = Rect::from_min_max(pos2(x + 4.0, r.top()), pos2(x + cw - 6.0, r.bottom()));
            let align = if i == 0 { Align2::LEFT_CENTER } else { Align2::RIGHT_CENTER };
            paint::text(ui, cell, &t, font.clone(), c, align);
            x += cw;
        }
        r
    };
    let head = |t: &str| (t.to_string(), pal.muted);
    let r = line(
        ui,
        [head("작업"), head("네트워크"), head("실질"), head("RTT"), head("재전송"), head("스트림 · 블록 · zstd")],
        FontId::proportional(12.5),
        24.0,
    );
    ui.painter().hline(r.left()..=r.right(), r.bottom().round() + 0.5, Stroke::new(1.0, pal.border));
    if rows.is_empty() {
        ui.add_space(18.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("진행 중인 전송이 없습니다").size(13.5).color(pal.muted));
        });
        return;
    }
    egui::ScrollArea::vertical().id_salt("status-jobs").auto_shrink([false, false]).show(ui, |ui| {
        for row in rows {
            let glyph = if row.dir == Direction::Push { icon::ARROW_UP } else { icon::ARROW_DOWN };
            let name = format!("{glyph}  {}  {}  {}", row.what, icon::ARROW_RIGHT, row.dest);
            let text = |t: String| (t, pal.text);
            let rtt = if row.rtt_ms > 0.0 { format!("{:.0} ms", row.rtt_ms) } else { "—".into() };
            let re = row.retrans_pct.map_or_else(|| "—".to_string(), |p| format!("{p:.1}%"));
            line(
                ui,
                [
                    text(name),
                    (fmt::speed(row.net_bps), pal.accent),
                    (fmt::speed(row.data_bps), pal.ok),
                    text(rtt),
                    text(re),
                    text(params_text(row.streams, row.slab, row.zstd)),
                ],
                FontId::proportional(13.0),
                26.0,
            );
        }
    });
}

/// This process's CPU use, calculated from process time and the number of logical processors.
#[derive(Default)]
pub struct CpuMeter {
    last: Option<(Instant, u64)>,
    pct: Option<f64>,
}

impl CpuMeter {
    /// The latest reading in percent (read again at most once a second); `None` until two readings exist.
    pub fn sample(&mut self, now: Instant) -> Option<f64> {
        if self.last.is_some_and(|(t, _)| now.saturating_duration_since(t) < STEP) {
            return self.pct;
        }
        let busy = process_time_100ns()?;
        if let Some((t, prev)) = self.last {
            let wall = now.saturating_duration_since(t).as_secs_f64();
            let cpus = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
            if wall > 0.0 {
                let used = busy.saturating_sub(prev) as f64 / 1e7;
                self.pct = Some((used / wall / cpus * 100.0).clamp(0.0, 100.0));
            }
        }
        self.last = Some((now, busy));
        self.pct
    }
}

/// Kernel + user time of this process, in 100 ns units.
#[cfg(windows)]
fn process_time_100ns() -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
    // SAFETY: the pseudo handle needs no closing; the four out pointers are valid FILETIMEs.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    let v = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    (ok != 0).then(|| v(k) + v(u))
}

#[cfg(target_os = "macos")]
fn process_time_100ns() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage writes the process's usage into this buffer on success.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: getrusage succeeded.
    let usage = unsafe { usage.assume_init() };
    let ticks = |t: libc::timeval| t.tv_sec as u64 * 10_000_000 + t.tv_usec as u64 * 10;
    Some(ticks(usage.ru_utime) + ticks(usage.ru_stime))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::history::Sample;

    #[test]
    fn y_steps_are_round_and_cover_the_top() {
        const MIB: f64 = 1024.0 * 1024.0;
        assert_eq!(y_scale(0.0), (20.0 * 1024.0, 20.0 * 1024.0));
        let (top, step) = y_scale(700.0 * 1024.0);
        assert_eq!((top, step), (800.0 * 1024.0, 200.0 * 1024.0));
        let (top, step) = y_scale(9.6 * MIB);
        assert_eq!(step, 5.0 * MIB);
        assert_eq!(top, 10.0 * MIB);
        let (top, step) = y_scale(280.0 * MIB);
        assert_eq!((top, step), (300.0 * MIB, 100.0 * MIB));
        assert_eq!(y_scale(1.5 * MIB), (2.0 * MIB, 1.0 * MIB));
    }

    #[test]
    fn legend_reads_ratios_over_ten_seconds() {
        let mut h = History::new();
        assert_eq!(Legend::of(&h, None).retrans, "—");
        for _ in 0..12 {
            h.push(Sample {
                net_bps: 10e6,
                data_bps: 9e6,
                raw_bps: 10e6,
                payload_bps: 7e6,
                tcp_retrans_bps: 2e4,
                tcp_out_bps: 10e6,
                rtt_ms: 31.0,
            });
        }
        let l = Legend::of(&h, Some(2.4));
        assert_eq!(
            (l.saved.as_str(), l.retrans.as_str(), l.rtt.as_str(), l.cpu.as_str()),
            ("30%", "0.2%", "31 ms", "2%")
        );
        assert_eq!(params_text(4, 4 << 20, 3), "4 · 4 MiB · zstd 3");
        assert_eq!(params_text(2, 1 << 20, 0), "2 · 1 MiB · zstd —");
    }

    #[test]
    fn cpu_meter_reads_this_process() {
        let mut m = CpuMeter::default();
        let t = Instant::now();
        assert_eq!(m.sample(t), None, "one reading is not a rate");
        let spin = Instant::now();
        while spin.elapsed() < std::time::Duration::from_millis(50) {
            std::hint::black_box(0u64);
        }
        let p = m.sample(t + STEP).expect("a rate after two readings");
        assert!((0.0..=100.0).contains(&p));
    }
}
