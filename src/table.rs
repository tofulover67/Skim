//! The file list. Draws only the rows on screen, and keeps its scroll position as a row number
//! rather than a pixel offset, so it stays exact and equally fast at ten rows or ten million.

use crate::index::*;
use crate::treemap::Kind;
use crate::win;
use eframe::egui::*;
use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::HashSet;

#[derive(Clone, Debug)]
pub struct Row {
    pub name: Box<str>,
    /// Row in the index, or `NONE` if the scan has not seen this item.
    pub node: u32,
    pub flags: u8,
    /// False for folders whose total is not known yet.
    pub sized: bool,
    pub files: u32,
    pub mtime: u32,
    pub logical: u64,
    pub alloc: u64,
}

impl Row {
    pub fn from_index(ix: &Index, i: u32) -> Row {
        Row {
            name: ix.name(i).into(),
            node: i,
            flags: ix.flags(i),
            sized: true,
            files: ix.files(i),
            mtime: ix.mtime(i),
            logical: ix.logical(i),
            alloc: ix.alloc(i),
        }
    }
    pub fn is_dir(&self) -> bool {
        self.flags & DIR != 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Col {
    Name,
    Folder,
    Alloc,
    Share,
    Logical,
    Files,
    Modified,
}

impl Col {
    fn title(self) -> &'static str {
        match self {
            Col::Name => "Name",
            Col::Folder => "Folder",
            Col::Alloc => "Size on disk",
            Col::Share => "Share",
            Col::Logical => "Size",
            Col::Files => "Files",
            Col::Modified => "Modified",
        }
    }
    /// 0 means "share what is left".
    fn width(self) -> f32 {
        match self {
            Col::Name | Col::Folder => 0.0,
            Col::Alloc => 100.0,
            Col::Share => 130.0,
            Col::Logical => 90.0,
            Col::Files => 80.0,
            Col::Modified => 130.0,
        }
    }
    fn right_aligned(self) -> bool {
        matches!(self, Col::Alloc | Col::Logical | Col::Files)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sort {
    pub by: Col,
    pub descending: bool,
}

pub fn sort_rows(rows: &mut [Row], sort: Sort) {
    // Folders still waiting for a size sort as the biggest, as they may well be.
    let size = |r: &Row, v: u64| if r.sized { v } else { u64::MAX };
    rows.par_sort_by(|a, b| {
        let o = match sort.by {
            Col::Alloc | Col::Share => size(a, a.alloc).cmp(&size(b, b.alloc)),
            Col::Logical => size(a, a.logical).cmp(&size(b, b.logical)),
            Col::Files => a.files.cmp(&b.files),
            Col::Modified => a.mtime.cmp(&b.mtime),
            Col::Name | Col::Folder => {
                let names = natural(&a.name, &b.name);
                return b.is_dir().cmp(&a.is_dir()).then(if sort.descending { names.reverse() } else { names });
            }
        };
        (if sort.descending { o.reverse() } else { o }).then_with(|| natural(&a.name, &b.name))
    });
}

/// Case-insensitive, with digit runs compared as numbers: "file2" before "file10".
fn natural(a: &str, b: &str) -> Ordering {
    /// Start (past leading zeros) and end of the number at `p`.
    fn number(s: &[u8], mut p: usize) -> (usize, usize) {
        while p < s.len() && s[p] == b'0' {
            p += 1;
        }
        let start = p;
        while p < s.len() && s[p].is_ascii_digit() {
            p += 1;
        }
        (start, p)
    }
    let (x, y) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < x.len() && j < y.len() {
        let o;
        if x[i].is_ascii_digit() && y[j].is_ascii_digit() {
            let ((s1, e1), (s2, e2)) = (number(x, i), number(y, j));
            o = (e1 - s1).cmp(&(e2 - s2)).then_with(|| x[s1..e1].cmp(&y[s2..e2]));
            (i, j) = (e1, e2);
        } else {
            o = x[i].to_ascii_lowercase().cmp(&y[j].to_ascii_lowercase());
            (i, j) = (i + 1, j + 1);
        }
        if o.is_ne() {
            return o;
        }
    }
    (x.len() - i).cmp(&(y.len() - j)).then_with(|| a.cmp(b))
}

pub enum Action {
    Open(usize),
    Sort(Sort),
}

/// What to draw: the rows, plus the context some columns need.
pub struct Content<'a> {
    pub rows: &'a [Row],
    pub cols: &'a [Col],
    pub sort: Sort,
    /// What the "Share" column is a share of.
    pub total: u64,
    pub folder_of: &'a dyn Fn(&Row) -> String,
}

#[derive(Default)]
pub struct Table {
    /// First visible row, with a fraction.
    top: f64,
    pub selected: HashSet<usize>,
    anchor: usize,
    cursor: Option<usize>,
    typed: String,
    typed_at: f64,
    /// Where on the scroll bar thumb it was grabbed.
    grab: Option<f32>,
}

const ROW: f32 = 24.0;
const HEAD: f32 = 26.0;
const BAR: f32 = 12.0;
const PAD: f32 = 8.0;

impl Table {
    pub fn reset(&mut self) {
        *self = Table::default();
    }

    /// Re-selects rows after the list was rebuilt or re-ordered.
    pub fn select_named(&mut self, rows: &[Row], names: &HashSet<Box<str>>, reveal: bool) {
        self.selected.clear();
        self.cursor = None;
        if names.is_empty() {
            return;
        }
        self.selected.extend((0..rows.len()).filter(|&i| names.contains(&rows[i].name)));
        self.cursor = self.selected.iter().min().copied();
        self.anchor = self.cursor.unwrap_or(0);
        if let (true, Some(c)) = (reveal, self.cursor) {
            self.top = c.saturating_sub(5) as f64;
        }
    }

    pub fn selected_names(&self, rows: &[Row]) -> HashSet<Box<str>> {
        self.selected.iter().filter_map(|&i| rows.get(i)).map(|r| r.name.clone()).collect()
    }

    /// Draws the list into all remaining space. `keys` says whether it has the keyboard.
    pub fn show(&mut self, ui: &mut Ui, c: &Content, keys: bool) -> (Response, Vec<Action>) {
        let mut actions = Vec::new();
        let rows = c.rows;
        let area = ui.available_rect_before_wrap();
        let response = ui.allocate_rect(area, Sense::click());
        let head = Rect::from_min_size(area.min, vec2(area.width(), HEAD));
        let body = Rect::from_min_max(pos2(area.min.x, head.max.y), pos2(area.max.x - BAR, area.max.y));
        let xs = column_edges(c.cols, body);

        header(ui, head, c, &xs, &mut actions);

        let visible = (body.height() / ROW) as f64;
        let max_top = (rows.len() as f64 - visible).max(0.0);
        if response.contains_pointer() {
            self.top -= ui.input(|i| i.smooth_scroll_delta().y) as f64 / ROW as f64;
        }
        if keys && !rows.is_empty() {
            self.keyboard(ui, rows, visible, &mut actions);
        }
        self.scroll_bar(ui, area, body, visible, max_top, rows.len());
        self.top = self.top.clamp(0.0, max_top);

        let row_at = |p: Pos2| {
            let i = self.top + ((p.y - body.min.y) / ROW) as f64;
            (body.contains(p) && i < rows.len() as f64).then_some(i as usize)
        };
        let hovered = response.hover_pos().and_then(row_at);
        let pointer = response.interact_pointer_pos();
        let clicked = pointer.and_then(row_at);
        if response.secondary_clicked() {
            match clicked {
                Some(i) if !self.selected.contains(&i) => self.pick(i, Modifiers::NONE),
                Some(_) => {}
                None => self.selected.clear(),
            }
        } else if response.clicked() {
            match clicked {
                Some(i) => self.pick(i, ui.input(|i| i.modifiers)),
                None if pointer.is_some_and(|p| body.contains(p)) => self.selected.clear(),
                None => {}
            }
        }
        if let (true, Some(i)) = (response.double_clicked(), clicked) {
            actions.push(Action::Open(i));
        }

        let painter = ui.painter_at(body);
        let v = ui.visuals();
        let first = self.top as usize;
        let last = (first + visible as usize + 2).min(rows.len());
        for (i, row) in rows.iter().enumerate().take(last).skip(first) {
            let y = body.min.y + ((i as f64 - self.top) * ROW as f64) as f32;
            let line = Rect::from_min_size(pos2(body.min.x, y), vec2(body.width(), ROW)).shrink2(vec2(2.0, 1.0));
            if self.selected.contains(&i) {
                painter.rect_filled(line, 4.0, v.selection.bg_fill.gamma_multiply(0.45));
            } else if hovered == Some(i) {
                painter.rect_filled(line, 4.0, v.widgets.hovered.weak_bg_fill.gamma_multiply(0.5));
            }
            for (col, w) in c.cols.iter().zip(xs.windows(2)) {
                let cell = Rect::from_min_max(pos2(w[0] + PAD, y), pos2(w[1] - PAD, y + ROW));
                draw_cell(&painter, v, cell, *col, row, c);
            }
        }
        (response, actions)
    }

    fn pick(&mut self, i: usize, mods: Modifiers) {
        if mods.shift {
            if !mods.command {
                self.selected.clear();
            }
            self.selected.extend(self.anchor.min(i)..=self.anchor.max(i));
        } else if mods.command {
            if !self.selected.remove(&i) {
                self.selected.insert(i);
            }
            self.anchor = i;
        } else {
            self.selected.clear();
            self.selected.insert(i);
            self.anchor = i;
        }
        self.cursor = Some(i);
    }

    fn keyboard(&mut self, ui: &Ui, rows: &[Row], visible: f64, actions: &mut Vec<Action>) {
        let end = rows.len() - 1;
        let here = self.cursor.map(|c| c.min(end));
        let page = (visible as usize).max(1);
        ui.input(|i| {
            let m = i.modifiers;
            let to = if m.alt {
                None
            } else if i.key_pressed(Key::ArrowDown) {
                Some(here.map_or(0, |c| (c + 1).min(end)))
            } else if i.key_pressed(Key::ArrowUp) {
                Some(here.map_or(0, |c| c.saturating_sub(1)))
            } else if i.key_pressed(Key::PageDown) {
                Some((here.unwrap_or(0) + page).min(end))
            } else if i.key_pressed(Key::PageUp) {
                Some(here.unwrap_or(0).saturating_sub(page))
            } else if i.key_pressed(Key::Home) {
                Some(0)
            } else if i.key_pressed(Key::End) {
                Some(end)
            } else {
                None
            };
            if let Some(to) = to {
                self.pick(to, if m.shift { Modifiers::SHIFT } else { Modifiers::NONE });
                self.reveal(to, visible);
            }
            if m.command && i.key_pressed(Key::A) {
                self.selected = (0..rows.len()).collect();
            }
            if let (true, Some(c)) = (i.key_pressed(Key::Enter) && !m.alt, here) {
                actions.push(Action::Open(c));
            }
            // Type a few letters to jump to a name, as in File Explorer.
            let typed = i.events.iter().filter_map(|e| match e {
                Event::Text(t) if !m.command && !m.alt => Some(t.to_lowercase()),
                _ => None,
            });
            for t in typed {
                if i.time - self.typed_at > 1.0 {
                    self.typed.clear();
                }
                self.typed_at = i.time;
                self.typed += &t;
                let start = here.map_or(0, |c| c + usize::from(self.typed.chars().count() == 1)).min(rows.len());
                let hit = (start..rows.len())
                    .chain(0..start)
                    .find(|&i| rows[i].name.to_lowercase().starts_with(&self.typed));
                if let Some(hit) = hit {
                    self.pick(hit, Modifiers::NONE);
                    self.reveal(hit, visible);
                }
            }
        });
    }

    fn reveal(&mut self, i: usize, visible: f64) {
        let i = i as f64;
        self.top = self.top.min(i).max(i + 1.0 - visible);
    }

    fn scroll_bar(&mut self, ui: &mut Ui, area: Rect, body: Rect, visible: f64, max_top: f64, n: usize) {
        if max_top <= 0.0 {
            return;
        }
        let track = Rect::from_min_max(pos2(body.max.x, body.min.y), area.max);
        let len = (track.height() * (visible / n as f64) as f32).max(28.0);
        let room = (track.height() - len).max(1.0);
        let thumb_y = |top: f64| track.min.y + room * (top.clamp(0.0, max_top) / max_top) as f32;
        let r = ui.interact(track, ui.scope_id().with("scroll"), Sense::click_and_drag());
        if let Some(p) = r.interact_pointer_pos() {
            let offset = p.y - thumb_y(self.top);
            let grab = *self.grab.get_or_insert(if (0.0..len).contains(&offset) { offset } else { len / 2.0 });
            self.top = ((p.y - grab - track.min.y) / room) as f64 * max_top;
        } else {
            self.grab = None;
        }
        let thumb = Rect::from_min_size(pos2(track.min.x, thumb_y(self.top)), vec2(BAR, len)).shrink2(vec2(3.0, 2.0));
        let strong = r.hovered() || self.grab.is_some();
        let color = ui.visuals().weak_text_color().gamma_multiply(if strong { 0.9 } else { 0.5 });
        ui.painter().rect_filled(thumb, 3.0, color);
    }
}

fn header(ui: &mut Ui, head: Rect, c: &Content, xs: &[f32], actions: &mut Vec<Action>) {
    let v = ui.visuals().clone();
    ui.painter().rect_filled(head, 0.0, v.faint_bg_color);
    ui.painter().hline(head.x_range(), head.max.y, v.widgets.noninteractive.bg_stroke);
    for (col, w) in c.cols.iter().zip(xs.windows(2)) {
        let cell = Rect::from_min_max(pos2(w[0], head.min.y), pos2(w[1].min(head.max.x), head.max.y));
        let r = ui.interact(cell, ui.scope_id().with(("head", col.title())), Sense::click());
        let active = c.sort.by == *col;
        let color = if active || r.hovered() { v.strong_text_color() } else { v.weak_text_color() };
        let inner = cell.shrink2(vec2(PAD, 0.0));
        let p = ui.painter_at(cell);
        let right = col.right_aligned();
        let (pos, align) =
            if right { (inner.right_center(), Align2::RIGHT_CENTER) } else { (inner.left_center(), Align2::LEFT_CENTER) };
        let text = p.text(pos, align, col.title(), FontId::proportional(12.5), color);
        if active {
            let x = if right { text.min.x - 9.0 } else { text.max.x + 9.0 };
            let (y, d) = (cell.center().y, if c.sort.descending { 2.5 } else { -2.5 });
            let points = vec![pos2(x - 4.0, y - d), pos2(x + 4.0, y - d), pos2(x, y + d)];
            p.add(Shape::convex_polygon(points, color, Stroke::NONE));
        }
        if r.clicked() && *col != Col::Folder {
            let by = if *col == Col::Share { Col::Alloc } else { *col };
            let descending = if c.sort.by == by { !c.sort.descending } else { by != Col::Name };
            actions.push(Action::Sort(Sort { by, descending }));
        }
    }
}

fn column_edges(cols: &[Col], body: Rect) -> Vec<f32> {
    let fixed: f32 = cols.iter().map(|c| c.width()).sum();
    let flexible = cols.iter().filter(|c| c.width() == 0.0).count().max(1) as f32;
    // On a narrow window the name matters most, so it keeps a minimum and the rest slides off.
    let share = ((body.width() - fixed) / flexible).max(180.0);
    let mut x = body.min.x;
    let mut xs = vec![x];
    for c in cols {
        x += if c.width() == 0.0 { share } else { c.width() };
        xs.push(x);
    }
    xs
}

fn draw_cell(p: &Painter, v: &Visuals, cell: Rect, col: Col, r: &Row, c: &Content) {
    let (text, weak) = (v.text_color(), v.weak_text_color());
    let right = |s: String, color| _ = p.text(cell.right_center(), Align2::RIGHT_CENTER, s, FontId::proportional(13.0), color);
    match col {
        Col::Name => {
            let fade = if r.flags & (HIDDEN | SYSTEM) != 0 { 0.6 } else { 1.0 };
            icon(p, Rect::from_center_size(pos2(cell.min.x + 8.0, cell.center().y), vec2(16.0, 14.0)), r, v, fade);
            elided(p, &r.name, cell.with_min_x(cell.min.x + 24.0), 13.5, text.gamma_multiply(fade));
        }
        Col::Folder => folder_text(p, &(c.folder_of)(r), cell, weak),
        Col::Alloc if !r.sized => right("…".into(), weak),
        Col::Alloc => right(size_text(r.alloc), text),
        Col::Logical if r.sized => right(size_text(r.logical), weak),
        Col::Share if r.sized && c.total > 0 => {
            let part = (r.alloc as f64 / c.total as f64).min(1.0) as f32;
            let track = Rect::from_min_size(pos2(cell.min.x, cell.center().y - 4.0), vec2(cell.width() - 42.0, 8.0));
            p.rect_filled(track, 2.0, v.faint_bg_color);
            if part > 0.0 {
                let bar = Rect::from_min_size(track.min, vec2((track.width() * part).max(1.0), 8.0));
                p.rect_filled(bar, 2.0, Kind::Media.color(v.dark_mode));
            }
            right(if part > 0.0 && part < 0.001 { "<0.1%".into() } else { format!("{:.1}%", part * 100.0) }, weak);
        }
        Col::Files if r.is_dir() && r.sized => right(count_text(r.files as u64), weak),
        Col::Modified if r.mtime > 0 => {
            p.text(cell.left_center(), Align2::LEFT_CENTER, win::local_time(r.mtime), FontId::proportional(13.0), weak);
        }
        _ => {}
    }
}

/// One line of text, vertically centered and cut with an ellipsis to fit the cell.
pub fn elided(p: &Painter, s: &str, cell: Rect, size: f32, color: Color32) {
    // Laying text out costs its full length, so never hand over an absurdly long name.
    let cut = s.char_indices().nth(400).map_or(s.len(), |c| c.0);
    let mut job = text::LayoutJob::simple_singleline(s[..cut].to_owned(), FontId::proportional(size), color);
    job.wrap = text::TextWrapping::truncate_at_width(cell.width().max(0.0));
    let g = p.layout_job(job);
    p.galley(pos2(cell.min.x, cell.center().y - g.size().y / 2.0), g, color);
}

/// A path that keeps its innermost folders when it has to be cut, as those tell rows apart.
fn folder_text(p: &Painter, path: &str, cell: Rect, color: Color32) {
    let fits = |s: &str| p.layout_no_wrap(s.to_owned(), FontId::proportional(13.0), color).size().x <= cell.width();
    let mut shown = path.to_owned();
    let mut rest = path;
    while !fits(&shown) && let Some((_, inner)) = rest.split_once('\\') {
        rest = inner;
        shown = format!("…\\{rest}");
    }
    elided(p, &shown, cell, 13.0, color);
}

fn icon(p: &Painter, r: Rect, row: &Row, v: &Visuals, fade: f32) {
    if row.is_dir() {
        let c = Color32::from_rgb(0xE8, 0xB0, 0x3A).gamma_multiply(fade);
        p.rect_filled(Rect::from_min_size(r.min, vec2(7.0, 5.0)), 1.5, c.gamma_multiply(0.8));
        p.rect_filled(Rect::from_min_max(r.min + vec2(0.0, 2.0), r.max), 2.0, c);
    } else {
        let page = Rect::from_center_size(r.center(), vec2(11.0, 14.0));
        let c = match Kind::of_ext(extension(&row.name)) {
            Kind::Other => v.weak_text_color(),
            k => k.color(v.dark_mode),
        };
        p.rect_filled(page, 2.0, c.gamma_multiply(0.22 * fade));
        p.rect_stroke(page, 2.0, Stroke::new(1.0, c.gamma_multiply(fade)), StrokeKind::Inside);
    }
    if row.flags & LINK != 0 {
        p.circle(r.left_bottom() + vec2(3.0, -2.0), 3.5, v.panel_fill, Stroke::new(1.5, v.text_color()));
    }
}

pub fn size_text(b: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if b < 1024 {
        return format!("{b} B");
    }
    let (mut v, mut u) = (b as f64 / 1024.0, 0);
    // Step up early, so nothing rounds to "1000 KB" or more.
    while v >= 999.5 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    let digits = if v < 9.995 { 2 } else if v < 99.95 { 1 } else { 0 };
    format!("{v:.digits$} {}", UNITS[u])
}

pub fn count_text(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: &str, flags: u8, sized: bool, alloc: u64) -> Row {
        Row { name: n.into(), node: 0, flags, sized, files: 0, mtime: 0, logical: alloc, alloc }
    }

    #[test]
    fn natural_order() {
        let mut v = ["file10", "File2", "file1", "a", "file02b", "file"];
        v.sort_by(|a, b| natural(a, b));
        assert_eq!(v, ["a", "file", "file1", "File2", "file02b", "file10"]);
    }

    #[test]
    fn numbers() {
        assert_eq!(size_text(0), "0 B");
        assert_eq!(size_text(1024), "1.00 KB");
        assert_eq!(size_text(1023 * 1024), "1.00 MB");
        assert_eq!(size_text(734 << 30), "734 GB");
        assert_eq!(count_text(1579533), "1,579,533");
        assert_eq!(count_text(999), "999");
    }

    #[test]
    fn unsized_folders_sort_first() {
        let mut v = vec![row("a", 0, true, 5), row("b", DIR, false, 0), row("c", 0, true, 9)];
        sort_rows(&mut v, Sort { by: Col::Alloc, descending: true });
        assert_eq!(v.iter().map(|r| &*r.name).collect::<Vec<_>>(), ["b", "c", "a"]);
    }

    #[test]
    fn selection_survives_a_reload() {
        let (old, new) = ([row("a", 0, true, 0), row("b", 0, true, 0)], [row("b", 0, true, 0), row("c", 0, true, 0)]);
        let mut t = Table::default();
        t.select_named(&old, &HashSet::from(["b".into()]), false);
        t.select_named(&new, &t.selected_names(&old), true);
        assert_eq!(t.selected, HashSet::from([0]));
    }
}
