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
    /// The parent's listing generation whose walk gave `dir_size`.
    size_gen: u64,
    /// The walk of this folder's subfolders was stopped (it was hidden): list it again when it opens.
    sizes_stale: bool,
    generation: u64,
    alive: bool,
}

impl Node {
    fn new(name: String, path: String, is_dir: bool, icon: NodeIcon, style: PathStyle) -> Node {
        Node {
            name,
            path,
            is_dir,
            size: 0,
            mtime_ns: 0,
            icon,
            style,
            depth: 0,
            parent: None,
            children: Vec::new(),
            expanded: false,
            load: Load::NotLoaded,
            truncated: None,
            dir_size: None,
            sizes_coming: false,
            size_gen: 0,
            sizes_stale: false,
            generation: 0,
            alive: true,
        }
    }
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
    /// Read the folder again (a refresh, a retry): do not take in a walk that started earlier.
    pub fresh: bool,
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
        PathStyle::Posix if dir.ends_with('/') => format!("{dir}{name}"),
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
    /// Walks to stop, see [`TreeModel::take_stopped`].
    stopped: Vec<(NodeId, u64)>,
    /// Listings to fetch, see [`TreeModel::take_loads`].
    loads: Vec<LoadReq>,
    /// The deepest row shown.
    max_depth: u16,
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
            stopped: Vec::new(),
            loads: Vec::new(),
            max_depth: 0,
        };
        for r in roots {
            let id = m.alloc(Node::new(r.label, r.path, true, r.icon, r.style));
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
                None => self.alloc(Node::new(r.label, r.path, true, r.icon, r.style)),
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
            if n.load == Load::Loading || n.sizes_coming {
                self.stopped.push((id, n.generation));
            }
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

    fn start_load(&mut self, id: NodeId, fresh: bool) -> LoadReq {
        let generation = self.next_generation;
        self.next_generation += 1;
        let n = &mut self.nodes[id];
        n.generation = generation;
        n.load = Load::Loading;
        n.sizes_stale = false;
        LoadReq { node: id, generation, path: n.path.clone(), fresh }
    }

    /// True if the node must be listed (again) when it opens.
    fn wants_load(&self, id: NodeId) -> bool {
        let n = &self.nodes[id];
        n.sizes_stale || matches!(n.load, Load::NotLoaded | Load::Failed(_))
    }

    /// Stop the walks of `id` and of the open folders below it (they are hidden now). What a
    /// stopped walk had counted is dropped; finished sizes stay. They are walked again on opening.
    fn stop_walks(&mut self, id: NodeId) {
        let mut stack = vec![id];
        while let Some(c) = stack.pop() {
            let n = &mut self.nodes[c];
            if n.load == Load::Loading || n.sizes_coming {
                self.stopped.push((c, n.generation));
                n.sizes_stale = true;
                if n.sizes_coming {
                    n.sizes_coming = false;
                    for i in 0..self.nodes[c].children.len() {
                        let k = self.nodes[c].children[i];
                        if self.nodes[k].dir_size.is_some_and(|s| !s.done) {
                            self.nodes[k].dir_size = None;
                        }
                    }
                }
            }
            for &k in &self.nodes[c].children {
                if self.nodes[k].expanded {
                    stack.push(k);
                }
            }
        }
    }

    /// List again the open folders below `id` whose walks were stopped.
    fn restart_walks_below(&mut self, id: NodeId) {
        let mut stack: Vec<NodeId> = self.nodes[id].children.clone();
        while let Some(c) = stack.pop() {
            if !self.nodes[c].is_dir || !self.nodes[c].expanded {
                continue;
            }
            if self.wants_load(c) {
                let req = self.start_load(c, false);
                self.loads.push(req);
            }
            stack.extend_from_slice(&self.nodes[c].children);
        }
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
            self.stop_walks(id);
            None
        } else {
            self.nodes[id].expanded = true;
            let req = self.wants_load(id).then(|| self.start_load(id, false));
            self.restart_walks_below(id);
            req
        };
        self.rebuild();
        req
    }

    /// The walks to stop since the last call: `(node, generation)` of folders that were
    /// collapsed (or hidden by a collapse, or dropped) while listed or walked.
    pub fn take_stopped(&mut self) -> Vec<(NodeId, u64)> {
        std::mem::take(&mut self.stopped)
    }

    /// Listings to fetch besides the ones returned: open folders below a folder that was opened
    /// again, whose walks were stopped.
    pub fn take_loads(&mut self) -> Vec<LoadReq> {
        std::mem::take(&mut self.loads)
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
        let req = self.start_load(id, true);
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
                        None => {
                            let icon = if e.is_dir { NodeIcon::Folder } else { NodeIcon::File };
                            let path = join(&parent_path, &e.name, style);
                            self.alloc(Node {
                                size: e.size,
                                mtime_ns: e.mtime_ns,
                                depth,
                                parent: Some(node),
                                ..Node::new(e.name.clone(), path, e.is_dir, icon, style)
                            })
                        }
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
                if !sized {
                    self.settle_total(node);
                }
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
            k.size_gen = generation;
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
            match &mut k.dir_size {
                // A walk that broke off: what it had counted is not the folder's size.
                Some(s) if !s.done => k.dir_size = None,
                // An older walk's total this walk did not confirm: the folder may have grown since.
                Some(s) if k.size_gen != generation => s.partial = true,
                _ => {}
            }
        }
        self.settle_total(parent);
    }

    /// Once `id` is listed in full and every folder in it has its finished size from this
    /// listing's walk, its own total is known without walking it again: take it, and pass the
    /// difference on to the finished sizes of the folders above (roots add theirs up anyway).
    fn settle_total(&mut self, id: NodeId) {
        let n = &self.nodes[id];
        if n.load != Load::Loaded || n.truncated.is_some() || n.sizes_coming || n.sizes_stale {
            return;
        }
        let (Some(parent), Some(old)) = (n.parent, n.dir_size) else { return };
        let mut total = DirSize { bytes: 0, files: 0, done: true, partial: false };
        for &c in &n.children {
            let k = &self.nodes[c];
            let s = match (k.is_dir, k.dir_size) {
                (false, _) => DirSize { bytes: k.size, files: 1, done: true, partial: false },
                (true, Some(s)) if s.done && k.size_gen == n.generation => s,
                _ => return,
            };
            total.bytes = total.bytes.saturating_add(s.bytes);
            total.files += s.files;
            total.partial |= s.partial;
        }
        if total == old {
            return;
        }
        let size_gen = self.nodes[parent].generation;
        let n = &mut self.nodes[id];
        n.dir_size = Some(total);
        n.size_gen = size_gen;
        if !old.done {
            // The walk above is still counting this folder; it brings its own totals.
            return;
        }
        let bytes = i128::from(total.bytes) - i128::from(old.bytes);
        let files = i128::from(total.files) - i128::from(old.files);
        let add = |v: u64, d: i128| u64::try_from((i128::from(v) + d).max(0)).unwrap_or(u64::MAX);
        let mut up = Some(parent);
        while let Some(a) = up {
            let k = &mut self.nodes[a];
            if k.parent.is_some()
                && let Some(s) = k.dir_size.as_mut()
                && s.done
            {
                s.bytes = add(s.bytes, bytes);
                s.files = add(s.files, files);
                s.partial |= total.partial;
            }
            up = k.parent;
        }
    }

    /// A folder's size as it stands: a finished total from an older walk while a new walk of
    /// its parent goes on is shown as being counted again.
    fn current_size(&self, id: NodeId) -> Option<DirSize> {
        let n = &self.nodes[id];
        let mut s = n.dir_size?;
        if let Some(p) = n.parent.map(|p| &self.nodes[p])
            && p.sizes_coming
            && n.size_gen != p.generation
        {
            s.done = false;
        }
        Some(s)
    }

    /// What the size column shows for `id`.
    pub fn shown_size(&self, id: NodeId) -> Option<Shown> {
        let n = &self.nodes[id];
        if !n.is_dir {
            return Some(Shown::File(n.size));
        }
        let Some(parent) = n.parent else { return self.children_total(id) };
        match self.current_size(id) {
            Some(s) => Some(Shown::Dir(s)),
            None => self.nodes[parent].sizes_coming.then_some(Shown::Pending),
        }
    }

    /// A root's size: its listed files and folders added up, still growing until every
    /// folder's walk is done; a spinner until every folder has a first figure. `None` before
    /// it is listed, when it is listed only in part, or when some folder's size will not come.
    fn children_total(&self, id: NodeId) -> Option<Shown> {
        let n = &self.nodes[id];
        let listed = n.load == Load::Loaded || (n.load == Load::Loading && !n.children.is_empty());
        if !listed || n.truncated.is_some() {
            return None;
        }
        let mut total = DirSize { bytes: 0, files: 0, done: true, partial: false };
        let mut missing = false;
        for &c in &n.children {
            let k = &self.nodes[c];
            let s = if k.is_dir {
                match self.current_size(c) {
                    Some(s) => s,
                    None => {
                        missing = true;
                        continue;
                    }
                }
            } else {
                DirSize { bytes: k.size, files: 1, done: true, partial: false }
            };
            total.bytes = total.bytes.saturating_add(s.bytes);
            total.files += s.files;
            total.done &= s.done;
            total.partial |= s.partial;
        }
        if missing {
            return n.sizes_coming.then_some(Shown::Pending);
        }
        (total.done || n.sizes_coming).then_some(Shown::Dir(total))
    }

    /// True if `id`'s folders are on show: it and every folder above it are open.
    fn open_on_screen(&self, id: NodeId) -> bool {
        let mut at = Some(id);
        while let Some(a) = at {
            if !self.nodes[a].expanded {
                return false;
            }
            at = self.nodes[a].parent;
        }
        true
    }

    /// Re-fetch the loaded folders in `ids` that are open on screen; the others are listed
    /// again when they open. `changed`: their contents changed (a transfer), so a finished size
    /// of a folder not listed now is only a lower bound.
    fn reload(&mut self, ids: Vec<NodeId>, changed: bool) -> Vec<LoadReq> {
        let mut reqs = Vec::new();
        for i in ids {
            if self.open_on_screen(i) {
                reqs.push(self.start_load(i, true));
                continue;
            }
            let n = &mut self.nodes[i];
            n.sizes_stale = true;
            if changed && let Some(s) = n.dir_size.as_mut().filter(|s| s.done) {
                s.partial = true;
            }
        }
        self.rebuild();
        reqs
    }

    /// Re-fetch every loaded folder whose path is `path` (its contents changed).
    pub fn refresh(&mut self, path: &str) -> Vec<LoadReq> {
        let ids: Vec<NodeId> = (0..self.nodes.len())
            .filter(|&i| {
                let n = &self.nodes[i];
                n.alive && n.is_dir && n.path == path && n.load != Load::NotLoaded
            })
            .collect();
        self.reload(ids, true)
    }

    /// Re-fetch every folder that has been listed (the refresh button).
    pub fn refresh_all(&mut self) -> Vec<LoadReq> {
        let ids: Vec<NodeId> = (0..self.nodes.len())
            .filter(|&i| {
                let n = &self.nodes[i];
                n.alive && n.is_dir && n.load != Load::NotLoaded
            })
            .collect();
        self.reload(ids, false)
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
        self.max_depth = 0;
        let mut stack: Vec<Row> =
            self.roots.iter().rev().map(|&id| Row { id, depth: 0, kind: RowKind::Node }).collect();
        while let Some(row) = stack.pop() {
            rows.push(row);
            if row.kind == RowKind::Message {
                continue;
            }
            self.max_depth = self.max_depth.max(row.depth);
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
    let width = ui.available_width();
    let date_w = date_width(width, model.max_depth);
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
                        RowKind::Node => {
                            let cols = (date_w, size_width(width, row.depth, date_w));
                            draw_node(ui, model, pal, id, row, rect, cols, &mut actions)
                        }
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

/// The least room a name keeps before the date and size columns give way.
const NAME_MIN: f32 = 72.0;
/// The size column: fits "≥ 1023.9 MB".
pub const SIZE_W: f32 = 68.0;
/// The date column.
pub const DATE_W: f32 = 118.0;

/// The room left for a name on a row at `depth` of a pane `width` wide.
fn name_room(width: f32, depth: u16, date: f32, size: f32) -> f32 {
    // See `draw_node`: margins, the indent, the chevron and the icon before the name.
    let before_name = 6.0 + (f32::from(depth) + 1.0) * INDENT + 2.0 + 22.0;
    width - 10.0 - date - size - 8.0 - before_name
}

/// The date column of a pane `width` wide whose deepest open row is at `deepest`: only in a
/// wide pane, and only while that row keeps [`NAME_MIN`] next to the date and the size.
pub fn date_width(width: f32, deepest: u16) -> f32 {
    if width > 420.0 && name_room(width, deepest, DATE_W, SIZE_W) >= NAME_MIN { DATE_W } else { 0.0 }
}

/// The size column of a row at `depth`: none where its name would get less than [`NAME_MIN`].
pub fn size_width(width: f32, depth: u16, date: f32) -> f32 {
    if name_room(width, depth, date, SIZE_W) >= NAME_MIN { SIZE_W } else { 0.0 }
}

/// Draw a size right-aligned at `right`: a growing folder total with a small spinner after it,
/// a folder size still to come as the spinner alone.
pub fn paint_size(ui: &Ui, painter: &egui::Painter, right: f32, cy: f32, shown: Shown, pal: &Palette) {
    let small = FontId::proportional(12.5);
    let spinner = |ui: &Ui| {
        let s = Rect::from_center_size(pos2(right - 6.0, cy), vec2(10.0, 10.0));
        egui::Spinner::new().size(10.0).color(pal.muted).paint_at(ui, s);
    };
    match shown {
        Shown::File(bytes) => {
            painter.text(pos2(right, cy), Align2::RIGHT_CENTER, fmt::size(bytes), small, pal.muted);
        }
        Shown::Dir(s) if s.done => {
            painter.text(pos2(right, cy), Align2::RIGHT_CENTER, fmt::dir_size(&s), small, pal.muted);
        }
        Shown::Dir(s) => {
            painter.text(pos2(right - 16.0, cy), Align2::RIGHT_CENTER, fmt::dir_size(&s), small, pal.muted);
            spinner(ui);
        }
        Shown::Pending => spinner(ui),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_node(
    ui: &mut Ui,
    model: &TreeModel,
    pal: &Palette,
    tree_id: Id,
    row: Row,
    rect: Rect,
    (date_w, size_w): (f32, f32),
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
    // See `columns`: the name keeps some room; the date, then the size column give way.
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
    let size_right = if date_w > 0.0 { right - date_w - 8.0 } else { right };
    let size_rect = Rect::from_min_max(pos2(size_right - size_w, rect.top()), pos2(size_right, rect.bottom()));
    let shown = model.shown_size(row.id).filter(|_| size_w > 0.0);
    if let Some(s) = shown {
        paint_size(ui, &painter, size_right, cy, s, pal);
    }
    if date_w > 0.0 && row.depth > 0 {
        painter.text(pos2(right, cy), Align2::RIGHT_CENTER, fmt::time(n.mtime_ns), small, pal.muted);
    }
    let over_size = resp.hover_pos().is_some_and(|p| size_rect.contains(p));
    if let (true, Some(Shown::Dir(s))) = (over_size, shown) {
        resp.clone().on_hover_text(fmt::dir_size_tip(&s));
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
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(100, 2, false))), "while listing again");
        m.apply_listing(root, again.generation, dir(vec![e("A", true), e("b", true)]), true);
        // The old total stays, shown as being counted again (not as final).
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(100, 2, false))));
        m.apply_size(root, again.generation, "A", sz(5, 1, false));
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(100, 2, false))), "no jump back to a small number");
        m.apply_size(root, again.generation, "A", sz(120, 3, true));
        assert_eq!(m.shown_size(a), Some(Shown::Dir(sz(120, 3, true))));
    }

    #[test]
    fn a_refresh_that_ends_early_leaves_old_sizes_marked_as_not_current() {
        let (mut m, root, g) = sized_share();
        let (a, b) = (child(&m, root, "A"), child(&m, root, "b"));
        m.apply_size(root, g, "A", sz(100, 2, true));
        m.apply_size(root, g, "b", sz(7, 1, true));
        m.sizes_end(root, g);
        let again = m.refresh("").pop().unwrap();
        m.apply_listing(root, again.generation, dir(vec![e("A", true), e("b", true)]), true);
        m.apply_size(root, again.generation, "b", sz(9, 1, true));
        // The walk broke off before A: its old total is only a lower bound now.
        m.sizes_end(root, again.generation);
        assert_eq!(m.shown_size(a), Some(Shown::Dir(DirSize { bytes: 100, files: 2, done: true, partial: true })));
        assert_eq!(m.shown_size(b), Some(Shown::Dir(sz(9, 1, true))));
        let total = m.shown_size(root);
        assert_eq!(total, Some(Shown::Dir(DirSize { bytes: 109, files: 3, done: true, partial: true })), "{total:?}");
    }

    /// share/ {backup/ {2026/ {..}, 목록.xlsx}}; backup and 2026 sized by the walks above them.
    fn backup_share() -> (TreeModel, NodeId, NodeId, NodeId) {
        let file = |name: &str, size| Entry { name: name.into(), is_dir: false, size, mtime_ns: 0 };
        let mut m = share();
        let root = m.roots()[0];
        let r = m.toggle(root).unwrap();
        m.apply_listing(root, r.generation, dir(vec![e("backup", true), file("readme.txt", 5)]), true);
        m.apply_size(root, r.generation, "backup", sz(1000, 5, true));
        m.sizes_end(root, r.generation);
        let backup = child(&m, root, "backup");
        let r = m.toggle(backup).unwrap();
        m.apply_listing(backup, r.generation, dir(vec![e("2026", true), file("목록.xlsx", 10)]), true);
        m.apply_size(backup, r.generation, "2026", sz(990, 4, true));
        m.sizes_end(backup, r.generation);
        let y2026 = child(&m, backup, "2026");
        let r = m.toggle(y2026).unwrap();
        let files = vec![file("a", 500), file("b", 290), file("c", 100), file("d", 100)];
        m.apply_listing(y2026, r.generation, dir(files), false);
        assert_eq!(m.shown_size(backup), Some(Shown::Dir(sz(1000, 5, true))), "the same totals all along");
        assert_eq!(m.shown_size(y2026), Some(Shown::Dir(sz(990, 4, true))));
        (m, root, backup, y2026)
    }

    #[test]
    fn a_folder_listed_again_in_full_updates_its_size_and_the_folders_above() {
        let file = |name: &str, size| Entry { name: name.into(), is_dir: false, size, mtime_ns: 0 };
        let (mut m, root, backup, y2026) = backup_share();
        // A 1000-byte file was pushed into backup/2026, which alone is listed again.
        let r = m.refresh("backup/2026").pop().unwrap();
        let files = vec![file("a", 500), file("b", 290), file("c", 100), file("d", 100), file("new", 1000)];
        m.apply_listing(y2026, r.generation, dir(files), false);
        assert_eq!(m.shown_size(y2026), Some(Shown::Dir(sz(1990, 5, true))));
        assert_eq!(m.shown_size(backup), Some(Shown::Dir(sz(2000, 6, true))));
        assert_eq!(m.shown_size(root), Some(Shown::Dir(sz(2005, 7, true))));
        // With a subfolder: known once its walk is done.
        let r = m.refresh("backup/2026").pop().unwrap();
        m.apply_listing(y2026, r.generation, dir(vec![e("사진", true), file("a", 10)]), true);
        m.apply_size(y2026, r.generation, "사진", sz(80, 2, false));
        assert_eq!(m.shown_size(backup), Some(Shown::Dir(sz(2000, 6, true))), "not before");
        m.apply_size(y2026, r.generation, "사진", DirSize { bytes: 90, files: 2, done: true, partial: true });
        m.sizes_end(y2026, r.generation);
        let partial = |bytes, files| Shown::Dir(DirSize { bytes, files, done: true, partial: true });
        assert_eq!(m.shown_size(y2026), Some(partial(100, 3)));
        assert_eq!(m.shown_size(backup), Some(partial(110, 4)), "a lower bound below makes one above");
        // Listed only in part: the total is not known.
        let r = m.refresh("backup/2026").pop().unwrap();
        m.apply_listing(y2026, r.generation, Ok(Dir { entries: vec![file("a", 5)], total: 9 }), false);
        assert_eq!(m.shown_size(y2026), Some(partial(100, 3)), "kept");
    }

    #[test]
    fn collapsing_stops_the_walks_below_and_opening_again_walks_again() {
        let (mut m, root, g) = sized_share();
        let a = child(&m, root, "A");
        m.apply_size(root, g, "A", sz(5, 1, false));
        let ra = m.toggle(a).unwrap();
        m.apply_listing(a, ra.generation, dir(vec![e("deep", true)]), true);
        assert!(m.take_stopped().is_empty());
        assert_eq!(m.toggle(root), None, "collapse");
        let mut stopped = m.take_stopped();
        stopped.sort();
        assert_eq!(stopped, [(root, g), (a, ra.generation)], "the walks of every hidden folder");
        assert_eq!(m.shown_size(a), None, "what the stopped walk had counted is not a size");
        let again = m.toggle(root).expect("its folders are walked again");
        assert!(!again.fresh, "a walk still going for another tree may be shared");
        let below: Vec<(NodeId, String)> = m.take_loads().into_iter().map(|q| (q.node, q.path)).collect();
        assert_eq!(below, [(a, "A".to_string())], "and the open folder below");
        assert!(m.take_loads().is_empty() && m.take_stopped().is_empty());
        // Finished walks have nothing to stop.
        m.apply_listing(root, again.generation, dir(vec![e("A", true)]), true);
        m.sizes_end(root, again.generation);
        assert_eq!(m.toggle(root), None);
        let stopped = m.take_stopped();
        assert!(stopped.iter().all(|&(n, _)| n != root), "{stopped:?}");
        // A folder collapsed while it is listed is walked again when it opens.
        let mut m = share();
        let root = m.roots()[0];
        let r = m.toggle(root).unwrap();
        m.toggle(root);
        assert_eq!(m.take_stopped(), [(root, r.generation)]);
        m.apply_listing(root, r.generation, dir(vec![e("A", true)]), false);
        assert!(m.toggle(root).is_some());
    }

    #[test]
    fn the_name_keeps_room_before_the_size_column() {
        // The date shows in wide panes while every open row keeps room for its name.
        assert_eq!(date_width(500.0, 2), DATE_W);
        assert_eq!(date_width(500.0, 10), 0.0);
        assert_eq!(date_width(400.0, 0), 0.0, "narrow panes have no date");
        // The size is decided row by row: deep rows give it up, shallow ones keep it.
        assert_eq!(size_width(500.0, 14, 0.0), SIZE_W);
        assert_eq!(size_width(500.0, 17, 0.0), 0.0);
        assert_eq!(size_width(320.0, 1, 0.0), SIZE_W);
        // The explorer's folder pane (about 250 px): sizes on the first three levels.
        assert_eq!(size_width(250.0, 0, 0.0), SIZE_W);
        assert_eq!(size_width(250.0, 2, 0.0), SIZE_W);
        assert_eq!(size_width(250.0, 3, 0.0), 0.0);
    }

    #[test]
    fn roots_add_up_their_children() {
        let (mut m, root, g) = sized_share();
        assert_eq!(m.shown_size(root), Some(Shown::Pending), "no figure for any folder yet");
        m.apply_size(root, g, "A", sz(1000, 4, true));
        assert_eq!(m.shown_size(root), Some(Shown::Pending), "b has no figure yet");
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
