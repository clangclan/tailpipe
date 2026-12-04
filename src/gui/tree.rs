//! A lazily loaded folder tree: the model (nodes, flattened rows, selection) and its drawing.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use eframe::egui::text::{LayoutJob, TextFormat, TextWrapping};
use eframe::egui::{self, Align2, Color32, FontId, Id, Rect, Sense, Stroke, Ui, pos2, vec2};
use egui_phosphor::regular as icon;

use super::fmt;
#[cfg(test)]
use super::source::Entry;
use super::source::{Dir, DirSize};
use super::theme::{INDENT, Palette, ROW_H};

pub type NodeId = usize;

/// How paths below a root are joined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathStyle {
    /// `C:\a\b`
    Windows,
    /// `a/b` (remote share paths; `""` is the share root)
    Posix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeIcon {
    Folder,
    File,
    Drive,
    Quick,
    Share,
}

/// A top-level entry of a tree.
#[derive(Debug, Clone)]
pub struct RootSpec {
    pub label: String,
    pub path: String,
    pub icon: NodeIcon,
    pub style: PathStyle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Load {
    NotLoaded,
    Loading,
    Loaded,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct Node {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ns: i64,
    pub icon: NodeIcon,
    pub style: PathStyle,
    pub depth: u16,
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
    pub expanded: bool,
    pub load: Load,
    /// Set when the listing was cut short: the full count.
    pub truncated: Option<u64>,
    /// A folder's size (everything below it), as far as it is known.
    pub dir_size: Option<DirSize>,
    /// The sizes of this folder's subfolders are still coming.
    sizes_coming: bool,
    generation: u64,
    alive: bool,
}

/// What the size column shows for a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    File(u64),
    /// A folder's totals; still growing unless `done`.
    Dir(DirSize),
    /// The folder's size is coming but nothing is known yet.
    Pending,
}

/// One drawn line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub id: NodeId,
    pub depth: u16,
    pub kind: RowKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Node,
    /// The load error, or the "only part of the list" note, of node `id`, shown under it.
    Message,
}

/// A listing to fetch for `node`; its result goes back through [`TreeModel::apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadReq {
    pub node: NodeId,
    pub generation: u64,
    pub path: String,
}

/// A selected item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodePath {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
}

impl From<egui::Modifiers> for Mods {
    fn from(m: egui::Modifiers) -> Self {
        Mods { ctrl: m.command || m.ctrl, shift: m.shift }
    }
}

pub fn join(dir: &str, name: &str, style: PathStyle) -> String {
    match style {
        _ if dir.is_empty() => name.to_string(),
        PathStyle::Windows if dir.ends_with('\\') => format!("{dir}{name}"),
        PathStyle::Windows => format!("{dir}\\{name}"),
        PathStyle::Posix => format!("{dir}/{name}"),
    }
}

pub struct TreeModel {
    nodes: Vec<Node>,
    free: Vec<NodeId>,
    roots: Vec<NodeId>,
    rows: Vec<Row>,
    selected: HashSet<NodeId>,
    anchor: Option<NodeId>,
    next_generation: u64,
    /// Hide files (the explorer view's folder tree).
    pub folders_only: bool,
}

impl TreeModel {
    pub fn new(roots: Vec<RootSpec>) -> Self {
        let mut m = TreeModel {
            nodes: Vec::new(),
            free: Vec::new(),
            roots: Vec::new(),
            rows: Vec::new(),
            selected: HashSet::new(),
            anchor: None,
            next_generation: 1,
            folders_only: false,
        };
        for r in roots {
            let id = m.alloc(Node {
                name: r.label,
                path: r.path,
                is_dir: true,
                size: 0,
                mtime_ns: 0,
                icon: r.icon,
                style: r.style,
                depth: 0,
                parent: None,
                children: Vec::new(),
                expanded: false,
                load: Load::NotLoaded,
                truncated: None,
                dir_size: None,
                sizes_coming: false,
                generation: 0,
                alive: true,
            });
            m.roots.push(id);
        }
        m.rebuild();
        m
    }

    /// Replace the top level with `roots` (a drive came or went). A root whose path is still
    /// there keeps its folders and selection and takes the new label; the rest are dropped.
    /// True if anything changed.
    pub fn set_roots(&mut self, roots: Vec<RootSpec>) -> bool {
        let same = roots.len() == self.roots.len()
            && roots.iter().zip(&self.roots).all(|(r, &id)| {
                let n = &self.nodes[id];
                n.path == r.path && n.name == r.label && n.icon == r.icon && n.style == r.style
            });
        if same {
            return false;
        }
        let mut old: HashMap<String, Vec<NodeId>> = HashMap::new();
        for id in self.roots.drain(..) {
            old.entry(self.nodes[id].path.clone()).or_default().push(id);
        }
        for r in roots {
            let previous = old.get_mut(&r.path).and_then(|ids| {
                if ids.is_empty() {
                    return None;
                }
                let pos = ids.iter().position(|&id| self.nodes[id].name == r.label).unwrap_or(0);
                Some(ids.remove(pos))
            });
            let id = match previous {
                Some(id) => {
                    let n = &mut self.nodes[id];
                    n.name = r.label;
                    n.icon = r.icon;
                    n.style = r.style;
                    id
                }
                None => self.alloc(Node {
                    name: r.label,
                    path: r.path,
                    is_dir: true,
                    size: 0,
                    mtime_ns: 0,
                    icon: r.icon,
                    style: r.style,
                    depth: 0,
                    parent: None,
                    children: Vec::new(),
                    expanded: false,
                    load: Load::NotLoaded,
                    truncated: None,
                    dir_size: None,
                    sizes_coming: false,
                    generation: 0,
                    alive: true,
                }),
            };
            self.roots.push(id);
        }
        for gone in old.into_values().flatten() {
            self.free_subtree(gone);
        }
        self.rebuild();
        true
    }

    fn alloc(&mut self, n: Node) -> NodeId {
        match self.free.pop() {
            Some(id) => {
                self.nodes[id] = n;
                id
            }
            None => {
                self.nodes.push(n);
                self.nodes.len() - 1
            }
        }
    }

    fn free_subtree(&mut self, id: NodeId) {
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            let n = &mut self.nodes[id];
            stack.append(&mut n.children);
            n.alive = false;
            n.generation = 0;
            n.load = Load::NotLoaded;
            self.selected.remove(&id);
            if self.anchor == Some(id) {
                self.anchor = None;
            }
            self.free.push(id);
        }
    }

    fn start_load(&mut self, id: NodeId) -> LoadReq {
        let generation = self.next_generation;
        self.next_generation += 1;
        let n = &mut self.nodes[id];
        n.generation = generation;
        n.load = Load::Loading;
        LoadReq { node: id, generation, path: n.path.clone() }
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id]
    }

    pub fn roots(&self) -> &[NodeId] {
        &self.roots
    }

    /// A live folder or file with this path.
    pub fn find(&self, path: &str) -> Option<NodeId> {
        (0..self.nodes.len()).find(|&i| self.nodes[i].alive && self.nodes[i].path == path)
    }

    /// Expand or collapse `id`. Returns the listing to fetch when a folder opens unloaded.
    pub fn toggle(&mut self, id: NodeId) -> Option<LoadReq> {
        if !self.nodes[id].is_dir {
            return None;
        }
        let req = if self.nodes[id].expanded {
            self.nodes[id].expanded = false;
            self.deselect_below(id);
            None
        } else {
            self.nodes[id].expanded = true;
            matches!(self.nodes[id].load, Load::NotLoaded | Load::Failed(_)).then(|| self.start_load(id))
        };
        self.rebuild();
        req
    }

    /// Expand `id` (if it is a closed folder), returning the listing to fetch if needed.
    pub fn expand(&mut self, id: NodeId) -> Option<LoadReq> {
        if self.nodes[id].is_dir && !self.nodes[id].expanded { self.toggle(id) } else { None }
    }

    fn deselect_below(&mut self, id: NodeId) {
        let mut stack = self.nodes[id].children.clone();
        while let Some(c) = stack.pop() {
            self.selected.remove(&c);
            if self.anchor == Some(c) {
                self.anchor = None;
            }
            stack.extend_from_slice(&self.nodes[c].children);
        }
    }

    /// Fetch `id` again (the [다시 시도] button).
    pub fn retry(&mut self, id: NodeId) -> Option<LoadReq> {
        if !self.nodes[id].is_dir {
            return None;
        }
        self.nodes[id].expanded = true;
        let req = self.start_load(id);
        self.rebuild();
        Some(req)
    }

    /// The listing of `node` arrived, without folder sizes. Results of an older request are ignored.
    pub fn apply(&mut self, node: NodeId, generation: u64, res: Result<Dir, String>) {
        self.apply_listing(node, generation, res, false);
    }

    /// The listing of `node` arrived; `sized` when the sizes of its folders follow
    /// ([`TreeModel::apply_size`], then [`TreeModel::sizes_end`]).
    pub fn apply_listing(&mut self, node: NodeId, generation: u64, res: Result<Dir, String>, sized: bool) {
        let Some(n) = self.nodes.get(node) else { return };
        if !n.alive || n.generation != generation || n.load != Load::Loading {
            return;
        }
        match res {
            Err(msg) => self.nodes[node].load = Load::Failed(msg),
            Ok(dir) => {
                let mut entries = dir.entries;
                entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase(), e.name.clone()));
                let (parent_path, style, depth) = {
                    let n = &self.nodes[node];
                    (n.path.clone(), n.style, n.depth + 1)
                };
                let mut old: HashMap<(String, bool), NodeId> = std::mem::take(&mut self.nodes[node].children)
                    .into_iter()
                    .map(|c| ((self.nodes[c].name.clone(), self.nodes[c].is_dir), c))
                    .collect();
                let mut kids = Vec::with_capacity(entries.len());
                for e in &entries {
                    let id = match old.remove(&(e.name.clone(), e.is_dir)) {
                        Some(id) => {
                            let k = &mut self.nodes[id];
                            k.size = e.size;
                            k.mtime_ns = e.mtime_ns;
                            id
                        }
                        None => self.alloc(Node {
                            name: e.name.clone(),
                            path: join(&parent_path, &e.name, style),
                            is_dir: e.is_dir,
                            size: e.size,
                            mtime_ns: e.mtime_ns,
                            icon: if e.is_dir { NodeIcon::Folder } else { NodeIcon::File },
                            style,
                            depth,
                            parent: Some(node),
                            children: Vec::new(),
                            expanded: false,
                            load: Load::NotLoaded,
                            truncated: None,
                            dir_size: None,
                            sizes_coming: false,
                            generation: 0,
                            alive: true,
                        }),
                    };
                    kids.push(id);
                }
                for (_, gone) in old {
                    self.free_subtree(gone);
                }
                let n = &mut self.nodes[node];
                n.children = kids;
                n.load = Load::Loaded;
                n.truncated = (dir.total > entries.len() as u64).then_some(dir.total);
                n.sizes_coming = sized;
            }
        }
        self.rebuild();
    }

    /// A subfolder size of `parent`'s listing `generation` arrived. Sizes of an older listing,
    /// or of a folder no longer listed, are ignored.
    pub fn apply_size(&mut self, parent: NodeId, generation: u64, name: &str, size: DirSize) {
        let Some(n) = self.nodes.get(parent) else { return };
        if !n.alive || n.generation != generation || n.load != Load::Loaded {
            return;
        }
        // Children are in listing order: folders first, then by name (see `apply_listing`).
        let key = (false, name.to_lowercase(), name);
        let found = n.children.binary_search_by(|&c| {
            let k = &self.nodes[c];
            (!k.is_dir, k.name.to_lowercase(), k.name.as_str()).cmp(&key)
        });
        let Ok(i) = found else { return };
        let c = n.children[i];
        let k = &mut self.nodes[c];
        // A finished size stays until the new walk has finished too.
        if size.done || !k.dir_size.is_some_and(|s| s.done) {
            k.dir_size = Some(size);
        }
    }

    /// No more sizes will come for `parent`'s listing `generation`.
    pub fn sizes_end(&mut self, parent: NodeId, generation: u64) {
        let Some(n) = self.nodes.get_mut(parent) else { return };
        if !n.alive || n.generation != generation {
            return;
        }
        n.sizes_coming = false;
        for i in 0..self.nodes[parent].children.len() {
            let c = self.nodes[parent].children[i];
            let k = &mut self.nodes[c];
            if k.dir_size.is_some_and(|s| !s.done) {
                // A walk that broke off: what it had counted is not the folder's size.
                k.dir_size = None;
            }
        }
    }

    /// What the size column shows for `id`.
    pub fn shown_size(&self, id: NodeId) -> Option<Shown> {
        let n = &self.nodes[id];
        if !n.is_dir {
            return Some(Shown::File(n.size));
        }
        let Some(parent) = n.parent else { return self.children_total(id) };
        match n.dir_size {
            Some(s) => Some(Shown::Dir(s)),
            None => self.nodes[parent].sizes_coming.then_some(Shown::Pending),
        }
    }

    /// A root's size: its listed files and folders added up, still growing until every
    /// folder's walk is done. `None` before it is listed, when it is listed only in part, or
    /// when some folder's size will not come.
    fn children_total(&self, id: NodeId) -> Option<Shown> {
        let n = &self.nodes[id];
        let listed = n.load == Load::Loaded || (n.load == Load::Loading && !n.children.is_empty());
        if !listed || n.truncated.is_some() {
            return None;
        }
        let mut total = DirSize { bytes: 0, files: 0, done: true, partial: false };
        for &c in &n.children {
            let k = &self.nodes[c];
            let (bytes, files, done) = match (k.is_dir, k.dir_size) {
                (false, _) => (k.size, 1, true),
                (true, Some(s)) => (s.bytes, s.files, s.done),
                (true, None) => (0, 0, false),
            };
            total.bytes = total.bytes.saturating_add(bytes);
            total.files += files;
            total.done &= done;
        }
        (total.done || n.sizes_coming).then_some(Shown::Dir(total))
    }

    /// Re-fetch every loaded folder whose path is `path`.
    pub fn refresh(&mut self, path: &str) -> Vec<LoadReq> {
        let ids: Vec<NodeId> = (0..self.nodes.len())
            .filter(|&i| {
                let n = &self.nodes[i];
                n.alive && n.is_dir && n.path == path && n.load != Load::NotLoaded
            })
            .collect();
        let reqs = ids.into_iter().map(|i| self.start_load(i)).collect();
        self.rebuild();
        reqs
    }

    /// Re-fetch every folder that has been listed (the refresh button).
    pub fn refresh_all(&mut self) -> Vec<LoadReq> {
        let ids: Vec<NodeId> = (0..self.nodes.len())
            .filter(|&i| {
                let n = &self.nodes[i];
                n.alive && n.is_dir && n.load != Load::NotLoaded
            })
            .collect();
        let reqs = ids.into_iter().map(|i| self.start_load(i)).collect();
        self.rebuild();
        reqs
    }

    pub fn select(&mut self, id: NodeId, mods: Mods) {
        let anchor_row = self.anchor.and_then(|a| self.row_of(a));
        match (mods.shift, anchor_row, self.row_of(id)) {
            (true, Some(a), Some(b)) => {
                if !mods.ctrl {
                    self.selected.clear();
                }
                let (lo, hi) = (a.min(b), a.max(b));
                for r in &self.rows[lo..=hi] {
                    if r.kind == RowKind::Node {
                        self.selected.insert(r.id);
                    }
                }
            }
            _ if mods.ctrl => {
                if !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
                self.anchor = Some(id);
            }
            _ => {
                self.selected.clear();
                self.selected.insert(id);
                self.anchor = Some(id);
            }
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    fn row_of(&self, id: NodeId) -> Option<usize> {
        self.rows.iter().position(|r| r.id == id && r.kind == RowKind::Node)
    }

    /// Rebuild the rows after changing [`TreeModel::folders_only`].
    pub fn refresh_rows(&mut self) {
        self.rebuild();
    }

    pub fn is_selected(&self, id: NodeId) -> bool {
        self.selected.contains(&id)
    }

    /// Selected items in row order.
    pub fn selected_paths(&self) -> Vec<NodePath> {
        self.rows
            .iter()
            .filter(|r| r.kind == RowKind::Node && self.selected.contains(&r.id))
            .map(|r| {
                let n = &self.nodes[r.id];
                NodePath { path: n.path.clone(), name: n.name.clone(), is_dir: n.is_dir }
            })
            .collect()
    }

    /// The single selected node, if exactly one is selected.
    pub fn selected_one(&self) -> Option<NodeId> {
        (self.selected.len() == 1).then(|| *self.selected.iter().next().unwrap())
    }

    /// Where a transfer into this tree should go: the selected folder, or the folder that holds
    /// the selected file. `None` unless exactly one item is selected.
    pub fn destination(&self) -> Option<NodeId> {
        let id = self.selected_one()?;
        if self.nodes[id].is_dir { Some(id) } else { self.nodes[id].parent }
    }

    fn rebuild(&mut self) {
        let mut rows = std::mem::take(&mut self.rows);
        rows.clear();
        let mut stack: Vec<Row> =
            self.roots.iter().rev().map(|&id| Row { id, depth: 0, kind: RowKind::Node }).collect();
        while let Some(row) = stack.pop() {
            rows.push(row);
            if row.kind == RowKind::Message {
                continue;
            }
            let n = &self.nodes[row.id];
            if !n.expanded {
                continue;
            }
            let below = row.depth + 1;
            if matches!(n.load, Load::Failed(_)) {
                stack.push(Row { id: row.id, depth: below, kind: RowKind::Message });
                continue;
            }
            // Pushed in reverse so they pop in order: the note goes last.
            if n.truncated.is_some() {
                stack.push(Row { id: row.id, depth: below, kind: RowKind::Message });
            }
            for &c in n.children.iter().rev() {
                if !self.folders_only || self.nodes[c].is_dir {
                    stack.push(Row { id: c, depth: below, kind: RowKind::Node });
                }
            }
        }
        self.rows = rows;
    }
}

/// What is dragged between trees, tables and lists.
#[derive(Debug, Clone)]
pub struct DragItems {
    /// The widget the drag started in (drops back onto it are ignored).
    pub origin: Id,
    pub items: Vec<NodePath>,
}

#[derive(Default)]
pub struct TreeResponse {
    /// A file was double-clicked.
    pub activated: Option<NodeId>,
    /// The selection changed (by a click).
    pub clicked: Option<NodeId>,
    /// Items from elsewhere were dropped on this folder.
    pub dropped: Option<(NodeId, Arc<DragItems>)>,
}

enum Action {
    Select(NodeId, Mods),
    Toggle(NodeId),
    Retry(NodeId),
    Activate(NodeId),
    Drag(NodeId),
    Drop(NodeId, Arc<DragItems>),
}

fn node_icon(n: &Node) -> &'static str {
    match n.icon {
        NodeIcon::Folder if n.expanded => icon::FOLDER_OPEN,
        NodeIcon::Folder => icon::FOLDER,
        NodeIcon::File => icon::FILE,
        NodeIcon::Drive => icon::HARD_DRIVE,
        NodeIcon::Quick => icon::STAR,
        NodeIcon::Share => icon::HARD_DRIVES,
    }
}

/// Draw `model` (only the visible rows) and handle clicks, keys and drag and drop.
/// `on_load` receives the listings to fetch.
pub fn show(
    ui: &mut Ui,
    model: &mut TreeModel,
    pal: &Palette,
    id: Id,
    on_load: &mut dyn FnMut(LoadReq),
) -> TreeResponse {
    let mut actions: Vec<Action> = Vec::new();
    let wide = ui.available_width() > 420.0;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical().id_salt(id).auto_shrink([false, false]).show_rows(
            ui,
            ROW_H,
            model.rows().len(),
            |ui, range| {
                for i in range {
                    let row = model.rows()[i];
                    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::hover());
                    match row.kind {
                        RowKind::Node => draw_node(ui, model, pal, id, row, rect, wide, &mut actions),
                        RowKind::Message => draw_message(ui, model, pal, row, rect, &mut actions),
                    }
                }
            },
        );
    });
    let mut out = TreeResponse::default();
    for a in actions {
        match a {
            Action::Select(n, m) => {
                model.select(n, m);
                out.clicked = Some(n);
            }
            Action::Toggle(n) => {
                if let Some(r) = model.toggle(n) {
                    on_load(r);
                }
            }
            Action::Retry(n) => {
                if let Some(r) = model.retry(n) {
                    on_load(r);
                }
            }
            Action::Activate(n) => out.activated = Some(n),
            Action::Drag(n) => {
                if !model.is_selected(n) {
                    model.select(n, Mods::default());
                }
            }
            Action::Drop(n, p) => out.dropped = Some((n, p)),
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_node(
    ui: &mut Ui,
    model: &TreeModel,
    pal: &Palette,
    tree_id: Id,
    row: Row,
    rect: Rect,
    wide: bool,
    actions: &mut Vec<Action>,
) {
    let n = model.node(row.id);
    let resp = ui.interact(rect, tree_id.with(("row", row.id)), Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    let selected = model.is_selected(row.id);
    let destination = if n.is_dir { Some(row.id) } else { n.parent };
    let drop_target =
        destination.is_some() && resp.dnd_hover_payload::<DragItems>().is_some_and(|p| p.origin != tree_id);
    let fill = if drop_target || selected {
        pal.accent_soft
    } else if resp.hovered() {
        pal.hover
    } else {
        Color32::TRANSPARENT
    };
    painter.rect_filled(rect.shrink2(vec2(2.0, 1.0)), 5.0, fill);
    if drop_target {
        painter.rect_stroke(rect.shrink2(vec2(2.0, 1.0)), 5.0, Stroke::new(1.0, pal.accent), egui::StrokeKind::Inside);
    }
    let x0 = rect.left() + 6.0;
    let cy = rect.center().y;
    // Indent guides, one per ancestor level.
    for d in 0..row.depth {
        let x = (x0 + d as f32 * INDENT + INDENT / 2.0).round() + 0.5;
        painter.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], Stroke::new(1.0, pal.guide));
    }
    let chev = Rect::from_min_size(pos2(x0 + row.depth as f32 * INDENT, rect.top()), vec2(INDENT, ROW_H));
    let small = FontId::proportional(12.5);
    if n.is_dir {
        let glyph = if n.expanded { icon::CARET_DOWN } else { icon::CARET_RIGHT };
        painter.text(chev.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(13.0), pal.muted);
    }
    let icon_x = chev.right() + 2.0;
    let color = match n.icon {
        NodeIcon::File => pal.file,
        NodeIcon::Quick => pal.accent,
        _ => pal.folder,
    };
    painter.text(pos2(icon_x, cy), Align2::LEFT_CENTER, node_icon(n), FontId::proportional(16.0), color);
    let name_x = icon_x + 22.0;
    // The size column is always there; the date only in a wide pane. The name gives way first.
    let (date_w, size_w) = if wide { (118.0, 78.0) } else { (0.0, 78.0) };
    let right = rect.right() - 10.0;
    let name_right = right - date_w - size_w - 8.0;
    let name_rect = Rect::from_min_max(pos2(name_x, rect.top()), pos2(name_right.max(name_x), rect.bottom()));
    let mut job = LayoutJob::single_section(n.name.clone(), TextFormat::simple(FontId::proportional(14.0), pal.text));
    job.wrap = TextWrapping::truncate_at_width(name_rect.width().max(1.0));
    let galley = ui.painter().layout_job(job);
    let (name_w, cut) = (galley.size().x, galley.elided);
    ui.painter_at(name_rect.expand(1.0)).galley(pos2(name_x, cy - galley.size().y / 2.0), galley, pal.text);
    if n.load == Load::Loading {
        let s = Rect::from_center_size(pos2((name_x + name_w + 14.0).min(name_right - 8.0), cy), vec2(12.0, 12.0));
        egui::Spinner::new().size(12.0).color(pal.muted).paint_at(ui, s);
    }
    let size_right = if wide { right - date_w - 8.0 } else { right };
    let size_rect = Rect::from_min_max(pos2(size_right - size_w, rect.top()), pos2(size_right, rect.bottom()));
    let shown = model.shown_size(row.id);
    match shown {
        Some(Shown::File(bytes)) => {
            painter.text(pos2(size_right, cy), Align2::RIGHT_CENTER, fmt::size(bytes), small.clone(), pal.muted);
        }
        Some(Shown::Dir(s)) => {
            painter.text(pos2(size_right, cy), Align2::RIGHT_CENTER, fmt::dir_size(&s), small.clone(), pal.muted);
        }
        Some(Shown::Pending) => {
            let s = Rect::from_center_size(pos2(size_right - 6.0, cy), vec2(10.0, 10.0));
            egui::Spinner::new().size(10.0).color(pal.muted).paint_at(ui, s);
        }
        None => {}
    }
    if wide && row.depth > 0 {
        painter.text(pos2(right, cy), Align2::RIGHT_CENTER, fmt::time(n.mtime_ns), small, pal.muted);
    }
    let over_size = resp.hover_pos().is_some_and(|p| size_rect.contains(p));
    if let (true, Some(Shown::Dir(s))) = (over_size, shown) {
        resp.clone().on_hover_text(format!("파일 {}개", fmt::count(s.files)));
    } else if cut {
        resp.clone().on_hover_text(&n.name);
    }
    // Clicks: the chevron toggles, a row selects, a double-click opens.
    let chev_hit = resp.clicked() && resp.interact_pointer_pos().is_some_and(|p| chev.contains(p));
    let mods: Mods = ui.input(|i| i.modifiers).into();
    if chev_hit && n.is_dir {
        actions.push(Action::Toggle(row.id));
    } else if resp.double_clicked() {
        actions.push(if n.is_dir { Action::Toggle(row.id) } else { Action::Activate(row.id) });
    } else if resp.clicked() {
        actions.push(Action::Select(row.id, mods));
    }
    if resp.drag_started() {
        actions.push(Action::Drag(row.id));
        let mut items: Vec<NodePath> = if model.is_selected(row.id) { model.selected_paths() } else { Vec::new() };
        if items.is_empty() {
            items.push(NodePath { path: n.path.clone(), name: n.name.clone(), is_dir: n.is_dir });
        }
        resp.dnd_set_drag_payload(DragItems { origin: tree_id, items });
    }
    if let Some(p) = resp.dnd_release_payload::<DragItems>()
        && p.origin != tree_id
        && let Some(t) = destination
    {
        actions.push(Action::Drop(t, p));
    }
}

fn draw_message(ui: &mut Ui, model: &TreeModel, pal: &Palette, row: Row, rect: Rect, actions: &mut Vec<Action>) {
    let n = model.node(row.id);
    let x = rect.left() + 6.0 + row.depth as f32 * INDENT + 4.0;
    let cy = rect.center().y;
    let painter = ui.painter_at(rect);
    for d in 0..row.depth {
        let gx = (rect.left() + 6.0 + d as f32 * INDENT + INDENT / 2.0).round() + 0.5;
        painter.line_segment([pos2(gx, rect.top()), pos2(gx, rect.bottom())], Stroke::new(1.0, pal.guide));
    }
    let small = FontId::proportional(12.5);
    match &n.load {
        Load::Failed(msg) => {
            painter.text(pos2(x, cy), Align2::LEFT_CENTER, icon::WARNING, FontId::proportional(14.0), pal.danger);
            let g = painter.layout_no_wrap(msg.clone(), small.clone(), pal.danger);
            let w = g.size().x.min(rect.right() - x - 120.0).max(0.0);
            ui.painter_at(Rect::from_min_max(pos2(x + 20.0, rect.top()), pos2(x + 20.0 + w, rect.bottom()))).galley(
                pos2(x + 20.0, cy - g.size().y / 2.0),
                g,
                pal.danger,
            );
            let b = Rect::from_min_size(pos2(x + 28.0 + w, rect.top() + 3.0), vec2(76.0, ROW_H - 6.0));
            let resp = ui.put(b, egui::Button::new(egui::RichText::new("다시 시도").size(12.5)).small());
            if resp.clicked() {
                actions.push(Action::Retry(row.id));
            }
        }
        _ => {
            let shown = n.children.len();
            let total = n.truncated.unwrap_or(shown as u64);
            let text = format!("목록 일부만 표시: 전체 {total}개 중 {shown}개");
            painter.text(pos2(x, cy), Align2::LEFT_CENTER, icon::INFO, FontId::proportional(14.0), pal.muted);
            painter.text(pos2(x + 20.0, cy), Align2::LEFT_CENTER, text, small, pal.muted);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn e(name: &str, is_dir: bool) -> Entry {
        Entry { name: name.into(), is_dir, size: if is_dir { 0 } else { 10 }, mtime_ns: 0 }
    }

    fn dir(entries: Vec<Entry>) -> Result<Dir, String> {
        let total = entries.len() as u64;
        Ok(Dir { entries, total })
    }

    fn share() -> TreeModel {
        TreeModel::new(vec![RootSpec {
            label: "공유 폴더".into(),
            path: String::new(),
            icon: NodeIcon::Share,
            style: PathStyle::Posix,
        }])
    }

    fn names(m: &TreeModel) -> Vec<(String, u16)> {
        m.rows()
            .iter()
            .map(|r| match r.kind {
                RowKind::Node => (m.node(r.id).name.clone(), r.depth),
                RowKind::Message => ("!".into(), r.depth),
            })
            .collect()
    }

    fn child(m: &TreeModel, parent: NodeId, name: &str) -> NodeId {
        *m.node(parent).children.iter().find(|&&c| m.node(c).name == name).unwrap()
    }

    /// share/ {A/ {x.txt}, b/, a.txt}, everything expanded.
    fn expanded() -> (TreeModel, NodeId, NodeId) {
        let mut m = share();
        let root = m.roots()[0];
        let r = m.toggle(root).unwrap();
        assert_eq!(r.path, "");
        m.apply(r.node, r.generation, dir(vec![e("b", true), e("a.txt", false), e("A", true)]));
        let a = child(&m, root, "A");
        let r = m.toggle(a).unwrap();
        assert_eq!(r.path, "A");
        m.apply(r.node, r.generation, dir(vec![e("x.txt", false)]));
        (m, root, a)
    }

    fn drive(label: &str, path: &str) -> RootSpec {
        RootSpec { label: label.into(), path: path.into(), icon: NodeIcon::Drive, style: PathStyle::Windows }
    }

    #[test]
    fn redirected_roots_release_only_the_removed_alias() {
        let mut tree = TreeModel::new(vec![drive("Desktop", "X:/"), drive("Documents", "X:/")]);
        let (desktop, docs) = (tree.roots()[0], tree.roots()[1]);
        tree.select(docs, Mods::default());
        assert!(tree.set_roots(vec![drive("Documents", "X:/")]));
        assert_eq!(tree.roots(), &[docs]);
        assert!(tree.is_selected(docs));
        assert!(!tree.nodes[desktop].alive);
    }

    #[test]
    fn set_roots_adds_and_drops_drives_and_keeps_open_ones() {
        let mut m = TreeModel::new(vec![drive("C", r"C:\"), drive("E", r"E:\")]);
        let c = m.roots()[0];
        let r = m.toggle(c).unwrap();
        m.apply(r.node, r.generation, dir(vec![e("Users", true)]));
        let e_drive = m.roots()[1];
        let r = m.toggle(e_drive).unwrap();
        m.apply(r.node, r.generation, dir(vec![e("photos", true)]));
        let photos = m.find(r"E:\photos").unwrap();
        m.select(photos, Mods::default());
        assert!(!m.set_roots(vec![drive("C", r"C:\"), drive("E", r"E:\")]), "nothing changed");
        assert!(m.set_roots(vec![drive("System (C:)", r"C:\"), drive("USB (F:)", r"F:\")]));
        assert_eq!(names(&m), [("System (C:)".to_string(), 0), ("Users".to_string(), 1), ("USB (F:)".to_string(), 0)]);
        assert_eq!(m.roots()[0], c, "C: kept its node");
        assert!(m.find(r"E:\photos").is_none());
        assert!(m.selected_paths().is_empty(), "the gone drive's selection went with it");
    }

    #[test]
    fn refresh_all_reloads_every_loaded_folder() {
        let (mut m, root, a) = expanded();
        let mut paths: Vec<String> = m.refresh_all().into_iter().map(|r| r.path).collect();
        paths.sort();
        assert_eq!(paths, ["", "A"]);
        assert_eq!(m.node(root).load, Load::Loading);
        assert_eq!(m.node(a).load, Load::Loading);
        assert_eq!(m.node(child(&m, root, "b")).load, Load::NotLoaded, "unopened folders stay unloaded");
    }

    #[test]
    fn flatten_orders_and_indents() {
        let (m, root, a) = expanded();
        let n = |s: &str, d: u16| (s.to_string(), d);
        assert_eq!(names(&m), [n("공유 폴더", 0), n("A", 1), n("x.txt", 2), n("b", 1), n("a.txt", 1)]);
        assert_eq!(m.node(child(&m, a, "x.txt")).path, "A/x.txt");
        assert_eq!(m.node(child(&m, root, "b")).path, "b");
    }

    #[test]
    fn windows_paths_join_with_backslashes() {
        let mut m = TreeModel::new(vec![RootSpec {
            label: "로컬 디스크 (C:)".into(),
            path: r"C:\".into(),
            icon: NodeIcon::Drive,
            style: PathStyle::Windows,
        }]);
        let root = m.roots()[0];
        let r = m.toggle(root).unwrap();
        m.apply(r.node, r.generation, dir(vec![e("Users", true)]));
        let users = child(&m, root, "Users");
        assert_eq!(m.node(users).path, r"C:\Users");
        let r = m.toggle(users).unwrap();
        m.apply(r.node, r.generation, dir(vec![e("새 폴더", true)]));
        assert_eq!(m.node(child(&m, users, "새 폴더")).path, r"C:\Users\새 폴더");
    }

    #[test]
    fn collapse_hides_descendants() {
        let (mut m, _, a) = expanded();
        let x = child(&m, a, "x.txt");
        m.select(x, Mods::default());
        assert_eq!(m.toggle(a), None);
        let n = |s: &str, d: u16| (s.to_string(), d);
        assert_eq!(names(&m), [n("공유 폴더", 0), n("A", 1), n("b", 1), n("a.txt", 1)]);
        assert!(m.selected_paths().is_empty(), "hidden rows are not left selected");
        assert_eq!(m.toggle(a), None, "an expanded-before folder opens without a new load");
        assert_eq!(m.rows().len(), 5);
    }

    #[test]
    fn shift_selects_a_visible_range() {
        let (mut m, root, a) = expanded();
        m.select(a, Mods::default());
        m.select(child(&m, root, "a.txt"), Mods { shift: true, ..Mods::default() });
        let sel: Vec<String> = m.selected_paths().into_iter().map(|p| p.path).collect();
        assert_eq!(sel, ["A", "A/x.txt", "b", "a.txt"]);
        m.select(child(&m, root, "b"), Mods::default());
        let sel: Vec<String> = m.selected_paths().into_iter().map(|p| p.path).collect();
        assert_eq!(sel, ["b"]);
    }

    #[test]
    fn ctrl_toggles() {
        let (mut m, root, a) = expanded();
        let b = child(&m, root, "b");
        let ctrl = Mods { ctrl: true, ..Mods::default() };
        m.select(a, Mods::default());
        m.select(b, ctrl);
        assert_eq!(m.selected_paths().len(), 2);
        m.select(a, ctrl);
        let sel = m.selected_paths();
        assert_eq!(sel, [NodePath { path: "b".into(), name: "b".into(), is_dir: true }]);
    }

    #[test]
    fn apply_sorts_and_marks_loaded() {
        let (m, root, a) = expanded();
        assert_eq!(m.node(root).load, Load::Loaded);
        assert_eq!(m.node(a).load, Load::Loaded);
        let kids: Vec<&str> = m.node(root).children.iter().map(|&c| m.node(c).name.as_str()).collect();
        assert_eq!(kids, ["A", "b", "a.txt"]);
    }

    #[test]
    fn failed_load_shows_error_and_can_retry() {
        let mut m = share();
        let root = m.roots()[0];
        let r = m.toggle(root).unwrap();
        assert_eq!(m.node(root).load, Load::Loading);
        m.apply(r.node, r.generation, Err("연결할 수 없습니다".into()));
        assert_eq!(m.node(root).load, Load::Failed("연결할 수 없습니다".into()));
        assert_eq!(m.rows()[1], Row { id: root, depth: 1, kind: RowKind::Message });
        let again = m.retry(root).unwrap();
        assert!(again.generation > r.generation);
        assert_eq!(m.node(root).load, Load::Loading);
        m.apply(again.node, again.generation, Err("x".into()));
        assert_eq!(m.toggle(root), None, "collapse");
        assert!(m.toggle(root).is_some(), "opening a failed folder loads it again");
    }

    #[test]
    fn stale_generation_is_ignored() {
        let mut m = share();
        let root = m.roots()[0];
        let first = m.toggle(root).unwrap();
        let second = m.refresh("").pop().unwrap();
        assert!(second.generation > first.generation);
        m.apply(first.node, first.generation, dir(vec![e("old", true)]));
        assert_eq!(m.node(root).load, Load::Loading);
        m.apply(second.node, second.generation, dir(vec![e("new", true)]));
        assert_eq!(m.node(m.node(root).children[0]).name, "new");
    }

    #[test]
    fn refresh_keeps_open_subfolders() {
        let (mut m, root, a) = expanded();
        let r = m.refresh("").pop().unwrap();
        m.apply(r.node, r.generation, dir(vec![e("A", true), e("c", true)]));
        assert_eq!(child(&m, root, "A"), a);
        assert!(m.node(a).expanded);
        let n = |s: &str, d: u16| (s.to_string(), d);
        assert_eq!(names(&m), [n("공유 폴더", 0), n("A", 1), n("x.txt", 2), n("c", 1)]);
    }

    #[test]
    fn truncated_listing_shows_a_note() {
        let mut m = share();
        let root = m.roots()[0];
        let r = m.toggle(root).unwrap();
        m.apply(r.node, r.generation, Ok(Dir { entries: vec![e("a", false)], total: 250_000 }));
        assert_eq!(m.node(root).truncated, Some(250_000));
        assert_eq!(m.rows().last().unwrap().kind, RowKind::Message);
    }

    #[test]
    fn folders_only_hides_files() {
        let (mut m, _, _) = expanded();
        m.folders_only = true;
        m.refresh_rows();
        let n = |s: &str, d: u16| (s.to_string(), d);
        assert_eq!(names(&m), [n("공유 폴더", 0), n("A", 1), n("b", 1)]);
    }

    fn sz(bytes: u64, files: u64, done: bool) -> DirSize {
        DirSize { bytes, files, done, partial: false }
    }

    /// share/ {A/, b/, a.txt (10 B)}, listed with sizes to follow. Returns the request generation.
    fn sized_share() -> (TreeModel, NodeId, u64) {
        let mut m = share();
        let root = m.roots()[0];
        let r = m.toggle(root).unwrap();
        m.apply_listing(r.node, r.generation, dir(vec![e("b", true), e("a.txt", false), e("A", true)]), true);
        (m, root, r.generation)
    }

    #[test]
    fn folder_sizes_fill_in() {
        let (mut m, root, g) = sized_share();
        let (a, b, file) = (child(&m, root, "A"), child(&m, root, "b"), child(&m, root, "a.txt"));
        assert_eq!(m.shown_size(file), Some(Shown::File(10)));
        assert_eq!(m.shown_size(a), Some(Shown::Pending), "coming, nothing known yet");
        m.apply_size(root, g, "A", sz(4096, 3, false));
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(4096, 3, false))));
        m.apply_size(root, g, "A", sz(9000, 7, true));
        assert_eq!(m.node(a).dir_size, Some(sz(9000, 7, true)));
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(9000, 7, true))));
        m.apply_size(root, g, "a.txt", sz(1, 1, true));
        m.apply_size(root, g, "없는 폴더", sz(1, 1, true));
        assert_eq!(m.shown_size(file), Some(Shown::File(10)), "files keep their own size");
        assert_eq!(m.shown_size(b), Some(Shown::Pending));
        // The walk of b broke off: what it had is not a size.
        m.apply_size(root, g, "b", sz(5, 1, false));
        m.sizes_end(root, g);
        assert_eq!(m.shown_size(b), None);
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(9000, 7, true))));
    }

    #[test]
    fn sizes_of_an_older_listing_are_ignored() {
        let (mut m, root, g) = sized_share();
        let a = child(&m, root, "A");
        let again = m.refresh("").pop().unwrap();
        m.apply_size(root, g, "A", sz(1, 1, true));
        assert_eq!(m.node(a).dir_size, None, "the parent is being listed again");
        m.apply_listing(root, again.generation, dir(vec![e("A", true)]), true);
        m.apply_size(root, g, "A", sz(1, 1, true));
        assert_eq!(m.node(a).dir_size, None);
        m.apply_size(root, again.generation, "A", sz(2, 1, true));
        assert_eq!(m.node(a).dir_size, Some(sz(2, 1, true)));
        m.sizes_end(root, g);
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(2, 1, true))));
    }

    #[test]
    fn a_refresh_keeps_the_finished_size_until_the_new_one_is_done() {
        let (mut m, root, g) = sized_share();
        let a = child(&m, root, "A");
        m.apply_size(root, g, "A", sz(100, 2, true));
        let again = m.refresh("").pop().unwrap();
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(100, 2, true))), "while listing again");
        m.apply_listing(root, again.generation, dir(vec![e("A", true), e("b", true)]), true);
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(100, 2, true))));
        m.apply_size(root, again.generation, "A", sz(5, 1, false));
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(100, 2, true))), "no jump back to a small number");
        m.apply_size(root, again.generation, "A", sz(120, 3, true));
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(120, 3, true))));
    }

    #[test]
    fn roots_add_up_their_children() {
        let (mut m, root, g) = sized_share();
        assert_eq!(m.shown_size(root), Some(Shown::Dir(sz(10, 1, false))), "the file so far");
        m.apply_size(root, g, "A", sz(1000, 4, true));
        m.apply_size(root, g, "b", sz(20, 2, false));
        assert_eq!(m.shown_size(root), Some(Shown::Dir(sz(1030, 7, false))));
        m.apply_size(root, g, "b", sz(500, 5, true));
        assert_eq!(m.shown_size(root), Some(Shown::Dir(sz(1510, 10, true))), "every folder is done");
        // Not listed yet, or listed only in part: no total.
        let unlisted = share();
        assert_eq!(unlisted.shown_size(unlisted.roots()[0]), None);
        let mut part = share();
        let r = part.toggle(part.roots()[0]).unwrap();
        part.apply_listing(r.node, r.generation, Ok(Dir { entries: vec![e("a", false)], total: 9 }), false);
        assert_eq!(part.shown_size(part.roots()[0]), None);
        // Sizes that stopped coming leave the root without a total.
        let (mut m, root, g) = sized_share();
        m.apply_size(root, g, "A", sz(1000, 4, true));
        m.sizes_end(root, g);
        assert_eq!(m.shown_size(root), None);
        // A listing of files only needs no sizes.
        let mut files = share();
        let r = files.toggle(files.roots()[0]).unwrap();
        files.apply(r.node, r.generation, dir(vec![e("x", false), e("y", false)]));
        assert_eq!(files.shown_size(files.roots()[0]), Some(Shown::Dir(sz(20, 2, true))));
    }

    #[test]
    fn folders_only_trees_take_sizes_too() {
        let (mut m, root, g) = sized_share();
        m.folders_only = true;
        m.refresh_rows();
        m.apply_size(root, g, "A", sz(7, 1, true));
        m.apply_size(root, g, "b", sz(3, 1, true));
        let n = |s: &str, d: u16| (s.to_string(), d);
        assert_eq!(names(&m), [n("공유 폴더", 0), n("A", 1), n("b", 1)]);
        assert_eq!(m.shown_size(child(&m, root, "A")), Some(Shown::Dir(sz(7, 1, true))));
        assert_eq!(m.shown_size(root), Some(Shown::Dir(sz(20, 3, true))), "hidden files still count");
    }

    #[test]
    fn flatten_100k_rows_quickly() {
        let mut m = share();
        let root = m.roots()[0];
        let r = m.toggle(root).unwrap();
        let entries = (0..100_000).map(|i| e(&format!("file {i:06}.bin"), false)).collect();
        m.apply(r.node, r.generation, dir(entries));
        assert_eq!(m.rows().len(), 100_001);
        let t = Instant::now();
        m.toggle(root);
        m.toggle(root);
        assert_eq!(m.rows().len(), 100_001);
        assert!(t.elapsed().as_millis() < 300, "collapse + expand took {:?}", t.elapsed());
    }
}
