//! The explorer view: devices on the left, the peer's folders in the middle, and the chosen
//! folder's items as a sortable table on the right.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use eframe::egui::{self, Align, Align2, Color32, FontId, Layout, Rect, RichText, Sense, Ui, UiBuilder, pos2, vec2};
use egui_phosphor::regular as icon;

use super::app::App;
use super::devices_panel::{Choice, DeviceList, DeviceView};
use super::side_by_side::no_peer;
use super::source::{Dir, DirSize, Entry};
use super::theme::{Palette, ROW_H};
use super::tree::{self, Load, Mods, NodePath, PathStyle, Shown, join};
use super::{fmt, paint};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Size,
    Modified,
}

/// The right-hand table: one remote folder's items, folders first.
pub struct FileTable {
    pub path: String,
    generation: u64,
    pub load: Load,
    /// In display order.
    pub entries: Vec<Entry>,
    pub total: u64,
    pub sort: SortKey,
    pub ascending: bool,
    selected: HashSet<String>,
    anchor: Option<usize>,
    /// The sizes of the listed folders, by name, as far as they are known.
    sizes: HashMap<String, DirSize>,
    /// Folder sizes are still coming.
    sizes_coming: bool,
    /// Sorted by size and a folder's size became final (or went) since the last sort.
    needs_sort: bool,
}

impl Default for FileTable {
    fn default() -> Self {
        Self::new()
    }
}

impl FileTable {
    pub fn new() -> Self {
        FileTable {
            path: String::new(),
            generation: 0,
            load: Load::NotLoaded,
            entries: Vec::new(),
            total: 0,
            sort: SortKey::Name,
            ascending: true,
            selected: HashSet::new(),
            anchor: None,
            sizes: HashMap::new(),
            sizes_coming: false,
            needs_sort: false,
        }
    }

    /// Show `path`; its listing must be fetched with `generation`.
    pub fn open(&mut self, path: &str, generation: u64) {
        self.path = path.to_string();
        self.generation = generation;
        self.load = Load::Loading;
        self.entries.clear();
        self.total = 0;
        self.selected.clear();
        self.anchor = None;
        self.sizes.clear();
        self.sizes_coming = false;
        self.needs_sort = false;
    }

    /// The listing arrived, without folder sizes.
    pub fn apply(&mut self, generation: u64, res: Result<Dir, String>) {
        self.apply_listing(generation, res, false);
    }

    /// A folder size of listing `generation` arrived (ignored for another listing or a file).
    pub fn apply_size(&mut self, generation: u64, name: &str, size: DirSize) {
        if generation != self.generation || self.load != Load::Loaded {
            return;
        }
        // Kept by name; only folders read it (a file cannot share a folder's name).
        let slot = self.sizes.entry(name.to_string()).or_insert(size);
        // A finished size stays until the new walk has finished too.
        if size.done || !slot.done {
            *slot = size;
        }
        // Growing sizes move no rows; only a final one does (a few times per folder, not 4×/s).
        self.needs_sort |= self.sort == SortKey::Size && size.done;
    }

    /// No more sizes will come for listing `generation`.
    pub fn sizes_end(&mut self, generation: u64) {
        if generation != self.generation {
            return;
        }
        self.sizes_coming = false;
        // A walk that broke off: what it had counted is not the folder's size.
        let before = self.sizes.len();
        self.sizes.retain(|_, s| s.done);
        self.needs_sort |= self.sort == SortKey::Size && self.sizes.len() != before;
    }

    /// What the size column shows for `row`.
    pub fn shown_size(&self, row: usize) -> Option<Shown> {
        let e = self.entries.get(row)?;
        if !e.is_dir {
            return Some(Shown::File(e.size));
        }
        match self.sizes.get(&e.name) {
            Some(s) => Some(Shown::Dir(*s)),
            None => self.sizes_coming.then_some(Shown::Pending),
        }
    }

    /// Sort again if sizes became final while sorted by size (once per frame, not per size),
    /// unless `held`: the pointer is over the table or a button is down, where a row moving
    /// under it would take the click. The selection and the shift-click anchor stay on their items.
    pub fn sort_if_needed(&mut self, held: bool) {
        if held || !std::mem::take(&mut self.needs_sort) {
            return;
        }
        let anchor = self.anchor.and_then(|a| self.entries.get(a)).map(|e| (e.name.clone(), e.is_dir));
        self.resort();
        self.anchor =
            anchor.and_then(|(name, is_dir)| self.entries.iter().position(|e| e.name == name && e.is_dir == is_dir));
    }

    /// The listing arrived; `sized` when the sizes of its folders follow.
    pub fn apply_listing(&mut self, generation: u64, res: Result<Dir, String>, sized: bool) {
        if generation != self.generation || self.load != Load::Loading {
            return;
        }
        match res {
            Ok(dir) => {
                self.sizes_coming = sized;
                self.entries = dir.entries;
                self.total = dir.total;
                self.load = Load::Loaded;
                self.resort();
            }
            Err(msg) => self.load = Load::Failed(msg),
        }
    }

    fn resort(&mut self) {
        let (key, asc) = (self.sort, self.ascending);
        let sizes = &self.sizes;
        // A folder's size is everything below it; one not known yet counts as 0.
        let size = |e: &Entry| if e.is_dir { sizes.get(&e.name).map_or(0, |s| s.bytes) } else { e.size };
        self.entries.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                let o = match key {
                    SortKey::Name => Ordering::Equal,
                    SortKey::Size => size(a).cmp(&size(b)),
                    SortKey::Modified => a.mtime_ns.cmp(&b.mtime_ns),
                }
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name));
                if asc { o } else { o.reverse() }
            })
        });
        self.anchor = None;
    }

    /// Sort by `key`; the same key again flips the direction.
    pub fn set_sort(&mut self, key: SortKey) {
        if self.sort == key {
            self.ascending = !self.ascending;
        } else {
            self.sort = key;
            self.ascending = true;
        }
        self.resort();
    }

    pub fn click(&mut self, row: usize, mods: Mods) {
        if row >= self.entries.len() {
            return;
        }
        match (mods.shift, self.anchor) {
            (true, Some(a)) => {
                if !mods.ctrl {
                    self.selected.clear();
                }
                for e in &self.entries[a.min(row)..=a.max(row)] {
                    self.selected.insert(e.name.clone());
                }
            }
            _ if mods.ctrl => {
                let name = &self.entries[row].name;
                if !self.selected.remove(name) {
                    self.selected.insert(name.clone());
                }
                self.anchor = Some(row);
            }
            _ => {
                self.selected.clear();
                self.selected.insert(self.entries[row].name.clone());
                self.anchor = Some(row);
            }
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    pub fn is_selected(&self, row: usize) -> bool {
        self.entries.get(row).is_some_and(|e| self.selected.contains(&e.name))
    }

    /// Selected items, in display order, with paths below the share root.
    pub fn selected(&self) -> Vec<NodePath> {
        self.entries
            .iter()
            .filter(|e| self.selected.contains(&e.name))
            .map(|e| NodePath {
                path: join(&self.path, &e.name, PathStyle::Posix),
                name: e.name.clone(),
                is_dir: e.is_dir,
            })
            .collect()
    }

    pub fn entry_path(&self, row: usize) -> String {
        join(&self.path, &self.entries[row].name, PathStyle::Posix)
    }
}

const GAP: f32 = 8.0;
const DEVICES_W: f32 = 214.0;
const FOLDERS_W: f32 = 268.0;
const DEVICE_ROW_H: f32 = 42.0;
const SIZE_W: f32 = 96.0;
const TIME_W: f32 = 132.0;

/// A toolbar button of the table.
enum Tool {
    Nav(String),
    Download,
    UploadFiles,
    UploadFolder,
    Refresh,
}

impl App {
    pub(super) fn explorer(&mut self, ui: &mut Ui, pal: &Palette) {
        let full = ui.available_rect_before_wrap();
        let dev = Rect::from_min_size(full.min, vec2(DEVICES_W, full.height()));
        let rest = Rect::from_min_max(pos2(dev.right() + GAP, full.top()), full.max);
        ui.scope_builder(UiBuilder::new().max_rect(dev), |ui| self.device_column(ui, pal));
        if self.remote.is_none() {
            let loading = self.devices.loading;
            let hint = self.no_peer_hint("왼쪽에서 상대 기기를 고르세요");
            ui.scope_builder(UiBuilder::new().max_rect(rest), |ui| {
                paint::pane(pal).show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    no_peer(ui, pal, hint, loading);
                });
            });
            return;
        }
        let folders = Rect::from_min_size(rest.min, vec2(FOLDERS_W, full.height()));
        let table = Rect::from_min_max(pos2(folders.right() + GAP, full.top()), full.max);
        ui.scope_builder(UiBuilder::new().max_rect(folders), |ui| self.folder_column(ui, pal));
        ui.scope_builder(UiBuilder::new().max_rect(table), |ui| self.table_column(ui, pal));
    }

    fn device_column(&mut self, ui: &mut Ui, pal: &Palette) {
        let mut chosen: Option<Choice> = None;
        let mut refresh = false;
        paint::pane(pal).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let loading = self.devices.loading;
            paint::header(ui, pal, icon::DEVICES, "기기", |ui| {
                let b = ui.add_enabled(!loading, paint::icon_button(icon::ARROW_CLOCKWISE));
                refresh = b.on_hover_text("목록 새로 고침").clicked();
            });
            paint::rule(ui, pal);
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                // Bottom first: the typed name or address.
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    let w = ui.available_width() - 56.0;
                    let id = egui::Id::new("device-column-manual");
                    let te = paint::input(ui, pal, id, &mut self.devices.manual, "이름 또는 주소", w);
                    let ok = !self.devices.manual.trim().is_empty();
                    let enter = te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.add_enabled(ok, egui::Button::new("연결")).clicked() || (ok && enter) {
                        chosen = Some(self.devices.resolve(self.devices.manual.trim()));
                    }
                });
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    ui.label(RichText::new("직접 입력").size(12.5).color(pal.muted));
                });
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    egui::ScrollArea::vertical().id_salt("device-rows").auto_shrink([false, false]).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        if let Some(e) = &self.devices.error {
                            ui.add(egui::Label::new(RichText::new(e).size(12.5).color(pal.danger)).wrap());
                            ui.add_space(6.0);
                        }
                        if loading && self.devices.devices.is_empty() {
                            ui.horizontal(|ui| {
                                ui.add_space(6.0);
                                ui.add(egui::Spinner::new().size(14.0).color(pal.muted));
                                ui.label(RichText::new("불러오는 중…").size(13.0).color(pal.muted));
                            });
                        }
                        let list = &self.devices;
                        match &list.selected {
                            Some(Choice::Typed(h)) => typed_row(ui, pal, h),
                            Some(Choice::Device { id, name }) if list.find(id).is_none() => {
                                two_line_row(ui, pal, name, "목록에 없는 기기", (pal.guide, true), true);
                            }
                            _ => {}
                        }
                        let sel = list.selected_id();
                        for d in &list.devices {
                            if device_row(ui, pal, d, &list.display_name(d), sel == Some(d.dev.id.as_str())) {
                                chosen = Some(Choice::Device { id: d.dev.id.clone(), name: d.dev.name.clone() });
                            }
                        }
                        if self.devices.devices.is_empty() && !loading && self.devices.error.is_none() {
                            ui.label(RichText::new("표시할 기기가 없습니다.").size(13.0).color(pal.muted));
                        }
                    });
                });
            });
        });
        if refresh {
            self.refresh_devices();
        }
        if let Some(c) = chosen {
            self.choose(c);
        }
    }

    fn folder_column(&mut self, ui: &mut Ui, pal: &Palette) {
        let Some(r) = self.remote.as_mut() else { return };
        let mut go = None;
        paint::pane(pal).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            paint::header(ui, pal, icon::HARD_DRIVES, &format!("{} 공유 폴더", r.peer.label), |_| {});
            paint::rule(ui, pal);
            let (id, key) = (r.folders_id(), r.folders_key);
            let pending = &mut self.pending;
            let resp = tree::show(ui, &mut r.folders, pal, id, &mut |q| pending.push((key, q)));
            if let Some(n) = resp.clicked
                && r.folders.is_selected(n)
            {
                go = Some(r.folders.node(n).path.clone());
            }
        });
        if let Some(p) = go
            && self.remote.as_ref().is_some_and(|r| r.table.path != p || r.table.load != Load::Loading)
        {
            self.browse(&p);
        }
    }

    fn table_column(&mut self, ui: &mut Ui, pal: &Palette) {
        let picking = self.picking;
        let Some(r) = self.remote.as_mut() else { return };
        let mut tool = None;
        paint::pane(pal).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let t = &r.table;
            let (l, rt) = egui::Sides::new().height(32.0).shrink_left().truncate().show(
                ui,
                |ui| breadcrumb(ui, pal, &r.peer.label, &t.path),
                |ui| toolbar(ui, pal, t, picking),
            );
            tool = l.map(Tool::Nav).or(rt);
            paint::rule(ui, pal);
            let mods: Mods = ui.input(|i| i.modifiers).into();
            if let Some(tl) = table_body(ui, pal, &mut r.table, mods) {
                tool = Some(tl);
            }
        });
        let Some(tool) = tool else { return };
        let path = r.table.path.clone();
        match tool {
            Tool::Nav(p) => self.browse(&p),
            Tool::Download => {
                let items = r.table.selected();
                self.pick_download(items);
            }
            Tool::UploadFiles => self.pick_upload(false),
            Tool::UploadFolder => self.pick_upload(true),
            Tool::Refresh => {
                for q in r.folders.refresh(&path) {
                    self.pending.push((r.folders_key, q));
                }
                self.open_table(&path, true);
            }
        }
    }
}

/// The table's buttons, drawn right to left: 올리기, 내려받기, refresh.
fn toolbar(ui: &mut Ui, pal: &Palette, t: &FileTable, picking: bool) -> Option<Tool> {
    let mut tool = None;
    let ready = t.load == Load::Loaded && !picking;
    ui.add_enabled_ui(ready, |ui| {
        let b = paint::primary(format!("{}  올리기", icon::UPLOAD_SIMPLE), pal).min_size(vec2(0.0, 28.0));
        egui::containers::menu::MenuButton::from_button(b).ui(ui, |ui| {
            if ui.button(format!("{}  파일 올리기…", icon::FILE)).clicked() {
                tool = Some(Tool::UploadFiles);
            }
            if ui.button(format!("{}  폴더 올리기…", icon::FOLDER)).clicked() {
                tool = Some(Tool::UploadFolder);
            }
        });
    });
    let any = !t.selected.is_empty() && !picking;
    let b = egui::Button::new(format!("{}  내려받기", icon::DOWNLOAD_SIMPLE)).min_size(vec2(0.0, 28.0));
    if ui.add_enabled(any, b).on_disabled_hover_text("내려받을 항목을 고르세요").clicked() {
        tool = Some(Tool::Download);
    }
    if ui.add(paint::icon_button(icon::ARROW_CLOCKWISE)).on_hover_text("새로 고침").clicked() {
        tool = Some(Tool::Refresh);
    }
    tool
}

/// A listed device: a status dot, its `name` (with its DNS name when another device has the
/// same name), and `status · OS` under it. True when clicked.
fn device_row(ui: &mut Ui, pal: &Palette, d: &DeviceView, name: &str, selected: bool) -> bool {
    let (c, hollow, status) = DeviceList::look(d, pal);
    let os = os_name(&d.dev.os);
    let sub = if os.is_empty() { status.to_string() } else { format!("{status} · {os}") };
    two_line_row(ui, pal, name, &sub, (c, hollow), selected)
}

/// The typed host, shown selected above the list.
fn typed_row(ui: &mut Ui, pal: &Palette, host: &str) {
    two_line_row(ui, pal, host, "직접 입력한 주소", (pal.accent, true), true);
}

fn two_line_row(ui: &mut Ui, pal: &Palette, name: &str, sub: &str, dot: (Color32, bool), selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), DEVICE_ROW_H), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, name));
    let fill = if selected {
        pal.accent_soft
    } else if resp.hovered() {
        pal.hover
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect.shrink2(vec2(1.0, 1.0)), 6.0, fill);
    paint::dot(ui, pos2(rect.left() + 14.0, rect.top() + 14.0), dot.0, dot.1);
    let x = rect.left() + 26.0;
    let top = Rect::from_min_max(pos2(x, rect.top() + 4.0), pos2(rect.right() - 8.0, rect.top() + 24.0));
    let cut = paint::text(ui, top, name, FontId::proportional(14.0), pal.text, Align2::LEFT_CENTER);
    let bottom = Rect::from_min_max(pos2(x, rect.top() + 22.0), pos2(rect.right() - 8.0, rect.bottom() - 3.0));
    paint::text(ui, bottom, sub, FontId::proportional(12.0), pal.muted, Align2::LEFT_CENTER);
    let resp = if cut { resp.on_hover_text(name) } else { resp };
    resp.clicked()
}

/// `windows` → `Windows`, as Tailscale names them.
fn os_name(os: &str) -> String {
    match os.to_ascii_lowercase().as_str() {
        "windows" => "Windows".into(),
        "linux" => "Linux".into(),
        "macos" => "macOS".into(),
        "ios" => "iOS".into(),
        "android" => "Android".into(),
        "freebsd" => "FreeBSD".into(),
        _ => os.to_string(),
    }
}

/// `HOME-NAS › backup › 2026`; returns the folder clicked. Long paths keep the root and the last two.
fn breadcrumb(ui: &mut Ui, pal: &Palette, label: &str, path: &str) -> Option<String> {
    let mut go = None;
    ui.add_space(4.0);
    ui.spacing_mut().item_spacing.x = 2.0;
    let parts: Vec<&str> = if path.is_empty() { Vec::new() } else { path.split('/').collect() };
    let crumb = |ui: &mut Ui, text: String, last: bool| -> bool {
        if last {
            ui.add(egui::Label::new(RichText::new(text).size(14.0).strong().color(pal.text)).truncate());
            false
        } else {
            let b = egui::Button::new(RichText::new(text).size(14.0).color(pal.muted)).frame(false);
            ui.add(b).clicked()
        }
    };
    let sep = |ui: &mut Ui| {
        ui.label(RichText::new(icon::CARET_RIGHT).size(12.0).color(pal.guide));
    };
    if crumb(ui, format!("{}  {label}", icon::HARD_DRIVES), parts.is_empty()) {
        go = Some(String::new());
    }
    let start = if parts.len() > 4 { parts.len() - 2 } else { 0 };
    if start > 0 {
        sep(ui);
        ui.label(RichText::new("…").size(14.0).color(pal.muted));
    }
    for i in start..parts.len() {
        sep(ui);
        if crumb(ui, parts[i].to_string(), i + 1 == parts.len()) {
            go = Some(parts[..=i].join("/"));
        }
    }
    go
}

fn table_cols(r: Rect) -> (Rect, Rect, Rect, Rect) {
    let time = Rect::from_min_max(pos2(r.right() - 10.0 - TIME_W, r.top()), pos2(r.right() - 10.0, r.bottom()));
    let size = Rect::from_min_max(pos2(time.left() - 16.0 - SIZE_W, r.top()), pos2(time.left() - 16.0, r.bottom()));
    let glyph = Rect::from_min_size(pos2(r.left() + 8.0, r.top()), vec2(22.0, r.height()));
    let name = Rect::from_min_max(pos2(glyph.right() + 6.0, r.top()), pos2(size.left() - 12.0, r.bottom()));
    (glyph, name, size, time)
}

/// The sortable list of the open folder. Sorting and selection are applied here; navigation and
/// retries come back as a [`Tool`].
fn table_body(ui: &mut Ui, pal: &Palette, t: &mut FileTable, mods: Mods) -> Option<Tool> {
    let mut out = None;
    t.sort_if_needed(ui.rect_contains_pointer(ui.max_rect()) || ui.input(|i| i.pointer.any_down()));
    let small = FontId::proportional(12.5);
    let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let (_, c_name, c_size, c_time) = table_cols(head);
    let mut sort = None;
    for (key, rect, label, align) in [
        (SortKey::Name, c_name, "이름", Align2::LEFT_CENTER),
        (SortKey::Size, c_size, "크기", Align2::RIGHT_CENTER),
        (SortKey::Modified, c_time, "수정 시각", Align2::RIGHT_CENTER),
    ] {
        let resp = ui.interact(rect, ui.id().with(("sort", label)), Sense::click());
        let text = if t.sort == key {
            format!("{label} {}", if t.ascending { icon::CARET_UP } else { icon::CARET_DOWN })
        } else {
            label.to_string()
        };
        let color = if t.sort == key || resp.hovered() { pal.text } else { pal.muted };
        paint::text(ui, rect, &text, small.clone(), color, align);
        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            sort = Some(key);
        }
    }
    paint::rule(ui, pal);
    let footer_h = 22.0;
    let body_h = (ui.available_height() - footer_h).max(0.0);
    let mut click = None;
    let mut open = None;
    match &t.load {
        Load::Loading | Load::NotLoaded => {
            ui.allocate_ui(vec2(ui.available_width(), body_h), |ui| {
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    ui.add(egui::Spinner::new().size(14.0).color(pal.muted));
                    ui.label(RichText::new("불러오는 중…").size(13.0).color(pal.muted));
                });
            });
        }
        Load::Failed(msg) => {
            ui.allocate_ui(vec2(ui.available_width(), body_h), |ui| {
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    ui.label(RichText::new(icon::WARNING).size(15.0).color(pal.danger));
                    ui.add(egui::Label::new(RichText::new(msg).size(13.0).color(pal.danger)).wrap());
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    if ui.button("다시 시도").clicked() {
                        out = Some(Tool::Nav(t.path.clone()));
                    }
                });
            });
        }
        Load::Loaded if t.entries.is_empty() => {
            ui.allocate_ui(vec2(ui.available_width(), body_h), |ui| {
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    ui.label(RichText::new("빈 폴더입니다").size(13.0).color(pal.muted));
                });
            });
        }
        Load::Loaded => {
            let body = FontId::proportional(14.0);
            egui::ScrollArea::vertical()
                .id_salt(("table-rows", t.path.as_str()))
                .max_height(body_h)
                .auto_shrink([false, false])
                .show_rows(ui, ROW_H, t.entries.len(), |ui, range| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for i in range {
                        let e = &t.entries[i];
                        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
                        let fill = if t.is_selected(i) {
                            pal.accent_soft
                        } else if resp.hovered() {
                            pal.hover
                        } else {
                            Color32::TRANSPARENT
                        };
                        ui.painter().rect_filled(rect.shrink2(vec2(2.0, 1.0)), 5.0, fill);
                        let (c_glyph, c_name, c_size, c_time) = table_cols(rect);
                        let (glyph, color) = if e.is_dir { (icon::FOLDER, pal.folder) } else { (icon::FILE, pal.file) };
                        let p = ui.painter();
                        p.text(c_glyph.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(16.0), color);
                        let cut = paint::text(ui, c_name, &e.name, body.clone(), pal.text, Align2::LEFT_CENTER);
                        let shown = t.shown_size(i);
                        if let Some(s) = shown {
                            let painter = ui.painter_at(c_size.expand(1.0));
                            tree::paint_size(ui, &painter, c_size.right(), c_size.center().y, s, pal);
                        }
                        paint::text(ui, c_time, &fmt::time(e.mtime_ns), small.clone(), pal.muted, Align2::RIGHT_CENTER);
                        let over_size = resp.hover_pos().is_some_and(|p| c_size.contains(p));
                        let resp = match shown {
                            Some(Shown::Dir(s)) if over_size => resp.on_hover_text(fmt::dir_size_tip(&s)),
                            _ if cut => resp.on_hover_text(&e.name),
                            _ => resp,
                        };
                        if resp.double_clicked() && e.is_dir {
                            open = Some(t.entry_path(i));
                        } else if resp.clicked() {
                            click = Some(i);
                        }
                    }
                });
        }
    }
    let shown = t.entries.len() as u64;
    let mut foot = if t.total > shown {
        format!("목록 일부만 표시: 전체 {}개 중 {shown}개", t.total)
    } else {
        format!("항목 {shown}개")
    };
    if !t.selected.is_empty() {
        foot += &format!(" · {}개 선택", t.selected.len());
    }
    if t.load == Load::Loaded {
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), footer_h), Sense::hover());
        paint::text(ui, r.shrink2(vec2(10.0, 0.0)), &foot, small, pal.muted, Align2::LEFT_CENTER);
    }
    if let Some(k) = sort {
        t.set_sort(k);
    }
    if let Some(i) = click {
        t.click(i, mods);
    }
    if let Some(p) = open {
        return Some(Tool::Nav(p));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, is_dir: bool, size: u64, mtime_ns: i64) -> Entry {
        Entry { name: name.into(), is_dir, size, mtime_ns }
    }

    fn listing() -> Result<Dir, String> {
        let entries = vec![e("b.txt", false, 5, 3), e("A", true, 0, 1), e("a.txt", false, 9, 1), e("Z", true, 0, 2)];
        Ok(Dir { total: entries.len() as u64, entries })
    }

    fn names(t: &FileTable) -> Vec<&str> {
        t.entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn table_sorts_folders_first_then_by_column() {
        let mut t = FileTable::new();
        t.open("backup", 1);
        assert_eq!(t.load, Load::Loading);
        t.apply(1, listing());
        assert_eq!(t.load, Load::Loaded);
        assert_eq!(names(&t), ["A", "Z", "a.txt", "b.txt"]);
        t.set_sort(SortKey::Size);
        assert_eq!(names(&t), ["A", "Z", "b.txt", "a.txt"]);
        t.set_sort(SortKey::Size);
        assert!(!t.ascending);
        assert_eq!(names(&t), ["Z", "A", "a.txt", "b.txt"]);
        t.set_sort(SortKey::Modified);
        assert!(t.ascending);
        assert_eq!(names(&t), ["A", "Z", "a.txt", "b.txt"]);
    }

    #[test]
    fn table_ignores_stale_results_and_selects_by_row() {
        let mut t = FileTable::new();
        t.open("x", 1);
        t.open("y", 2);
        t.apply(1, listing());
        assert_eq!(t.load, Load::Loading, "the old folder's listing is dropped");
        t.apply(2, listing());
        t.click(0, Mods::default());
        t.click(2, Mods { shift: true, ..Mods::default() });
        let sel: Vec<String> = t.selected().into_iter().map(|p| p.path).collect();
        assert_eq!(sel, ["y/A", "y/Z", "y/a.txt"]);
        t.set_sort(SortKey::Size);
        assert!(t.is_selected(0) && t.is_selected(1) && t.is_selected(3), "the selection follows the items");
        t.click(3, Mods { ctrl: true, ..Mods::default() });
        assert_eq!(t.selected().len(), 2);
        t.open("z", 3);
        assert!(t.selected().is_empty());
    }

    fn sz(bytes: u64, done: bool) -> DirSize {
        DirSize { bytes, files: bytes / 10, done, partial: false }
    }

    fn row(t: &FileTable, name: &str) -> usize {
        t.entries.iter().position(|e| e.name == name).unwrap()
    }

    #[test]
    fn table_takes_folder_sizes_by_name() {
        let mut t = FileTable::new();
        t.open("x", 1);
        t.apply_listing(1, listing(), true);
        assert_eq!(t.shown_size(row(&t, "A")), Some(Shown::Pending));
        assert_eq!(t.shown_size(row(&t, "b.txt")), Some(Shown::File(5)));
        t.apply_size(1, "A", sz(40, false));
        assert_eq!(t.shown_size(row(&t, "A")), Some(Shown::Dir(sz(40, false))));
        t.apply_size(1, "A", sz(50, true));
        t.apply_size(0, "Z", sz(70, true));
        t.apply_size(1, "b.txt", sz(70, true));
        assert_eq!(t.shown_size(row(&t, "A")), Some(Shown::Dir(sz(50, true))));
        assert_eq!(t.shown_size(row(&t, "Z")), Some(Shown::Pending), "another listing's size is ignored");
        assert_eq!(t.shown_size(row(&t, "b.txt")), Some(Shown::File(5)), "files keep their own size");
        t.apply_size(1, "Z", sz(3, false));
        t.sizes_end(1);
        assert_eq!(t.shown_size(row(&t, "Z")), None, "a walk that broke off shows nothing");
        assert_eq!(t.shown_size(row(&t, "A")), Some(Shown::Dir(sz(50, true))));
        t.open("y", 2);
        t.apply(2, listing());
        assert_eq!(t.shown_size(row(&t, "A")), None, "a new folder starts without sizes");
    }

    #[test]
    fn table_sorts_folders_by_their_size() {
        let mut t = FileTable::new();
        t.open("x", 1);
        t.apply_listing(1, listing(), true);
        t.apply_size(1, "A", sz(50, true));
        t.set_sort(SortKey::Size);
        assert_eq!(names(&t), ["Z", "A", "b.txt", "a.txt"], "an unknown size counts as 0");
        t.click(row(&t, "A"), Mods::default());
        t.apply_size(1, "Z", sz(100, true));
        t.sort_if_needed(false);
        assert_eq!(names(&t), ["A", "Z", "b.txt", "a.txt"]);
        assert!(t.is_selected(0), "the selection follows the folder");
        t.click(2, Mods { shift: true, ..Mods::default() });
        let sel: Vec<String> = t.selected().into_iter().map(|p| p.name).collect();
        assert_eq!(sel, ["A", "Z", "b.txt"], "the anchor followed it too");
        t.set_sort(SortKey::Size);
        assert_eq!(names(&t), ["Z", "A", "a.txt", "b.txt"]);
    }

    #[test]
    fn sizes_reorder_the_table_only_when_final_and_never_under_the_pointer() {
        let mut t = FileTable::new();
        t.open("x", 1);
        t.apply_listing(1, listing(), true);
        t.set_sort(SortKey::Size);
        t.set_sort(SortKey::Size);
        assert_eq!(names(&t), ["Z", "A", "a.txt", "b.txt"], "largest first; no sizes yet");
        t.click(row(&t, "Z"), Mods::default());
        t.apply_size(1, "A", sz(500, false));
        t.sort_if_needed(false);
        assert_eq!(names(&t), ["Z", "A", "a.txt", "b.txt"], "a growing size moves no row");
        t.apply_size(1, "A", sz(900, true));
        t.sort_if_needed(true);
        assert_eq!(names(&t), ["Z", "A", "a.txt", "b.txt"], "not while the pointer is over the table");
        t.sort_if_needed(true);
        assert_eq!(names(&t)[0], "Z");
        t.sort_if_needed(false);
        assert_eq!(names(&t), ["A", "Z", "a.txt", "b.txt"], "once the pointer has left");
        assert!(t.is_selected(row(&t, "Z")) && !t.is_selected(row(&t, "A")), "the selection stays on its item");
        t.sort_if_needed(false);
        assert_eq!(names(&t)[0], "A");
    }

    #[test]
    fn table_shows_errors() {
        let mut t = FileTable::new();
        t.open("x", 4);
        t.apply(4, Err("폴더를 찾을 수 없습니다.".into()));
        assert_eq!(t.load, Load::Failed("폴더를 찾을 수 없습니다.".into()));
        assert!(t.entries.is_empty());
    }
}
