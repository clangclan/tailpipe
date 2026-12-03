//! The side-by-side view: this PC on the left, the peer's shared folder on the right, and the
//! send and receive buttons between them.

use eframe::egui::{self, Id, Rect, RichText, Ui, UiBuilder, pos2, vec2};
use egui_phosphor::regular as icon;

use super::app::{App, LOCAL_TREE, LOCAL_TREE_ID, plan_jobs};
use super::paint;
use super::queue::Direction;
use super::theme::Palette;
use super::tree::{self, NodePath};

/// Width of the column with the send and receive buttons.
const MID_W: f32 = 124.0;

/// Items and the folder they go into.
type Plan = (Vec<NodePath>, String);

impl App {
    pub(super) fn side_by_side(&mut self, ui: &mut Ui, pal: &Palette) {
        let full = ui.available_rect_before_wrap();
        let pane_w = ((full.width() - MID_W) / 2.0).floor();
        let left = Rect::from_min_size(full.min, vec2(pane_w, full.height()));
        let right = Rect::from_min_max(pos2(full.right() - pane_w, full.top()), full.max);
        let mid = Rect::from_min_max(pos2(left.right(), full.top()), pos2(right.left(), full.bottom()));
        ui.scope_builder(UiBuilder::new().max_rect(left), |ui| self.local_pane(ui, pal));
        ui.scope_builder(UiBuilder::new().max_rect(mid), |ui| self.transfer_buttons(ui, pal));
        ui.scope_builder(UiBuilder::new().max_rect(right), |ui| self.remote_pane(ui, pal));
    }

    fn local_pane(&mut self, ui: &mut Ui, pal: &Palette) {
        paint::pane(pal).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let mut refresh = false;
            paint::header(ui, pal, icon::DESKTOP, "내 PC", |ui| {
                refresh = ui.add(paint::icon_button(icon::ARROW_CLOCKWISE)).on_hover_text("새로 고침").clicked();
            });
            if refresh {
                self.refresh_local_roots();
                for q in self.local.refresh_all() {
                    self.pending.push((LOCAL_TREE, q));
                }
            }
            let sel = self.local.selected_paths();
            let note = match sel.len() {
                0 => "보낼 항목이나 받을 폴더를 고르세요".to_string(),
                1 => sel[0].path.clone(),
                n => format!("{n}개 선택"),
            };
            paint::subline(ui, pal, &note);
            paint::rule(ui, pal);
            let remote_id = self.remote.as_ref().map(|r| r.tree_id());
            let pending = &mut self.pending;
            let resp = tree::show(ui, &mut self.local, pal, Id::new(LOCAL_TREE_ID), &mut |q| {
                pending.push((LOCAL_TREE, q));
            });
            if let Some((node, items)) = resp.dropped
                && Some(items.origin) == remote_id
            {
                let dest = self.local.node(node).path.clone();
                self.enqueue(Direction::Pull, &items.items, &dest);
            }
        });
    }

    fn remote_pane(&mut self, ui: &mut Ui, pal: &Palette) {
        paint::pane(pal).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let loading = self.devices.loading;
            let hint = self.no_peer_hint("위에서 상대 기기를 고르세요");
            let Some(r) = self.remote.as_mut() else {
                no_peer(ui, pal, hint, loading);
                return;
            };
            let mut refresh = false;
            paint::header(ui, pal, icon::HARD_DRIVES, &format!("{} 공유 폴더", r.peer.label), |ui| {
                refresh = ui.add(paint::icon_button(icon::ARROW_CLOCKWISE)).on_hover_text("새로 고침").clicked();
            });
            let key = r.tree_key;
            if refresh {
                for q in r.tree.refresh_all() {
                    self.pending.push((key, q));
                }
            }
            let sel = r.tree.selected_paths();
            let note = match sel.len() {
                0 => "받을 항목이나 보낼 폴더를 고르세요".to_string(),
                1 => format!("/{}", sel[0].path),
                n => format!("{n}개 선택"),
            };
            paint::subline(ui, pal, &note);
            paint::rule(ui, pal);
            let id = r.tree_id();
            let pending = &mut self.pending;
            let resp = tree::show(ui, &mut r.tree, pal, id, &mut |q| pending.push((key, q)));
            if let Some((node, items)) = resp.dropped
                && items.origin == Id::new(LOCAL_TREE_ID)
            {
                let dest = r.tree.node(node).path.clone();
                self.enqueue(Direction::Push, &items.items, &dest);
            }
        });
    }

    fn transfer_buttons(&mut self, ui: &mut Ui, pal: &Palette) {
        let (send, recv) = self.side_plans();
        let mut go = None;
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() / 2.0 - 64.0).max(0.0));
            let b = paint::primary(format!("보내기  {}", icon::ARROW_RIGHT), pal).min_size(vec2(100.0, 34.0));
            let r = ui.add_enabled(send.is_some(), b);
            if r.on_disabled_hover_text("왼쪽에서 보낼 항목을, 오른쪽에서 넣을 폴더를 고르세요.").clicked()
            {
                go = send.map(|p| (Direction::Push, p));
            }
            ui.add_space(10.0);
            let b = paint::primary(format!("{}  받기", icon::ARROW_LEFT), pal).min_size(vec2(100.0, 34.0));
            let r = ui.add_enabled(recv.is_some(), b);
            if r.on_disabled_hover_text("오른쪽에서 받을 항목을, 왼쪽에서 넣을 폴더를 고르세요.").clicked()
            {
                go = recv.map(|p| (Direction::Pull, p));
            }
            ui.add_space(14.0);
            ui.label(RichText::new("끌어다 놓아도\n됩니다").size(12.0).color(pal.muted));
        });
        if let Some((dir, (items, dest))) = go {
            self.enqueue(dir, &items, &dest);
        }
    }

    /// What 보내기 and 받기 would queue right now, if anything.
    fn side_plans(&self) -> (Option<Plan>, Option<Plan>) {
        let Some(r) = &self.remote else { return (None, None) };
        let send = r
            .tree
            .destination()
            .map(|d| (self.local.selected_paths(), r.tree.node(d).path.clone()))
            .filter(|(items, dest)| !plan_jobs(Direction::Push, items, dest, &r.peer).is_empty());
        let recv = self
            .local
            .destination()
            .map(|d| (r.tree.selected_paths(), self.local.node(d).path.clone()))
            .filter(|(items, dest)| !plan_jobs(Direction::Pull, items, dest, &r.peer).is_empty());
        (send, recv)
    }
}

/// The empty peer pane: how to pick a device.
pub(super) fn no_peer(ui: &mut Ui, pal: &Palette, hint: &str, loading: bool) {
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() / 2.0 - 70.0).max(0.0));
        ui.label(RichText::new(icon::PLUGS).size(40.0).color(pal.file));
        ui.add_space(10.0);
        if loading {
            ui.horizontal(|ui| {
                // Centre the spinner and its text together.
                let w = 16.0 + ui.spacing().item_spacing.x + 170.0;
                ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
                ui.add(egui::Spinner::new().size(14.0).color(pal.muted));
                ui.label(RichText::new("기기 목록을 불러오는 중…").size(15.0).color(pal.text));
            });
        } else {
            ui.label(RichText::new(hint).size(15.0).color(pal.text));
        }
        ui.add_space(4.0);
        ui.label(RichText::new("Tailpipe가 켜진 기기 이름 앞에는 초록 점이 붙습니다.").size(12.5).color(pal.muted));
    });
}
