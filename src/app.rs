//! The window's state and behaviour. Drawing lives in `view.rs`.
//!
//! Nothing here waits: folder listings, scans, searches and file operations run on their own
//! threads and report back as messages, so a slow drive can never freeze the window.

use crate::helper::Helper;
use crate::index::*;
use crate::ops::{self, Op};
use crate::scan::{self, DirBuf, Progress};
use crate::table::*;
use crate::treemap::Tile;
use crate::{mft, win};
use eframe::egui::{Context, Rect};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const MAX_HITS: usize = 100_000;
const LARGEST: usize = 1000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum View {
    Files,
    Map,
    Largest,
    Types,
}

enum Msg {
    Drives(Vec<win::Drive>),
    Scanned(char, Result<Arc<Index>, String>),
    /// An answer to request number `.0`.
    Rows(u64, Rows),
    Types(u64, Vec<ExtTotal>),
    /// A file operation ended; select the named item if it worked.
    Done(Result<(), String>, Option<String>),
    Failed(String),
}

#[derive(Default)]
pub struct Rows {
    pub rows: Vec<Row>,
    /// How many there were, when only the biggest are shown.
    pub found: usize,
    pub millis: f64,
    pub error: Option<String>,
}

pub struct Scan {
    pub progress: Arc<Progress>,
    pub cancel: Arc<AtomicBool>,
    pub fast: bool,
}

#[derive(Default)]
pub struct DriveState {
    pub index: Option<Arc<Index>>,
    pub scan: Option<Scan>,
    pub error: Option<String>,
}

pub enum Dialog {
    /// The path to rename, or `None` to create a folder here.
    Name { rename: Option<String>, name: String, fresh: bool },
}

pub struct App {
    pub ctx: Context,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    helper: Arc<Mutex<Option<Helper>>>,
    pub hwnd: isize,

    pub drives: Vec<win::Drive>,
    pub places: Vec<(&'static str, String)>,
    pub states: HashMap<char, DriveState>,

    pub cwd: String,
    history: Vec<String>,
    at: usize,
    /// The address bar's text while it is being edited.
    pub address: Option<String>,
    pub query: String,
    pub view: View,

    /// Number of the latest request; answers to older ones are ignored.
    request: u64,
    pub loading: bool,
    pub list: Rows,
    pub types: Vec<ExtTotal>,
    pub table: Table,
    pub sort: Sort,
    /// Select and scroll to this item once the listing arrives.
    reveal: Option<String>,

    pub map: Vec<Tile>,
    pub map_for: Option<(usize, u32, Rect)>,
    pub dialog: Option<Dialog>,
    pub notice: Option<(String, Instant)>,
    pub paste_held: bool,
    pub wide_fonts: bool,
}

impl App {
    pub fn new(ctx: Context, hwnd: isize, start: Option<String>) -> App {
        let (tx, rx) = channel();
        let mut app = App {
            ctx,
            tx,
            rx,
            helper: Default::default(),
            hwnd,
            drives: Vec::new(),
            places: ops::places(),
            states: HashMap::new(),
            cwd: String::new(),
            history: Vec::new(),
            at: 0,
            address: None,
            query: String::new(),
            view: View::Files,
            request: 0,
            loading: false,
            list: Rows::default(),
            types: Vec::new(),
            table: Table::default(),
            sort: Sort { by: Col::Alloc, descending: true },
            reveal: None,
            map: Vec::new(),
            map_for: None,
            dialog: None,
            notice: None,
            paste_held: false,
            wide_fonts: false,
        };
        app.refresh_drives();
        app.go(&std::env::var("SystemDrive").unwrap_or("C:".into()));
        if let Some(s) = start {
            app.go(&s);
        }
        app
    }

    // ---- background work ----

    fn spawn(&self, f: impl FnOnce() -> Msg + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            _ = tx.send(f());
            ctx.request_repaint();
        });
    }

    /// Runs something that only matters if it fails.
    pub fn background(&self, f: impl FnOnce() -> Result<(), String> + Send + 'static) {
        self.spawn(move || Msg::Failed(f().err().unwrap_or_default()));
    }

    pub fn refresh_drives(&self) {
        self.spawn(|| Msg::Drives(win::drives()));
    }

    pub fn letter(&self) -> Option<char> {
        let b = self.cwd.as_bytes();
        (b.len() >= 2 && b[1] == b':').then(|| b[0].to_ascii_uppercase() as char)
    }

    pub fn index(&self) -> Option<Arc<Index>> {
        self.states.get(&self.letter()?)?.index.clone()
    }

    /// The index and the current folder's row in it, once scanned.
    pub fn located(&self) -> Option<(Arc<Index>, u32)> {
        let ix = self.index()?;
        let node = ix.find(&self.cwd)?;
        Some((ix, node))
    }

    pub fn scanning(&self) -> bool {
        self.letter().and_then(|l| self.states.get(&l)).is_some_and(|s| s.scan.is_some())
    }

    pub fn start_scan(&mut self, letter: char, fast: bool) {
        let state = self.states.entry(letter).or_default();
        if state.scan.is_some() {
            return;
        }
        let (progress, cancel) = (Arc::new(Progress::default()), Arc::new(AtomicBool::new(false)));
        state.scan = Some(Scan { progress: progress.clone(), cancel: cancel.clone(), fast });
        state.error = None;
        let helper = self.helper.clone();
        self.spawn(move || {
            let result = if fast {
                fast_scan(&helper, letter, &progress, &cancel)
            } else {
                scan::walk(&format!("{letter}:\\"), &format!("{letter}:"), &progress, &cancel)
            };
            Msg::Scanned(letter, result.map(Arc::new))
        });
    }

    /// Scans a drive the first time it is opened. There is a Stop button for slow ones.
    fn auto_scan(&mut self) {
        let Some(letter) = self.letter() else { return };
        let Some(drive) = self.drives.iter().find(|d| d.letter == letter) else { return };
        let seen = self.states.get(&letter).is_some_and(|s| s.index.is_some() || s.scan.is_some() || s.error.is_some());
        if !seen {
            // With approval already given there is no reason to take the slow road.
            let ready = win::is_elevated() || self.helper.try_lock().is_ok_and(|h| h.is_some());
            let fast = ready && drive.fs == "NTFS" && !drive.network;
            self.start_scan(letter, fast);
        }
    }

    /// Fetches whatever the current view needs, off the UI thread.
    pub fn reload(&mut self) {
        self.request += 1;
        self.loading = true;
        let (id, cwd, known, sort) = (self.request, self.cwd.clone(), self.located(), self.sort);
        let query = Query::parse(&self.query);
        let from_index = !query.is_empty() || self.view != View::Files;
        if self.view == View::Map && query.is_empty() {
            self.loading = false;
        } else if !from_index {
            let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
            std::thread::spawn(move || {
                let send = |mut rows: Vec<Row>, error| {
                    sort_rows(&mut rows, sort);
                    let found = rows.len();
                    _ = tx.send(Msg::Rows(id, Rows { rows, found, millis: 0.0, error }));
                    ctx.request_repaint();
                };
                // What the index remembers shows at once; the real folder then replaces it.
                let known = known.as_ref().map(|(ix, n)| (&**ix, *n));
                if let Some((ix, node)) = known {
                    let live = |&i: &u32| ix.flags(i) & DELETED == 0;
                    send(ix.children(node).filter(live).map(|i| Row::from_index(ix, i)).collect(), None);
                }
                match list_live(&cwd, known) {
                    Ok(rows) => send(rows, None),
                    Err(e) => send(Vec::new(), Some(e)),
                }
            });
        } else if let Some((ix, node)) = known {
            if self.view == View::Types && query.is_empty() {
                self.spawn(move || Msg::Types(id, ix.by_extension(node)));
            } else {
                self.spawn(move || Msg::Rows(id, find_files(&ix, node, &query, sort)));
            }
        } else {
            // Runs again by itself when the scan finishes.
            self.list = Rows::default();
            self.types.clear();
            self.loading = false;
        }
    }

    pub fn receive(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Drives(d) => {
                    self.drives = d;
                    self.auto_scan();
                }
                Msg::Scanned(letter, result) => {
                    let state = self.states.entry(letter).or_default();
                    let fast = state.scan.take().is_some_and(|s| s.fast);
                    match result {
                        Ok(ix) => state.index = Some(ix),
                        Err(e) if fast && state.index.is_none() => {
                            self.start_scan(letter, false);
                            self.tell(format!("Scanning folder by folder instead: {e}"));
                        }
                        Err(e) => state.error = Some(if e == "cancelled" { "scan stopped".into() } else { e }),
                    }
                    self.map_for = None;
                    if self.letter() == Some(letter) {
                        self.reload();
                    }
                    self.refresh_drives();
                }
                Msg::Rows(id, rows) if id == self.request => {
                    self.loading = false;
                    let mut names = self.table.selected_names(&self.list.rows);
                    self.list = rows;
                    let hit = self.reveal.as_ref().and_then(|n| self.list.rows.iter().find(|r| same_name(&r.name, n)));
                    let found = hit.map(|r| r.name.clone());
                    if let Some(n) = &found {
                        names = [n.clone()].into();
                        self.reveal = None;
                    }
                    self.table.select_named(&self.list.rows, &names, found.is_some());
                }
                Msg::Types(id, t) if id == self.request => {
                    self.loading = false;
                    self.types = t;
                }
                Msg::Rows(..) | Msg::Types(..) => {}
                Msg::Done(result, select) => {
                    match result {
                        Ok(()) => self.reveal = select,
                        Err(e) => self.tell(e),
                    }
                    self.map_for = None;
                    self.reload();
                    self.refresh_drives();
                }
                Msg::Failed(e) => self.tell(e),
            }
        }
    }

    /// Shows a message in the status bar for a few seconds.
    pub fn tell(&mut self, s: String) {
        if !s.is_empty() {
            self.notice = Some((s, Instant::now()));
        }
    }

    // ---- navigation ----

    pub fn go(&mut self, path: &str) {
        let Some(path) = tidy_path(path) else {
            self.address = None;
            return self.tell(format!("That is not a full path: {path}"));
        };
        if path != self.cwd {
            self.history.truncate(self.at + 1);
            self.history.push(path.clone());
            self.at = self.history.len() - 1;
        }
        self.enter(path);
    }

    fn enter(&mut self, path: String) {
        if path != self.cwd {
            self.clear_list();
        }
        self.query.clear();
        self.cwd = path;
        self.address = None;
        self.auto_scan();
        self.reload();
    }

    fn clear_list(&mut self) {
        self.table.reset();
        self.list = Rows::default();
        self.types.clear();
        self.reveal = None;
    }

    pub fn can_step(&self, by: isize) -> bool {
        self.at.checked_add_signed(by).is_some_and(|i| i < self.history.len())
    }

    /// Back (-1) or forward (1) through the history.
    pub fn step(&mut self, by: isize) {
        if self.can_step(by) {
            let from = self.cwd.clone();
            self.at = self.at.wrapping_add_signed(by);
            self.enter(self.history[self.at].clone());
            self.reveal_child(&from);
        }
    }

    pub fn up(&mut self) {
        if let Some(parent) = parent_of(&self.cwd) {
            let from = self.cwd.clone();
            self.go(&parent);
            self.reveal_child(&from);
        }
    }

    /// After going up or back, keep the folder we came from in sight.
    fn reveal_child(&mut self, child: &str) {
        if parent_of(child).as_deref() == Some(&self.cwd) {
            self.reveal = Some(file_name(child).to_owned());
        }
    }

    pub fn show_in_folder(&mut self, path: &str) {
        if let Some(parent) = parent_of(path) {
            self.view = View::Files;
            self.go(&parent);
            self.reveal_child(path);
        }
    }

    pub fn set_view(&mut self, v: View) {
        self.view = v;
        self.query.clear();
        self.clear_list();
        self.reload();
    }

    pub fn search(&mut self) {
        self.clear_list();
        self.reload();
    }

    pub fn searching(&self) -> bool {
        !Query::parse(&self.query).is_empty()
    }

    /// True when showing the contents of one folder, so that pasting here makes sense.
    pub fn in_folder(&self) -> bool {
        self.view == View::Files && !self.searching()
    }

    fn row_path(&self, r: &Row) -> Option<String> {
        if self.in_folder() {
            return Some(join(&self.cwd, &r.name));
        }
        self.index().filter(|ix| (r.node as usize) < ix.len()).map(|ix| ix.path(r.node))
    }

    pub fn selected_paths(&self) -> Vec<String> {
        let mut at: Vec<usize> = self.table.selected.iter().copied().collect();
        at.sort_unstable();
        at.iter().filter_map(|&i| self.row_path(self.list.rows.get(i)?)).collect()
    }

    pub fn open_row(&mut self, i: usize) {
        let Some(r) = self.list.rows.get(i) else { return };
        let Some(path) = self.row_path(r) else { return };
        if r.is_dir() {
            self.view = View::Files;
            self.go(&path);
        } else {
            self.background(move || ops::open(&path).map_err(|e| format!("Cannot open {}: {e}", file_name(&path))));
        }
    }

    // ---- file operations ----

    pub fn run(&mut self, op: Op, select: Option<String>) {
        let owner = self.hwnd;
        let indexes: HashMap<char, Arc<Index>> =
            self.states.iter().filter_map(|(c, s)| Some((*c, s.index.clone()?))).collect();
        self.spawn(move || {
            let result = ops::run(&op, owner);
            // Take whatever really disappeared out of the totals, even if the job was cut short.
            let gone: &[String] = match &op {
                Op::Recycle(p) | Op::Move(p, _) => p,
                _ => &[],
            };
            for p in gone.iter().filter(|p| ops::is_gone(p)) {
                let drive = p.chars().next().unwrap_or(' ').to_ascii_uppercase();
                if let Some((ix, i)) = indexes.get(&drive).and_then(|ix| Some((ix, ix.find(p)?))) {
                    ix.mark_deleted(i);
                }
            }
            Msg::Done(result, select)
        });
    }

    pub fn recycle(&mut self) {
        let paths = self.selected_paths();
        if !paths.is_empty() {
            self.run(Op::Recycle(paths), None);
        }
    }

    pub fn copy(&mut self, cut: bool) {
        let paths = self.selected_paths();
        if !paths.is_empty() {
            match ops::clipboard_put(&paths, cut, self.hwnd) {
                Ok(()) => self.tell(format!("{} {}", if cut { "Cut" } else { "Copied" }, items(paths.len()))),
                Err(e) => self.tell(e),
            }
        }
    }

    pub fn paste(&mut self) {
        let Some((paths, cut)) = ops::clipboard_get(self.hwnd) else { return };
        let to = self.cwd.clone();
        if cut {
            ops::clipboard_clear(self.hwnd);
            self.run(Op::Move(paths, to), None);
        } else {
            self.run(Op::Copy(paths, to), None);
        }
    }

    pub fn rename_selected(&mut self) {
        if let [path] = self.selected_paths().as_slice() {
            let name = file_name(path).to_owned();
            self.dialog = Some(Dialog::Name { rename: Some(path.clone()), name, fresh: true });
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        for s in self.states.values().filter_map(|s| s.scan.as_ref()) {
            s.cancel.store(true, Relaxed);
        }
    }
}

fn fast_scan(helper: &Mutex<Option<Helper>>, letter: char, progress: &Progress, cancel: &AtomicBool) -> Result<Index, String> {
    if win::is_elevated() {
        return mft::scan(letter, progress, cancel);
    }
    let mut slot = helper.lock().unwrap_or_else(|e| e.into_inner());
    // Taken out of its slot, so a helper that failed half way through an answer is never reused.
    let mut h = match slot.take() {
        Some(h) => h,
        None => Helper::start(&std::env::current_exe().map_err(|e| e.to_string())?)?,
    };
    let r = h.scan(letter, progress)?;
    *slot = Some(h);
    Ok(r)
}

/// Search results, or the largest files when there is no query.
fn find_files(ix: &Index, node: u32, query: &Query, sort: Sort) -> Rows {
    let t = Instant::now();
    let mut hits = if query.is_empty() { ix.largest(node, LARGEST) } else { ix.search(node, query) };
    let millis = t.elapsed().as_secs_f64() * 1e3;
    let found = hits.len();
    if found > MAX_HITS {
        hits.select_nth_unstable_by_key(MAX_HITS, |&i| std::cmp::Reverse(ix.alloc(i)));
        hits.truncate(MAX_HITS);
    }
    let mut rows: Vec<Row> = hits.into_iter().map(|i| Row::from_index(ix, i)).collect();
    sort_rows(&mut rows, sort);
    Rows { rows, found, millis, error: None }
}

/// The folder as it is on disk right now, with folder totals filled in from the index.
fn list_live(path: &str, known: Option<(&Index, u32)>) -> Result<Vec<Row>, String> {
    let nodes: HashMap<&str, u32> = known
        .map(|(ix, n)| ix.children(n).filter(|&c| ix.flags(c) & DELETED == 0).map(|c| (ix.name(c), c)).collect())
        .unwrap_or_default();
    let mut rows = Vec::new();
    scan::list_dir(path, &mut DirBuf::default(), |f| {
        let name = String::from_utf16_lossy(f.name);
        let node = nodes.get(name.as_str()).copied();
        let mut r = Row {
            node: node.unwrap_or(NONE),
            flags: f.flags(),
            sized: true,
            files: 0,
            mtime: f.mtime,
            logical: f.logical,
            alloc: f.alloc,
            name: name.into(),
        };
        if r.is_dir() {
            // Links lead elsewhere, so they take no space here.
            (r.sized, r.logical, r.alloc) = (r.flags & LINK != 0, 0, 0);
            if let (Some((ix, _)), Some(n)) = (known, node) {
                (r.sized, r.files, r.logical, r.alloc) = (true, ix.files(n), ix.logical(n), ix.alloc(n));
            }
        }
        rows.push(r);
    })?;
    Ok(rows)
}

// ---- paths ----

pub fn file_name(path: &str) -> &str {
    path.trim_end_matches('\\').rsplit('\\').next().unwrap_or_default()
}

fn join(folder: &str, name: &str) -> String {
    format!("{}\\{name}", folder.trim_end_matches('\\'))
}

pub fn parent_of(path: &str) -> Option<String> {
    let p = path.trim_end_matches('\\');
    let cut = p.rfind('\\')?;
    if let Some(rest) = p.strip_prefix(r"\\") {
        // \\server\share is as far up as a network path goes.
        return (rest.matches('\\').count() > 1).then(|| p[..cut].to_owned());
    }
    Some(if cut == 2 { p[..3].to_owned() } else { p[..cut].to_owned() })
}

/// Accepts what people type or paste; returns an absolute path without a trailing slash.
fn tidy_path(s: &str) -> Option<String> {
    let s = s.trim().trim_matches('"').replace('/', "\\");
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let b = s.as_bytes();
    let network = s.starts_with(r"\\") && s.len() > 2;
    let drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'\\');
    if !(network || drive) || s.split('\\').any(|p| p == "." || p == "..") {
        return None;
    }
    let t = s.trim_end_matches('\\');
    if network {
        return Some(t.to_owned());
    }
    let t = format!("{}{}", s[..1].to_ascii_uppercase(), &t[1..]);
    Some(if t.len() == 2 { t + "\\" } else { t })
}

pub fn items(n: usize) -> String {
    format!("{} {}", count_text(n as u64), if n == 1 { "item" } else { "items" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(tidy_path("c:").unwrap(), r"C:\");
        assert_eq!(tidy_path(" \"c:/Users/me/\" ").unwrap(), r"C:\Users\me");
        assert_eq!(tidy_path(r"\\nas\media\").unwrap(), r"\\nas\media");
        assert_eq!(tidy_path(r"\\?\C:\x").unwrap(), r"C:\x");
        assert!(tidy_path("notes").is_none() && tidy_path(r"C:\a\..\b").is_none() && tidy_path("C:x").is_none());
        assert_eq!(parent_of(r"C:\Users\me").unwrap(), r"C:\Users");
        assert_eq!(parent_of(r"C:\Users").unwrap(), r"C:\");
        assert_eq!(parent_of(r"C:\"), None);
        assert_eq!(parent_of(r"\\nas\media\x").unwrap(), r"\\nas\media");
        assert_eq!(parent_of(r"\\nas\media"), None);
        assert_eq!((join(r"C:\", "a"), join(r"C:\b", "a")), (r"C:\a".into(), r"C:\b\a".into()));
        assert_eq!((file_name(r"C:\b\a"), file_name(r"C:\")), ("a", "C:"));
    }

    /// Navigates the real app state, without a window, around a real folder.
    #[test]
    fn browse_and_operate() {
        let dir = std::env::temp_dir().join(format!("skim-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("x.txt"), "x").unwrap();
        let path = dir.to_str().unwrap().to_owned();
        let mut app = App::new(Context::default(), 0, Some(path.clone()));
        let settle = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            let t = Instant::now();
            while !done(app) {
                assert!(t.elapsed().as_secs() < 20, "timed out in {}", app.cwd);
                app.receive();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        settle(&mut app, &|a| a.list.rows.len() == 1);
        assert_eq!(app.cwd.to_lowercase(), path.to_lowercase());
        app.open_row(0);
        settle(&mut app, &|a| a.list.rows.iter().any(|r| &*r.name == "x.txt"));
        app.up();
        // Going up selects the folder we were in.
        settle(&mut app, &|a| a.selected_paths() == [join(&a.cwd, "sub")]);
        app.step(-1);
        settle(&mut app, &|a| a.list.rows.iter().any(|r| &*r.name == "x.txt"));
        app.run(Op::Rename(join(&app.cwd, "x.txt"), "y.txt".into()), Some("y.txt".into()));
        settle(&mut app, &|a| a.selected_paths() == [join(&a.cwd, "y.txt")]);
        app.go(r"C:\no\such\folder");
        settle(&mut app, &|a| a.list.error.is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
