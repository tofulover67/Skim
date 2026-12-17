//! Everything that is drawn, apart from the file list itself.

use crate::app::*;
use crate::index::*;
use crate::ops::{self, Op};
use crate::table::*;
use crate::treemap::{self, Kind};
use crate::win;
use eframe::egui::{self, *};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.receive();
        self.shortcuts(ui);
        self.check_fonts();
        let bar = Frame::new().fill(ui.visuals().panel_fill).inner_margin(Margin::symmetric(8, 6));
        Panel::top("toolbar").frame(bar).show(ui, |ui| self.toolbar(ui));
        Panel::bottom("status").frame(bar).exact_size(36.0).show(ui, |ui| self.status_bar(ui));
        Panel::left("places").frame(bar).default_size(200.0).size_range(150.0..=340.0).show(ui, |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.sidebar(ui));
        });
        CentralPanel::default().frame(bar).show(ui, |ui| {
            self.tabs(ui);
            ui.add_space(4.0);
            match self.view {
                View::Map if !self.searching() => self.map_view(ui),
                View::Types if !self.searching() => self.types_view(ui),
                _ => self.list_view(ui),
            }
        });
        self.name_dialog(&ui.ctx().clone());
        #[cfg(debug_assertions)]
        shot::step(self);
    }
}

impl App {
    fn shortcuts(&mut self, ui: &Ui) {
        let typing = ui.ctx().memory(|m| m.focused().is_some());
        let key = |k: Key| ui.input(|i| i.modifiers.is_none() && i.key_pressed(k));
        let ctrl = |k: Key| ui.input(|i| i.modifiers.command_only() && i.key_pressed(k));
        let alt = |k: Key| ui.input(|i| i.modifiers.alt && i.key_pressed(k));
        let mouse = |b: PointerButton| ui.input(|i| i.pointer.button_pressed(b));
        // egui reports no paste event when the clipboard holds files, so watch the keys directly.
        let held = ui.input(|i| i.focused && i.modifiers.command_only()) && win::key_down('V');
        let paste = held && !self.paste_held;
        self.paste_held = held;
        if self.dialog.is_some() {
            return;
        }
        if ctrl(Key::L) || alt(Key::D) {
            self.address = Some(self.cwd.clone());
        }
        if ctrl(Key::F) || key(Key::F3) {
            ui.ctx().memory_mut(|m| m.request_focus(Id::unique("search")));
        }
        if alt(Key::ArrowLeft) || mouse(PointerButton::Extra1) {
            self.step(-1);
        }
        if alt(Key::ArrowRight) || mouse(PointerButton::Extra2) {
            self.step(1);
        }
        if alt(Key::ArrowUp) {
            self.up();
        }
        if key(Key::F5) {
            self.reload();
            self.refresh_drives();
        }
        if typing {
            return;
        }
        if paste && self.in_folder() {
            self.paste();
        }
        if key(Key::Backspace) {
            self.up();
        }
        if key(Key::Delete) {
            self.recycle();
        }
        if key(Key::F2) {
            self.rename_selected();
        }
        let (copy, cut) = ui.input(|i| (i.events.contains(&Event::Copy), i.events.contains(&Event::Cut)));
        if copy || cut {
            self.copy(cut);
        }
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if arrow(ui, self.can_step(-1), vec2(-1.0, 0.0), "Back (Alt+Left)") {
                self.step(-1);
            }
            if arrow(ui, self.can_step(1), vec2(1.0, 0.0), "Forward (Alt+Right)") {
                self.step(1);
            }
            if arrow(ui, parent_of(&self.cwd).is_some(), vec2(0.0, -1.0), "Up (Backspace)") {
                self.up();
            }
            let search_w = (ui.available_width() * 0.3).clamp(150.0, 300.0);
            let bar_w = ui.available_width() - search_w - 10.0;
            self.address_bar(ui, bar_w);
            let hint = format!("Search {}", file_name(&self.cwd));
            let edit = TextEdit::singleline(&mut self.query).id(Id::unique("search")).hint_text(hint).align(Align2::LEFT_CENTER);
            let r = ui
                .add_sized([search_w, 28.0], edit)
                .on_hover_text("Words must all match.\nAlso: *.iso   ext:mp4,mkv   >1gb   <10kb");
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                self.query.clear();
                self.search();
            } else if r.changed() {
                self.search();
            }
        });
    }

    fn address_bar(&mut self, ui: &mut Ui, width: f32) {
        let id = Id::unique("address");
        if let Some(text) = &mut self.address {
            let r = ui.add_sized([width, 28.0], TextEdit::singleline(text).id(id).align(Align2::LEFT_CENTER));
            if r.lost_focus() {
                let typed = std::mem::take(text);
                self.address = None;
                if ui.input(|i| i.key_pressed(Key::Enter)) {
                    self.go(&typed);
                }
            } else if !r.has_focus() {
                r.request_focus();
                select_text(ui.ctx(), id, text.chars().count());
            }
            return;
        }
        let (rect, back) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
        let back = back.on_hover_text("Click to type a path (Ctrl+L)");
        let v = ui.visuals().clone();
        ui.painter().rect_filled(rect, 4.0, v.text_edit_bg_color());
        let mut crumbs: Vec<String> = std::iter::successors(Some(self.cwd.clone()), |p| parent_of(p)).collect();
        crumbs.reverse();
        let font = FontId::proportional(13.5);
        let galleys: Vec<_> = crumbs
            .iter()
            .map(|c| {
                let name = if parent_of(c).is_none() { c.trim_end_matches('\\') } else { file_name(c) };
                ui.painter().layout_no_wrap(name.to_owned(), font.clone(), v.text_color())
            })
            .collect();
        // Too deep to fit: drop the outermost folders, as the innermost matter most.
        let mut skip = 0;
        while skip + 1 < galleys.len() && galleys[skip..].iter().map(|g| g.size().x + 24.0).sum::<f32>() > width - 40.0 {
            skip += 1;
        }
        let painter = ui.painter_at(rect);
        let mut x = rect.min.x + 6.0;
        let mut target = None;
        for (c, g) in crumbs.iter().zip(galleys).skip(skip) {
            let cell = Rect::from_min_size(pos2(x, rect.min.y + 3.0), vec2(g.size().x + 10.0, 22.0));
            let r = ui.interact(cell.intersect(rect), id.with(c), Sense::click());
            if r.hovered() {
                painter.rect_filled(cell, 3.0, v.widgets.hovered.weak_bg_fill);
            }
            painter.galley(pos2(x + 5.0, cell.center().y - g.size().y / 2.0), g, v.text_color());
            if r.clicked() {
                target = Some(c.clone());
            }
            x = cell.max.x + 14.0;
            if *c != self.cwd {
                let (mid, s) = (pos2(x - 7.0, cell.center().y), 3.5);
                let points = vec![mid + vec2(-1.75, -s), mid + vec2(1.75, 0.0), mid + vec2(-1.75, s)];
                painter.line(points, Stroke::new(1.5, v.weak_text_color()));
            }
        }
        if let Some(t) = target {
            self.go(&t);
        } else if back.clicked() {
            self.address = Some(self.cwd.clone());
        }
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        let mut target = None;
        ui.add_space(4.0);
        ui.weak("Drives");
        for d in &self.drives {
            let (rect, r) = side_item(ui, 48.0, self.letter() == Some(d.letter));
            let v = ui.visuals();
            let p = ui.painter_at(rect);
            let inner = rect.shrink2(vec2(8.0, 5.0));
            let name = if d.label.is_empty() { "Local Disk" } else { &d.label };
            let line = Rect::from_min_size(inner.min, vec2(inner.width(), 16.0));
            elided(&p, &format!("{}:  {name}", d.letter), line, 13.5, v.text_color());
            let used = d.total.saturating_sub(d.free) as f32 / d.total.max(1) as f32;
            let track = Rect::from_min_size(inner.min + vec2(0.0, 20.0), vec2(inner.width(), 4.0));
            p.rect_filled(track, 2.0, v.weak_text_color().gamma_multiply(0.3));
            let fill = Rect::from_min_size(track.min, vec2(track.width() * used, 4.0));
            p.rect_filled(fill, 2.0, Kind::Media.color(v.dark_mode));
            let line = Rect::from_min_max(pos2(inner.min.x, inner.max.y - 12.0), inner.max);
            elided(&p, &format!("{} free of {}", size_text(d.free), size_text(d.total)), line, 11.0, v.weak_text_color());
            if r.clicked() {
                target = Some(format!("{}:\\", d.letter));
            }
        }
        ui.add_space(10.0);
        ui.weak("Places");
        for (name, path) in &self.places {
            let (rect, r) = side_item(ui, 26.0, self.cwd.eq_ignore_ascii_case(path));
            let at = rect.left_center() + vec2(8.0, 0.0);
            ui.painter().text(at, Align2::LEFT_CENTER, name, FontId::proportional(13.5), ui.visuals().text_color());
            if r.on_hover_text(path).clicked() {
                target = Some(path.clone());
            }
        }
        if let Some(t) = target {
            self.go(&t);
        }
    }

    fn tabs(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let searching = self.searching();
            for (v, name) in [
                (View::Files, "Files"),
                (View::Map, "Size map"),
                (View::Largest, "Largest files"),
                (View::Types, "File types"),
            ] {
                if ui.selectable_label(self.view == v && !searching, name).clicked() {
                    self.set_view(v);
                }
            }
            if searching {
                _ = ui.selectable_label(true, "Search results");
            }
            if let Some((ix, n)) = self.located() {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.weak(format!("{} on disk in {} files", size_text(ix.alloc(n)), count_text(ix.files(n) as u64)));
                });
            }
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        if self.notice.as_ref().is_some_and(|n| n.1.elapsed().as_secs() >= 8) {
            self.notice = None;
        }
        ui.horizontal_centered(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.scan_status(ui);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let text = match &self.notice {
                        Some((n, _)) => {
                            ui.ctx().request_repaint_after(Duration::from_secs(1));
                            n.clone()
                        }
                        None => self.summary(),
                    };
                    ui.add(Label::new(text).truncate());
                });
            });
        });
    }

    fn summary(&self) -> String {
        let searching = self.searching();
        if self.view == View::Map && !searching {
            return "Click a tile to open its folder. Right-click to go up.".into();
        }
        if self.view == View::Types && !searching {
            return format!("{} file types", count_text(self.types.len() as u64));
        }
        let rows = &self.list.rows;
        let selected = || self.table.selected.iter().filter_map(|&i| rows.get(i));
        let n = selected().count();
        if n > 0 {
            let size = size_text(selected().map(|r| r.alloc).sum());
            return format!("{} selected{}", items(n), if selected().all(|r| r.sized) { format!(", {size}") } else { String::new() });
        }
        if searching && self.list.found > 0 {
            let found = format!("{} found in {:.1} ms", items(self.list.found), self.list.millis);
            return if self.list.found > rows.len() {
                format!("{found}, showing the largest {}", count_text(rows.len() as u64))
            } else {
                found
            };
        }
        items(rows.len())
    }

    /// Right-hand side of the status bar (laid out from the right).
    fn scan_status(&mut self, ui: &mut Ui) {
        let Some(letter) = self.letter() else { return };
        let ntfs = self.drives.iter().any(|d| d.letter == letter && d.fs == "NTFS" && !d.network);
        let state = self.states.entry(letter).or_default();
        if let Some(s) = &state.scan {
            ui.ctx().request_repaint_after(Duration::from_millis(60));
            let elevated = win::is_elevated();
            if (!s.fast || elevated) && ui.button("Stop").clicked() {
                s.cancel.store(true, Relaxed);
            }
            let (done, total) = (s.progress.done.load(Relaxed), s.progress.total.load(Relaxed));
            if total > 0 {
                ui.add(ProgressBar::new(done as f32 / total as f32).desired_width(120.0).desired_height(8.0));
            } else {
                ui.spinner();
            }
            if s.fast && total == 0 && !elevated {
                ui.label("Waiting for administrator approval…");
            } else {
                ui.label(format!("Scanning {letter}:  {} items", count_text(s.progress.items.load(Relaxed))));
            }
            return;
        }
        let mut start = None;
        if ntfs {
            let r = ui.button("Fast scan").on_hover_text(
                "Reads the drive's file table directly, which also covers folders you cannot normally see into.\n\
                 Windows asks for administrator approval once, for a read-only helper. Skim itself stays unprivileged.",
            );
            if r.clicked() {
                start = Some(true);
            }
        }
        let name = if state.index.is_some() { "Rescan" } else { "Scan" };
        if ui.button(name).on_hover_text("Reads folder by folder. Needs no administrator rights.").clicked() {
            start = Some(false);
        }
        if let Some(e) = &state.error {
            ui.weak(format!("{letter}:  {e}"));
        } else if let Some(ix) = &state.index {
            let s = ix.stats;
            let text = format!("{} files scanned in {:.1} s", count_text(s.files), s.millis as f64 / 1e3);
            let r = ui.weak(if s.unreadable > 0 { format!("{text}, {} folders off limits", count_text(s.unreadable)) } else { text });
            r.on_hover_text(if s.from_mft == 1 { "Read from the drive's file table" } else { "Read folder by folder" });
        }
        if let Some(fast) = start {
            self.start_scan(letter, fast);
        }
    }

    fn needs_scan(&self) -> &'static str {
        if self.scanning() { "This appears as soon as the scan finishes" } else { "Scan this drive first, using the button below" }
    }

    fn list_view(&mut self, ui: &mut Ui) {
        let flat = !self.in_folder();
        let cols: &[Col] = match (flat, ui.available_width() < 700.0) {
            (true, false) => &[Col::Name, Col::Folder, Col::Alloc, Col::Logical, Col::Modified],
            (true, true) => &[Col::Name, Col::Folder, Col::Alloc],
            (false, false) => &[Col::Name, Col::Alloc, Col::Share, Col::Logical, Col::Files, Col::Modified],
            (false, true) => &[Col::Name, Col::Alloc, Col::Share],
        };
        let ix = self.index();
        let folder_of = |r: &Row| match &ix {
            Some(ix) if (r.node as usize) < ix.len() => {
                // Relative to the folder being searched, which is already in the address bar.
                let path = ix.path(ix.parent(r.node));
                let inside = path.get(self.cwd.len()..).unwrap_or_default().trim_start_matches('\\');
                if inside.is_empty() { path } else { inside.to_owned() }
            }
            _ => String::new(),
        };
        let content = Content {
            rows: &self.list.rows,
            cols,
            sort: self.sort,
            total: self.located().map_or(0, |(ix, n)| ix.alloc(n)),
            folder_of: &folder_of,
        };
        let keys = self.dialog.is_none() && ui.ctx().memory(|m| m.focused().is_none()) && !Popup::is_any_open(ui.ctx());
        let (response, actions) = self.table.show(ui, &content, keys);
        if self.list.rows.is_empty() && !self.loading {
            let text = match &self.list.error {
                Some(e) => format!("Cannot open this folder: {e}"),
                None if flat && ix.is_none() => self.needs_scan().into(),
                None if self.searching() => "Nothing matches".into(),
                None => "This folder is empty".into(),
            };
            let (at, color) = (response.rect.center(), ui.visuals().weak_text_color());
            ui.painter().text(at, Align2::CENTER_CENTER, text, FontId::proportional(14.0), color);
        }
        for a in actions {
            match a {
                Action::Open(i) => {
                    self.open_row(i);
                    break;
                }
                Action::Sort(s) => {
                    self.sort = s;
                    let names = self.table.selected_names(&self.list.rows);
                    sort_rows(&mut self.list.rows, s);
                    self.table.select_named(&self.list.rows, &names, false);
                }
            }
        }
        response.context_menu(|ui| self.menu(ui));
    }

    fn menu(&mut self, ui: &mut Ui) {
        ui.set_min_width(200.0);
        let n = self.table.selected.len();
        let one = n == 1;
        let folder = self.in_folder();
        // Paths are only worked out on a click: thousands of rows may be selected.
        let first = |app: &App| app.selected_paths().into_iter().next().unwrap_or_default();
        if n > 0 {
            if one && ui.button("Open").clicked() {
                self.open_row(*self.table.selected.iter().next().unwrap());
                return ui.close();
            }
            if one && !folder && ui.button("Show in its folder").clicked() {
                let p = first(self);
                self.show_in_folder(&p);
                return ui.close();
            }
            if one && ui.button("Show in File Explorer").clicked() {
                let p = first(self);
                self.background(move || ops::show_in_explorer(&p));
            }
            if one {
                ui.separator();
            }
            if ui.add(Button::new("Cut").shortcut_text("Ctrl+X")).clicked() {
                self.copy(true);
            }
            if ui.add(Button::new("Copy").shortcut_text("Ctrl+C")).clicked() {
                self.copy(false);
            }
            if ui.button("Copy as path").clicked() {
                ui.ctx().copy_text(self.selected_paths().join("\r\n"));
            }
        }
        if folder {
            if ui.add(Button::new("Paste").shortcut_text("Ctrl+V")).clicked() {
                self.paste();
            }
            if ui.button("New folder").clicked() {
                self.dialog = Some(Dialog::Name { rename: None, name: "New folder".into(), fresh: true });
            }
        }
        if n > 0 {
            ui.separator();
            if one && ui.add(Button::new("Rename").shortcut_text("F2")).clicked() {
                self.rename_selected();
            }
            if ui.add(Button::new("Move to Recycle Bin").shortcut_text("Del")).clicked() {
                self.recycle();
            }
            if one && ui.button("Properties").clicked()
                && let Err(e) = ops::properties(&first(self))
            {
                self.tell(e);
            }
        }
    }

    fn types_view(&mut self, ui: &mut Ui) {
        if self.types.is_empty() {
            if !self.loading {
                let text = if self.index().is_none() { self.needs_scan() } else { "No files here" };
                ui.centered_and_justified(|ui| ui.weak(text));
            }
            return;
        }
        legend(ui);
        let total = self.types.iter().map(|t| t.alloc).sum::<u64>().max(1) as f64;
        // Bars are scaled to the biggest type, so the small ones stay comparable.
        let widest = self.types[0].alloc.max(1) as f64;
        let mut picked = None;
        ScrollArea::vertical().auto_shrink(false).show_rows(ui, 24.0, self.types.len(), |ui, range| {
            for t in &self.types[range] {
                let (rect, r) = side_item(ui, 24.0, false);
                let v = ui.visuals();
                let p = ui.painter_at(rect);
                let (x, y) = (rect.min.x + 8.0, rect.center().y);
                let name = if t.ext.is_empty() { "(no extension)".into() } else { format!(".{}", t.ext) };
                elided(&p, &name, Rect::from_min_max(pos2(x, rect.min.y), pos2(x + 120.0, rect.max.y)), 13.5, v.text_color());
                let right = |x: f32, s: String, c| _ = p.text(pos2(x, y), Align2::RIGHT_CENTER, s, FontId::proportional(13.0), c);
                right(x + 205.0, size_text(t.alloc), v.text_color());
                right(x + 320.0, format!("{} files", count_text(t.files)), v.weak_text_color());
                let room = (rect.max.x - x - 400.0).max(20.0);
                let w = ((room as f64 * t.alloc as f64 / widest) as f32).max(1.0);
                let bar = Rect::from_min_size(pos2(x + 340.0, y - 5.0), vec2(w, 10.0));
                let round = CornerRadius { ne: 3, se: 3, nw: 0, sw: 0 };
                p.rect_filled(bar, round, Kind::of_ext(&t.ext).color(v.dark_mode));
                let part = t.alloc as f64 / total * 100.0;
                if part >= 0.1 {
                    let at = pos2(bar.max.x + 6.0, y);
                    p.text(at, Align2::LEFT_CENTER, format!("{part:.1}%"), FontId::proportional(11.5), v.weak_text_color());
                }
                if r.on_hover_text("Click to list these files").clicked() && !t.ext.is_empty() {
                    picked = Some(format!("ext:{}", t.ext));
                }
            }
        });
        if let Some(q) = picked {
            self.query = q;
            self.search();
        }
    }

    fn map_view(&mut self, ui: &mut Ui) {
        let Some((ix, node)) = self.located() else {
            ui.centered_and_justified(|ui| ui.weak(if self.index().is_some() { "Not in the last scan" } else { self.needs_scan() }));
            return;
        };
        legend(ui);
        let (response, p) = ui.allocate_painter(ui.available_size(), Sense::click());
        let key = (Arc::as_ptr(&ix) as usize, node, response.rect);
        if self.map_for != Some(key) {
            self.map = treemap::layout(&ix, node, response.rect);
            self.map_for = Some(key);
        }
        let v = ui.visuals();
        let dark = v.dark_mode;
        let ground = if dark { Color32::from_gray(52) } else { Color32::from_gray(226) };
        for t in &self.map {
            let r = t.rect.shrink(0.5);
            if t.frame {
                p.rect_filled(t.rect, 2.0, v.panel_fill);
                p.rect_filled(r, 2.0, ground);
                if treemap::has_header(t.rect) {
                    let line = Rect::from_min_size(r.min + vec2(5.0, 0.0), vec2(r.width() - 8.0, treemap::HEADER));
                    elided(&p, &format!("{}  {}", ix.name(t.node), size_text(ix.alloc(t.node))), line, 11.5, v.text_color());
                }
            } else {
                let kind = if ix.is_dir(t.node) { Kind::Other } else { Kind::of_ext(extension(ix.name(t.node))) };
                let c = kind.color(dark);
                p.rect_filled(r, 1.0, c);
                if r.width() > 56.0 && r.height() > 18.0 {
                    let luma = 0.299 * c.r() as f32 + 0.587 * c.g() as f32 + 0.114 * c.b() as f32;
                    let ink = if luma > 125.0 { Color32::from_gray(16) } else { Color32::WHITE };
                    let line = Rect::from_min_size(r.min + vec2(4.0, 1.0), vec2(r.width() - 8.0, 16.0));
                    elided(&p, ix.name(t.node), line, 11.5, ink);
                }
            }
        }
        let hit = response.hover_pos().and_then(|at| self.map.iter().rev().find(|t| t.rect.contains(at)));
        let clicked = hit.filter(|_| response.clicked()).map(|t| t.node);
        if let Some(t) = hit {
            let n = t.node;
            p.rect_stroke(t.rect, 2.0, Stroke::new(2.0, v.strong_text_color()), StrokeKind::Inside);
            response.clone().on_hover_ui_at_pointer(|ui| {
                ui.strong(ix.name(n));
                let share = ix.alloc(n) as f64 / ix.alloc(node).max(1) as f64 * 100.0;
                ui.label(format!("{} on disk, {share:.1}% of this view", size_text(ix.alloc(n))));
                if ix.is_dir(n) {
                    ui.label(format!("{} files", count_text(ix.files(n) as u64)));
                }
                ui.weak(ix.path(n));
            });
        }
        if response.secondary_clicked() {
            self.up();
        } else if let Some(n) = clicked {
            let path = ix.path(n);
            if ix.is_dir(n) { self.go(&path) } else { self.show_in_folder(&path) }
        }
    }

    fn name_dialog(&mut self, ctx: &Context) {
        let Some(Dialog::Name { rename, mut name, mut fresh }) = self.dialog.take() else { return };
        let (title, verb) = if rename.is_some() { ("Rename", "Rename") } else { ("New folder", "Create") };
        let (mut ok, mut cancel) = (false, false);
        let modal = Modal::new(Id::unique("dialog")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.strong(title);
            ui.add_space(6.0);
            let id = Id::unique("dialog-name");
            let r = ui.add(TextEdit::singleline(&mut name).id(id).desired_width(f32::INFINITY));
            if std::mem::take(&mut fresh) {
                r.request_focus();
                // Select the name but not its extension.
                let ext = extension(&name).chars().count();
                select_text(ui.ctx(), id, name.chars().count() - if ext > 0 { ext + 1 } else { 0 });
            }
            let bad = name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']);
            if bad {
                ui.weak("A name cannot contain \\ / : * ? \" < > |");
            }
            let usable = !bad && !name.trim().is_empty();
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                ok = ui.add_enabled(usable, Button::new(verb)).clicked() || (enter && usable);
                cancel = ui.button("Cancel").clicked();
            });
        });
        if ok {
            let name = name.trim().to_owned();
            let op = match rename {
                Some(path) => Op::Rename(path, name.clone()),
                None => Op::NewFolder(self.cwd.clone(), name.clone()),
            };
            self.run(op, Some(name));
        } else if !cancel && !modal.should_close() {
            self.dialog = Some(Dialog::Name { rename, name, fresh });
        }
    }

    /// Windows' own UI font has no Chinese, Japanese or Korean. The fonts that do are big, so
    /// load them only once such a name turns up.
    fn check_fonts(&mut self) {
        let wide = |r: &Row| r.name.chars().any(|c| c >= '\u{2E80}');
        if !self.wide_fonts && self.list.rows.iter().take(2000).any(wide) {
            self.wide_fonts = true;
            load_fonts(&self.ctx, true);
        }
    }
}

/// A full-width clickable strip with hover and selection shading.
fn side_item(ui: &mut Ui, height: f32, active: bool) -> (Rect, Response) {
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let v = ui.visuals();
    if active {
        ui.painter().rect_filled(rect, 4.0, v.selection.bg_fill.gamma_multiply(0.3));
    } else if r.hovered() {
        ui.painter().rect_filled(rect, 4.0, v.widgets.hovered.weak_bg_fill.gamma_multiply(0.5));
    }
    (rect, r)
}

fn legend(ui: &mut Ui) {
    ui.horizontal(|ui| {
        for (k, name) in Kind::ALL {
            let (r, _) = ui.allocate_exact_size(vec2(11.0, 11.0), Sense::hover());
            ui.painter().rect_filled(r, 2.0, k.color(ui.visuals().dark_mode));
            ui.label(RichText::new(name).size(12.0));
            ui.add_space(8.0);
        }
    });
}

fn arrow(ui: &mut Ui, enabled: bool, dir: Vec2, tip: &str) -> bool {
    let (rect, r) = ui.allocate_exact_size(vec2(28.0, 28.0), if enabled { Sense::click() } else { Sense::hover() });
    let v = ui.visuals();
    if enabled && r.hovered() {
        ui.painter().rect_filled(rect, 4.0, v.widgets.hovered.weak_bg_fill);
    }
    let c = if enabled { v.text_color() } else { v.weak_text_color().gamma_multiply(0.5) };
    let (mid, side) = (rect.center(), dir.rot90() * 4.5);
    let end = mid + dir * 5.5;
    ui.painter().line_segment([mid - dir * 5.5, end], Stroke::new(1.5, c));
    ui.painter().line(vec![end - dir * 4.5 + side, end, end - dir * 4.5 - side], Stroke::new(1.5, c));
    r.on_hover_text(tip).clicked()
}

fn select_text(ctx: &Context, id: Id, end: usize) {
    use egui::text::{CCursor, CCursorRange};
    let mut s = TextEdit::load_state(ctx, id).unwrap_or_default();
    s.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(end))));
    s.store(ctx, id);
}

/// Called once, before the first frame.
pub fn set_up(ctx: &Context) {
    ctx.all_styles_mut(|s| {
        s.interaction.selectable_labels = false;
        s.spacing.item_spacing = vec2(6.0, 3.0);
        s.spacing.button_padding = vec2(9.0, 4.0);
        for (kind, size) in [(TextStyle::Body, 13.5), (TextStyle::Button, 13.5), (TextStyle::Small, 11.5)] {
            s.text_styles.insert(kind, FontId::proportional(size));
        }
    });
    load_fonts(ctx, false);
}

fn load_fonts(ctx: &Context, wide: bool) {
    let mut fonts = FontDefinitions::default();
    let dir = std::env::var("WINDIR").unwrap_or("C:\\Windows".into()) + "\\Fonts\\";
    let mut add = |name: &str, first: bool| {
        let Ok(data) = std::fs::read(format!("{dir}{name}")) else { return };
        fonts.font_data.insert(name.into(), Arc::new(FontData::from_owned(data)));
        let list = fonts.families.entry(FontFamily::Proportional).or_default();
        list.insert(if first { 0 } else { list.len() }, name.into());
    };
    add("segoeui.ttf", true);
    if wide {
        for f in ["msyh.ttc", "YuGothM.ttc", "malgun.ttf"] {
            add(f, false);
        }
    }
    ctx.set_fonts(fonts);
}

/// Three size bars, drawn here rather than shipped as a file.
pub fn icon() -> IconData {
    const N: usize = 64;
    let mut rgba = vec![0; N * N * 4];
    for (top, len, color) in [(8, 56, [0x25, 0x7D, 0xE0]), (26, 38, [0x00, 0xB8, 0x94]), (44, 20, [0xF4, 0x72, 0x30])] {
        for y in top..top + 13 {
            for x in 4..4 + len {
                let i = (y * N + x) * 4;
                rgba[i..i + 3].copy_from_slice(&color);
                rgba[i + 3] = 255;
            }
        }
    }
    IconData { rgba, width: N as u32, height: N as u32 }
}

/// Debug builds only. `SKIM_SHOT="file.ppm|map|query|dark"` opens that view, saves a picture of
/// it once everything has loaded, and quits.
#[cfg(debug_assertions)]
mod shot {
    use super::*;
    use std::sync::atomic::AtomicU32;

    pub fn step(app: &mut App) {
        static FRAME: AtomicU32 = AtomicU32::new(0);
        let Ok(spec) = std::env::var("SKIM_SHOT") else { return };
        let part = |i: usize| spec.split('|').nth(i).unwrap_or_default().to_owned();
        app.ctx.request_repaint();
        if app.index().is_none() || app.loading {
            return;
        }
        match FRAME.fetch_add(1, Relaxed) {
            0 => {
                app.ctx.set_theme(if part(3) == "dark" { Theme::Dark } else { Theme::Light });
                app.set_view(match part(1).as_str() {
                    "map" => View::Map,
                    "largest" => View::Largest,
                    "types" => View::Types,
                    _ => View::Files,
                });
                app.query = part(2);
                app.search();
            }
            25 => {
                let (file, ctx) = (part(0), app.ctx.clone());
                app.ctx.request_screenshot(move |img| {
                    let mut out = format!("P6 {} {} 255\n", img.resolution()[0], img.resolution()[1]).into_bytes();
                    out.extend(img.pixels().iter().flat_map(|p| [p.r(), p.g(), p.b()]));
                    std::fs::write(file, out).unwrap();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the real window code without a window, feeding it clicks and keys.
    struct Robot {
        app: App,
        frame: eframe::Frame,
        time: f64,
    }

    impl Robot {
        fn frame(&mut self, mut events: Vec<Event>, modifiers: Modifiers) {
            self.time += 0.02;
            events.insert(0, Event::ModifiersChanged(modifiers));
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1180.0, 760.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let ctx = self.app.ctx.clone();
            let mut out = ctx.run_ui(input, |ui| eframe::App::ui(&mut self.app, ui, &mut self.frame));
            out.textures_delta.clear();
        }
        fn until(&mut self, what: &str, done: impl Fn(&App) -> bool) {
            for _ in 0..4000 {
                self.frame(vec![], Modifiers::NONE);
                if done(&self.app) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(3));
            }
            panic!("never happened: {what} (in {})", self.app.cwd);
        }
        fn click(&mut self, pos: Pos2, button: PointerButton, times: usize, modifiers: Modifiers) {
            self.time += 1.0;
            self.frame(vec![Event::PointerMoved(pos)], modifiers);
            for _ in 0..times {
                for pressed in [true, false] {
                    self.frame(vec![Event::PointerButton { pos, button, pressed, modifiers }], modifiers);
                }
            }
        }
        fn key(&mut self, key: Key, modifiers: Modifiers) {
            for pressed in [true, false] {
                let e = Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
                self.frame(vec![e], modifiers);
            }
        }
        fn selected(&self) -> Vec<&str> {
            let mut at: Vec<_> = self.app.table.selected.iter().copied().collect();
            at.sort();
            at.iter().map(|&i| &*self.app.list.rows[i].name).collect()
        }
    }

    #[test]
    fn mouse_and_keyboard() {
        let dir = std::env::temp_dir().join(format!("skim-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("alpha").join("inner")).unwrap();
        for (n, size) in [("beta.txt", 10), ("file2.bin", 70_000), ("file10.bin", 30_000)] {
            std::fs::write(dir.join(n), vec![0; size]).unwrap();
        }
        let ctx = Context::default();
        set_up(&ctx);
        let app = App::new(ctx, 0, Some(dir.to_str().unwrap().into()));
        let mut r = Robot { app, frame: eframe::Frame::_new_kittest(), time: 0.0 };
        r.until("folder listed", |a| a.list.rows.len() == 4 && !a.loading);

        // Sort by name by clicking the header: folders first, numbers in order.
        let row = |i: usize| pos2(320.0, 108.0 + 24.0 * i as f32 + 12.0);
        r.click(pos2(300.0, 94.0), PointerButton::Primary, 1, Modifiers::NONE);
        let names: Vec<&str> = r.app.list.rows.iter().map(|r| &*r.name).collect();
        assert_eq!(names, ["alpha", "beta.txt", "file2.bin", "file10.bin"]);

        r.click(row(1), PointerButton::Primary, 1, Modifiers::NONE);
        assert_eq!(r.selected(), ["beta.txt"]);
        r.click(row(3), PointerButton::Primary, 1, Modifiers::COMMAND);
        assert_eq!(r.selected(), ["beta.txt", "file10.bin"]);
        r.click(row(1), PointerButton::Primary, 1, Modifiers::NONE);
        r.key(Key::ArrowDown, Modifiers::SHIFT);
        assert_eq!(r.selected(), ["beta.txt", "file2.bin"]);
        r.key(Key::A, Modifiers::COMMAND);
        assert_eq!(r.selected().len(), 4);
        // Typing jumps to the next matching name after the cursor, and wraps around.
        for name in ["file10.bin", "file2.bin"] {
            r.time += 5.0;
            r.frame(vec![Event::Text("f".into())], Modifiers::NONE);
            assert_eq!(r.selected(), [name]);
        }

        // Right-click selects the row and opens a menu, which takes the keyboard.
        r.click(row(0), PointerButton::Secondary, 1, Modifiers::NONE);
        r.frame(vec![], Modifiers::NONE);
        assert_eq!(r.selected(), ["alpha"]);
        assert!(Popup::is_any_open(&r.app.ctx));
        r.key(Key::Escape, Modifiers::NONE);

        r.click(row(0), PointerButton::Primary, 2, Modifiers::NONE);
        r.until("opened by double-click", |a| a.cwd.ends_with("alpha") && a.list.rows.len() == 1);
        r.key(Key::Backspace, Modifiers::NONE);
        r.until("back up, with the folder selected", |a| {
            a.list.rows.len() == 4 && a.selected_paths().first().is_some_and(|p| p.ends_with("alpha"))
        });
        r.key(Key::ArrowLeft, Modifiers::ALT);
        r.until("history", |a| a.cwd.ends_with("alpha"));

        // Rename through the dialog.
        r.until("listed", |a| a.list.rows.len() == 1);
        r.click(row(0), PointerButton::Primary, 1, Modifiers::NONE);
        r.key(Key::F2, Modifiers::NONE);
        r.frame(vec![], Modifiers::NONE);
        r.frame(vec![Event::Text("renamed".into())], Modifiers::NONE);
        r.key(Key::Enter, Modifiers::NONE);
        r.until("renamed", |a| a.list.rows.iter().any(|r| &*r.name == "renamed"));

        // Typing in the search box must not trigger file shortcuts.
        r.click(pos2(1000.0, 20.0), PointerButton::Primary, 1, Modifiers::NONE);
        r.frame(vec![Event::Text("abc".into())], Modifiers::NONE);
        r.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(r.app.query, "ab");
        assert!(r.app.cwd.ends_with("alpha"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
