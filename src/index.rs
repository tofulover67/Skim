//! The in-memory index of one drive.
//!
//! Every file and folder is a row across a handful of flat arrays ("columns"), about 45 bytes
//! plus its name. Rows are stored in breadth-first order, which buys three things:
//!   * the children of a folder are one contiguous range,
//!   * a child always comes after its parent, so folder totals are a single backwards pass,
//!   * a whole subtree is one contiguous range per depth level, so "everything below X" is a
//!     few linear scans that parallelise trivially, with no pointer chasing.

use rayon::prelude::*;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};

pub const DIR: u8 = 1;
pub const HIDDEN: u8 = 2;
pub const SYSTEM: u8 = 4;
/// A junction, symlink or other reparse point.
pub const LINK: u8 = 8;
/// Another name for a file already counted elsewhere. Listed, but not added to totals.
pub const EXTRA_LINK: u8 = 16;
pub const DELETED: u8 = 32;

pub const NONE: u32 = u32::MAX;

/// What a scanner emits for each file or folder.
#[derive(Clone, Copy)]
pub struct RawEntry {
    pub logical: u64,
    pub alloc: u64,
    /// Identifies a folder so its children can name it as `parent`. Unused for files.
    pub key: u32,
    pub parent: u32,
    pub name_off: u32,
    pub mtime: u32,
    pub name_len: u16,
    pub flags: u8,
}

/// Output of one scanner thread: entries plus the UTF-8 names they point into.
#[derive(Default)]
pub struct Chunk {
    pub names: Vec<u8>,
    pub entries: Vec<RawEntry>,
}

impl Chunk {
    pub fn push_name(&mut self, utf16: impl Iterator<Item = u16>) -> (u32, u16) {
        push_utf16(&mut self.names, utf16)
    }
}

/// Appends a UTF-16 name as UTF-8 and returns its (offset, length).
pub fn push_utf16(out: &mut Vec<u8>, utf16: impl Iterator<Item = u16>) -> (u32, u16) {
    let off = out.len();
    for c in char::decode_utf16(utf16) {
        let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
        if c.is_ascii() {
            out.push(c as u8);
        } else {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
    (off as u32, (out.len() - off) as u16)
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Stats {
    pub files: u64,
    pub dirs: u64,
    /// Folders the scanner was not allowed to read.
    pub unreadable: u64,
    /// Entries whose parent folder vanished while scanning.
    pub orphans: u64,
    pub millis: u64,
    /// 1 when read from the Master File Table, 0 for a folder walk.
    pub from_mft: u64,
}

#[derive(Default)]
pub struct Index {
    name_off: Vec<u32>,
    names: Vec<u8>,
    parent: Vec<u32>,
    first: Vec<u32>,
    count: Vec<u32>,
    mtime: Vec<u32>,
    logical: Vec<AtomicU64>,
    alloc: Vec<AtomicU64>,
    files: Vec<AtomicU32>,
    flags: Vec<AtomicU8>,
    pub stats: Stats,
}

impl Index {
    pub fn build(chunks: Vec<Chunk>, root_key: u32, root_name: &str) -> Result<Index, String> {
        let total: usize = chunks.iter().map(|c| c.entries.len()).sum();
        let name_bytes: usize = chunks.iter().map(|c| c.names.len()).sum();
        if total >= NONE as usize - 1 || name_bytes + root_name.len() >= u32::MAX as usize {
            return Err("this drive has more entries than the index can hold".into());
        }

        // Flatten into one array, with name offsets made relative to one pool.
        let mut raw: Vec<RawEntry> = Vec::with_capacity(total);
        let mut pool: Vec<u8> = Vec::with_capacity(name_bytes);
        for c in chunks {
            let base = pool.len() as u32;
            pool.extend_from_slice(&c.names);
            raw.extend(c.entries.iter().map(|e| RawEntry { name_off: e.name_off + base, ..*e }));
        }

        // Group entries by parent with a counting sort.
        let max_key = raw.par_iter().map(|e| e.parent.max(if e.flags & DIR != 0 { e.key } else { 0 })).max();
        let keys = max_key.unwrap_or(0).max(root_key) as usize + 1;
        let is_root = |e: &RawEntry| e.flags & DIR != 0 && e.key == root_key;
        let mut start = vec![0u32; keys + 1];
        for e in &raw {
            if !is_root(e) {
                start[e.parent as usize + 1] += 1;
            }
        }
        for i in 0..keys {
            start[i + 1] += start[i];
        }
        let mut cursor = start.clone();
        let mut grouped = vec![0u32; start[keys] as usize];
        for (i, e) in raw.iter().enumerate() {
            if !is_root(e) {
                let c = &mut cursor[e.parent as usize];
                grouped[*c as usize] = i as u32;
                *c += 1;
            }
        }
        // Filling moved every cursor to the end of its group.
        let end = cursor;

        // Breadth-first numbering. `order[i]` is the raw entry that becomes row i.
        let mut order: Vec<u32> = Vec::with_capacity(total + 1);
        let mut parent: Vec<u32> = Vec::with_capacity(total + 1);
        let mut first: Vec<u32> = Vec::with_capacity(total + 1);
        let mut count: Vec<u32> = Vec::with_capacity(total + 1);
        order.push(NONE);
        parent.push(0);
        let mut i = 0;
        while i < order.len() {
            let key = match order[i] {
                NONE => Some(root_key),
                r => {
                    let e = &raw[r as usize];
                    (e.flags & DIR != 0).then_some(e.key)
                }
            };
            first.push(order.len() as u32);
            let kids = match key {
                Some(k) => {
                    let (a, b) = (start[k as usize], end[k as usize]);
                    // Consume the group, so a corrupt table cannot list a folder twice.
                    start[k as usize] = b;
                    &grouped[a as usize..b as usize]
                }
                None => &[],
            };
            count.push(kids.len() as u32);
            order.extend_from_slice(kids);
            parent.resize(order.len(), i as u32);
            i += 1;
        }
        drop((start, end));
        let n = order.len();
        let orphans = (grouped.len() + 1 - n) as u64;
        drop(grouped);

        let mut name_off = Vec::with_capacity(n + 1);
        let mut names = Vec::with_capacity(pool.len() + root_name.len());
        for &r in &order {
            name_off.push(names.len() as u32);
            if r == NONE {
                names.extend_from_slice(root_name.as_bytes());
            } else {
                let e = &raw[r as usize];
                let o = e.name_off as usize;
                names.extend_from_slice(&pool[o..o + e.name_len as usize]);
            }
        }
        name_off.push(names.len() as u32);
        drop(pool);

        fn column<T: Send, F: Fn(&RawEntry) -> T + Sync>(order: &[u32], raw: &[RawEntry], root: T, f: F) -> Vec<T> {
            let mut v: Vec<T> = order.par_iter().map(|&r| f(&raw[if r == NONE { 0 } else { r as usize }])).collect();
            v[0] = root;
            v
        }
        let (mtime, mut logical, mut alloc, flags);
        if raw.is_empty() {
            (mtime, logical, alloc, flags) = (vec![0], vec![0], vec![0], vec![DIR]);
        } else {
            mtime = column(&order, &raw, 0, |e| e.mtime);
            logical = column(&order, &raw, 0, |e| if e.flags & DIR != 0 { 0 } else { e.logical });
            alloc = column(&order, &raw, 0, |e| if e.flags & DIR != 0 { 0 } else { e.alloc });
            flags = column(&order, &raw, DIR, |e| e.flags);
        }
        drop(raw);
        drop(order);

        // Children come after parents, so one backwards pass rolls everything up.
        let mut files = vec![0u32; n];
        for i in (1..n).rev() {
            let p = parent[i] as usize;
            if flags[i] & DIR != 0 {
                files[p] += files[i];
            } else {
                files[p] += 1;
                if flags[i] & EXTRA_LINK != 0 {
                    continue;
                }
            }
            logical[p] = logical[p].saturating_add(logical[i]);
            alloc[p] = alloc[p].saturating_add(alloc[i]);
        }
        let dirs = flags.par_iter().filter(|&&f| f & DIR != 0).count() as u64;
        let stats = Stats { files: files[0] as u64, dirs, orphans, ..Default::default() };
        Ok(Index {
            name_off,
            names,
            parent,
            first,
            count,
            mtime,
            logical: logical.into_iter().map(AtomicU64::new).collect(),
            alloc: alloc.into_iter().map(AtomicU64::new).collect(),
            files: files.into_iter().map(AtomicU32::new).collect(),
            flags: flags.into_iter().map(AtomicU8::new).collect(),
            stats,
        })
    }

    pub fn len(&self) -> usize {
        self.parent.len()
    }
    pub fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }
    fn name_bytes(&self, i: u32) -> &[u8] {
        &self.names[self.name_off[i as usize] as usize..self.name_off[i as usize + 1] as usize]
    }
    pub fn name(&self, i: u32) -> &str {
        std::str::from_utf8(self.name_bytes(i)).unwrap_or("?")
    }
    pub fn parent(&self, i: u32) -> u32 {
        self.parent[i as usize]
    }
    pub fn logical(&self, i: u32) -> u64 {
        self.logical[i as usize].load(Relaxed)
    }
    pub fn alloc(&self, i: u32) -> u64 {
        self.alloc[i as usize].load(Relaxed)
    }
    /// Number of files below a folder.
    pub fn files(&self, i: u32) -> u32 {
        self.files[i as usize].load(Relaxed)
    }
    pub fn mtime(&self, i: u32) -> u32 {
        self.mtime[i as usize]
    }
    pub fn flags(&self, i: u32) -> u8 {
        self.flags[i as usize].load(Relaxed)
    }
    pub fn is_dir(&self, i: u32) -> bool {
        self.flags(i) & DIR != 0
    }
    /// Direct children, including any since deleted (check `DELETED`).
    pub fn children(&self, i: u32) -> Range<u32> {
        let f = self.first[i as usize];
        f..f + self.count[i as usize]
    }
    pub fn memory(&self) -> usize {
        self.len() * (4 * 5 + 8 * 2 + 4 + 1) + self.names.len()
    }

    /// Full path, given that row 0 is named like `C:`.
    pub fn path(&self, i: u32) -> String {
        let mut chain = vec![i];
        while *chain.last().unwrap() != 0 {
            chain.push(self.parent(*chain.last().unwrap()));
        }
        if i == 0 {
            return format!("{}\\", self.name(0));
        }
        let parts: Vec<&str> = chain.iter().rev().map(|&c| self.name(c)).collect();
        parts.join("\\")
    }

    /// Finds the row for an absolute path on this drive.
    pub fn find(&self, path: &str) -> Option<u32> {
        let rest = path.get(self.name(0).len()..)?;
        let mut at = 0;
        for part in rest.split('\\').filter(|p| !p.is_empty()) {
            let live = |&c: &u32| self.flags(c) & DELETED == 0;
            at = self
                .children(at)
                .filter(live)
                .find(|&c| self.name(c) == part)
                .or_else(|| self.children(at).filter(live).find(|&c| same_name(self.name(c), part)))?;
        }
        Some(at)
    }

    /// Everything below `i` (not `i` itself), as one contiguous range per depth level.
    pub fn subtree(&self, i: u32) -> Vec<Range<u32>> {
        let mut levels = Vec::new();
        let mut level = self.children(i);
        while !level.is_empty() {
            let has_kids = |&c: &u32| self.count[c as usize] > 0;
            let next = match (level.clone().find(has_kids), level.clone().rev().find(has_kids)) {
                (Some(a), Some(b)) => self.children(a).start..self.children(b).end,
                _ => 0..0,
            };
            levels.push(level);
            level = next;
        }
        levels
    }

    /// Drops a deleted item from the totals without a rescan.
    pub fn mark_deleted(&self, i: u32) {
        if i == 0 || self.flags[i as usize].fetch_or(DELETED, Relaxed) & DELETED != 0 {
            return;
        }
        let dir = self.is_dir(i);
        let counted = self.flags(i) & EXTRA_LINK == 0;
        let (l, a) = if counted { (self.logical(i), self.alloc(i)) } else { (0, 0) };
        let f = if dir { self.files(i) } else { 1 };
        let mut p = i;
        while p != 0 {
            p = self.parent(p);
            let _ = self.logical[p as usize].try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(l)));
            let _ = self.alloc[p as usize].try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(a)));
            let _ = self.files[p as usize].try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(f)));
        }
        if dir {
            for level in self.subtree(i) {
                for c in level {
                    self.flags[c as usize].fetch_or(DELETED, Relaxed);
                }
            }
        }
    }

    /// The `n` biggest files below a folder, largest first.
    pub fn largest(&self, under: u32, n: usize) -> Vec<u32> {
        let wanted = |i: &u32| self.flags(*i) & (DIR | EXTRA_LINK | DELETED) == 0;
        let levels = self.subtree(under);
        let mut all: Vec<u32> = levels
            .into_par_iter()
            .flat_map(|r| r.into_par_iter())
            .filter(wanted)
            .fold(Vec::new, |mut v, i| {
                v.push(i);
                if v.len() >= 4 * n + 1024 {
                    self.keep_largest(&mut v, n);
                }
                v
            })
            .reduce(Vec::new, |mut a, b| {
                a.extend(b);
                self.keep_largest(&mut a, n);
                a
            });
        self.keep_largest(&mut all, n);
        all.sort_unstable_by_key(|&i| (std::cmp::Reverse(self.alloc(i)), i));
        all
    }

    fn keep_largest(&self, v: &mut Vec<u32>, n: usize) {
        if v.len() > n {
            v.select_nth_unstable_by_key(n, |&i| (std::cmp::Reverse(self.alloc(i)), i));
            v.truncate(n);
        }
    }

    /// Totals per lower-cased extension below a folder, largest first.
    pub fn by_extension(&self, under: u32) -> Vec<ExtTotal> {
        type Map = HashMap<String, (u64, u64, u64)>;
        let add = |m: &mut Map, k: &str, v: (u64, u64, u64)| {
            if let Some(t) = m.get_mut(k) {
                *t = (t.0 + v.0, t.1 + v.1, t.2 + v.2);
            } else {
                m.insert(k.to_owned(), v);
            }
        };
        let map = self
            .subtree(under)
            .into_par_iter()
            .flat_map(|r| r.into_par_iter())
            .filter(|&i| self.flags(i) & (DIR | EXTRA_LINK | DELETED) == 0)
            .fold(Map::new, |mut m, i| {
                let ext = extension(self.name(i));
                let v = (1, self.logical(i), self.alloc(i));
                if ext.bytes().any(|b| b.is_ascii_uppercase()) {
                    add(&mut m, &ext.to_ascii_lowercase(), v);
                } else {
                    add(&mut m, ext, v);
                }
                m
            })
            .reduce(Map::new, |a, b| {
                let (mut big, small) = if a.len() > b.len() { (a, b) } else { (b, a) };
                small.iter().for_each(|(k, v)| add(&mut big, k, *v));
                big
            });
        let mut v: Vec<ExtTotal> =
            map.into_iter().map(|(ext, (files, logical, alloc))| ExtTotal { ext, files, logical, alloc }).collect();
        v.sort_unstable_by(|a, b| b.alloc.cmp(&a.alloc).then_with(|| a.ext.cmp(&b.ext)));
        v
    }

    /// Everything below `under` matching the query, in no particular order.
    pub fn search(&self, under: u32, q: &Query) -> Vec<u32> {
        const BLOCK: u32 = 1 << 15;
        let blocks: Vec<Range<u32>> = self
            .subtree(under)
            .into_iter()
            .flat_map(|r| (r.start..r.end).step_by(BLOCK as usize).map(move |s| s..(s + BLOCK).min(r.end)))
            .collect();
        blocks
            .into_par_iter()
            .flat_map_iter(|b| {
                let mut hits = Vec::new();
                match q.needle() {
                    Some(needle) => self.scan_names(b, needle, |i| {
                        if q.matches(self, i) {
                            hits.push(i)
                        }
                    }),
                    None => hits.extend(b.filter(|&i| q.matches(self, i))),
                }
                hits
            })
            .collect()
    }

    /// Sweeps the raw name bytes of a block for an ASCII needle, rather than visiting each name.
    fn scan_names(&self, block: Range<u32>, needle: &[u8], mut hit: impl FnMut(u32)) {
        let offs = &self.name_off[block.start as usize..=block.end as usize];
        let hay = &self.names[..*offs.last().unwrap() as usize];
        let (lo, up) = (needle[0], needle[0].to_ascii_uppercase());
        let mut at = offs[0] as usize;
        let mut row = 0;
        while let Some(p) = memchr::memchr2(lo, up, &hay[at..]) {
            let pos = at + p;
            let end = pos + needle.len();
            if end <= hay.len() && hay[pos..end].eq_ignore_ascii_case(needle) {
                while offs[row + 1] as usize <= pos {
                    row += 1;
                }
                let row_end = offs[row + 1] as usize;
                if end <= row_end {
                    hit(block.start + row as u32);
                    at = row_end;
                    continue;
                }
            }
            at = pos + 1;
        }
    }

    // ---- moving an index between the elevated helper and the window ----

    pub fn write_to(&self, w: &mut impl Write) -> io::Result<()> {
        let s = self.stats;
        for v in [self.len() as u64, self.names.len() as u64, s.files, s.dirs, s.unreadable, s.orphans, s.millis, s.from_mft] {
            w.write_all(&v.to_le_bytes())?;
        }
        w.write_all(&self.names)?;
        for c in [&self.name_off, &self.parent, &self.first, &self.count, &self.mtime] {
            w.write_all(bytes(c))?;
        }
        w.write_all(bytes(&self.files))?;
        w.write_all(bytes(&self.logical))?;
        w.write_all(bytes(&self.alloc))?;
        w.write_all(bytes(&self.flags))
    }

    pub fn read_from(r: &mut impl Read) -> io::Result<Index> {
        let mut h = [0u64; 8];
        r.read_exact(bytes_mut(&mut h))?;
        let (n, name_len) = (h[0] as usize, h[1] as usize);
        if n == 0 || n >= NONE as usize || name_len > u32::MAX as usize {
            return Err(io::Error::other("bad index header"));
        }
        fn col<T: Pod>(r: &mut impl Read, n: usize) -> io::Result<Vec<T>> {
            let mut v = Vec::with_capacity(n);
            v.resize_with(n, T::default);
            r.read_exact(bytes_mut(&mut v))?;
            Ok(v)
        }
        let ix = Index {
            names: col(r, name_len)?,
            name_off: col(r, n + 1)?,
            parent: col(r, n)?,
            first: col(r, n)?,
            count: col(r, n)?,
            mtime: col(r, n)?,
            files: col(r, n)?,
            logical: col(r, n)?,
            alloc: col(r, n)?,
            flags: col(r, n)?,
            stats: Stats { files: h[2], dirs: h[3], unreadable: h[4], orphans: h[5], millis: h[6], from_mft: h[7] },
        };
        ix.validate().map_err(io::Error::other)?;
        Ok(ix)
    }

    /// Checks the structural rules the rest of this file relies on.
    pub fn validate(&self) -> Result<(), &'static str> {
        let n = self.len();
        if self.name_off.windows(2).any(|w| w[0] > w[1]) || self.name_off[n] as usize != self.names.len() {
            return Err("bad name offsets");
        }
        if (1..n).into_par_iter().any(|i| self.parent[i] as usize >= i) || self.parent[0] != 0 {
            return Err("bad parents");
        }
        if (0..n).into_par_iter().any(|i| {
            let (f, c) = (self.first[i] as usize, self.count[i] as usize);
            c > 0 && (f <= i || f + c > n)
        }) {
            return Err("bad children");
        }
        Ok(())
    }
}

pub struct ExtTotal {
    pub ext: String,
    pub files: u64,
    pub logical: u64,
    pub alloc: u64,
}

pub fn extension(name: &str) -> &str {
    match name.rfind('.') {
        // Long "extensions" are almost always just names with a dot in them.
        Some(p) if p > 0 && name.len() - p <= 13 => &name[p + 1..],
        _ => "",
    }
}

pub fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || (!(a.is_ascii() && b.is_ascii()) && a.to_lowercase() == b.to_lowercase())
}

/// A parsed search. Terms are separated by spaces and must all match:
/// `text`, `*.wildcard?`, `ext:mp4`, `>1gb`, `<10kb`.
#[derive(Default, Debug)]
pub struct Query {
    text: Vec<String>,
    globs: Vec<String>,
    exts: Vec<String>,
    min: Option<u64>,
    max: Option<u64>,
}

impl Query {
    pub fn parse(s: &str) -> Query {
        let mut q = Query::default();
        for t in s.to_lowercase().split_whitespace() {
            if let Some(v) = t.strip_prefix('>').and_then(parse_size) {
                q.min = Some(v);
            } else if let Some(v) = t.strip_prefix('<').and_then(parse_size) {
                q.max = Some(v);
            } else if let Some(e) = t.strip_prefix("ext:") {
                q.exts.extend(e.split(',').map(|e| e.trim_start_matches('.').to_owned()));
            } else if t.contains(['*', '?']) {
                q.globs.push(t.to_owned());
            } else {
                q.text.push(t.to_owned());
            }
        }
        // The longest term rules out the most names, so look for it first.
        q.text.sort_by_key(|t| std::cmp::Reverse(t.len()));
        q
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.globs.is_empty() && self.exts.is_empty() && self.min.is_none() && self.max.is_none()
    }

    fn needle(&self) -> Option<&[u8]> {
        self.text.first().filter(|t| t.is_ascii()).map(|t| t.as_bytes())
    }

    fn matches(&self, ix: &Index, i: u32) -> bool {
        let flags = ix.flags(i);
        if flags & DELETED != 0 {
            return false;
        }
        if self.min.is_some() || self.max.is_some() || !self.exts.is_empty() {
            let size = ix.alloc(i).max(ix.logical(i));
            if flags & DIR != 0 || size < self.min.unwrap_or(0) || size > self.max.unwrap_or(u64::MAX) {
                return false;
            }
        }
        let name = ix.name(i);
        (self.exts.is_empty() || self.exts.iter().any(|e| extension(name).eq_ignore_ascii_case(e)))
            && self.text.iter().all(|t| contains_ci(name, t))
            && (self.globs.is_empty() || {
                let lower = name.to_lowercase();
                self.globs.iter().all(|g| glob(g.as_bytes(), lower.as_bytes()))
            })
    }
}

fn contains_ci(name: &str, lower: &str) -> bool {
    if lower.is_ascii() {
        let (h, n) = (name.as_bytes(), lower.as_bytes());
        h.len() >= n.len() && h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
    } else {
        name.to_lowercase().contains(lower)
    }
}

fn glob(pat: &[u8], s: &[u8]) -> bool {
    let (mut p, mut i, mut star) = (0, 0, None);
    while i < s.len() {
        if p < pat.len() && pat[p] == b'*' {
            star = Some((p, i));
            p += 1;
        } else if p < pat.len() && (pat[p] == b'?' || pat[p] == s[i]) {
            p += 1;
            i += 1;
        } else if let Some((sp, si)) = star {
            p = sp + 1;
            i = si + 1;
            star = Some((sp, si + 1));
        } else {
            return false;
        }
    }
    pat[p..].iter().all(|&c| c == b'*')
}

pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim().to_lowercase();
    let digits = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    let n: f64 = s[..digits].parse().ok()?;
    let mult = match s[digits..].trim_end_matches('b') {
        "" => 1u64,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        "t" => 1 << 40,
        _ => return None,
    };
    Some((n * mult as f64) as u64)
}

/// Seconds since 1970 from a Windows FILETIME; 0 means unknown.
pub fn unix_time(filetime: i64) -> u32 {
    (filetime / 10_000_000 - 11_644_473_600).clamp(0, u32::MAX as i64) as u32
}

/// Plain number types that are valid for any bit pattern and have no padding.
///
/// # Safety
/// Only implement for such types; `bytes` and `bytes_mut` reinterpret them as raw memory.
unsafe trait Pod: Default {}
unsafe impl Pod for u8 {}
unsafe impl Pod for u32 {}
unsafe impl Pod for u64 {}
unsafe impl Pod for AtomicU8 {}
unsafe impl Pod for AtomicU32 {}
unsafe impl Pod for AtomicU64 {}

fn bytes<T: Pod>(v: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), size_of_val(v)) }
}
fn bytes_mut<T: Pod>(v: &mut [T]) -> &mut [u8] {
    unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast(), size_of_val(v)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C:\ { docs { a.txt 10, sub { big.MP4 1000, link(extra) 1000 } }, b.txt 5, empty {} }
    fn sample() -> Index {
        let mut c = Chunk::default();
        let mut add = |key, parent, name: &str, size, flags| {
            let (name_off, name_len) = c.push_name(name.encode_utf16());
            c.entries.push(RawEntry { logical: size, alloc: size * 2, key, parent, name_off, mtime: 7, name_len, flags });
        };
        // Deliberately out of order: children before parents.
        add(0, 30, "big.MP4", 1000, 0);
        add(0, 30, "link.mp4", 1000, EXTRA_LINK);
        add(30, 20, "sub", 0, DIR);
        add(20, 5, "docs", 0, DIR);
        add(5, 5, ".", 0, DIR);
        add(0, 20, "a.txt", 10, 0);
        add(0, 5, "b.txt", 5, 0);
        add(40, 5, "empty", 0, DIR);
        add(0, 99, "orphan", 1, 0);
        add(0, 5, "Überraschung.txt", 1, 0);
        Index::build(vec![c], 5, "C:").unwrap()
    }

    fn names(ix: &Index, mut v: Vec<u32>) -> Vec<String> {
        v.sort();
        v.into_iter().map(|i| ix.name(i).to_owned()).collect()
    }

    #[test]
    fn totals_and_paths() {
        let ix = sample();
        ix.validate().unwrap();
        assert_eq!(ix.logical(0), 1016);
        assert_eq!(ix.alloc(0), 2032);
        assert_eq!((ix.stats.files, ix.stats.dirs, ix.stats.orphans), (5, 4, 1));
        let sub = ix.find(r"C:\DOCS\sub").unwrap();
        assert_eq!((ix.logical(sub), ix.files(sub)), (1000, 2));
        assert_eq!(ix.path(sub), r"C:\docs\sub");
        assert_eq!(ix.path(0), r"C:\");
        assert_eq!(ix.find(r"C:\"), Some(0));
        assert_eq!(ix.find(r"C:\nope"), None);
    }

    /// Folder keys handed out back to back, visited in an order unlike their numbering.
    #[test]
    fn neighbouring_keys_keep_their_own_children() {
        let mut c = Chunk::default();
        let parents = [0, 4, 4, 5, 0, 0, 2, 1];
        for k in 1..8u32 {
            for (name, key, parent, flags) in [(format!("d{k}"), k, parents[k as usize], DIR), (format!("f{k}"), 0, k, 0)] {
                let (name_off, name_len) = c.push_name(name.encode_utf16());
                c.entries.push(RawEntry { logical: 1 << k, alloc: 0, key, parent, name_off, mtime: 0, name_len, flags });
            }
        }
        let ix = Index::build(vec![c], 0, "C:").unwrap();
        ix.validate().unwrap();
        assert_eq!((ix.len(), ix.stats.files, ix.stats.orphans), (15, 7, 0));
        // Every folder d<k> holds f<k> plus the folders that name it as parent.
        assert_eq!(ix.logical(0), 0b1111_1110);
        assert_eq!(ix.logical(ix.find(r"C:\d4").unwrap()), 1 << 4 | 1 << 1 | 1 << 2 | 1 << 6 | 1 << 7);
        assert_eq!(ix.logical(ix.find(r"C:\d5\d3").unwrap()), 1 << 3);
    }

    #[test]
    fn subtree_stays_inside_the_folder() {
        let ix = sample();
        let docs = ix.find(r"C:\docs").unwrap();
        let all: Vec<u32> = ix.subtree(docs).into_iter().flatten().collect();
        assert_eq!(names(&ix, all), ["sub", "a.txt", "big.MP4", "link.mp4"]);
    }

    #[test]
    fn searching() {
        let ix = sample();
        let find = |s: &str| names(&ix, ix.search(0, &Query::parse(s)));
        assert_eq!(find("BIG"), ["big.MP4"]);
        assert_eq!(find("txt"), ["b.txt", "Überraschung.txt", "a.txt"]);
        assert_eq!(find("*.txt a"), ["Überraschung.txt", "a.txt"]);
        assert_eq!(find("überr"), ["Überraschung.txt"]);
        assert_eq!(find("ext:mp4 >1kb"), ["big.MP4", "link.mp4"]);
        assert_eq!(find("ext:mp4 >1gb"), Vec::<String>::new());
        // Must not match across the boundary between two neighbouring names.
        assert_eq!(find("mp4link"), Vec::<String>::new());
    }

    #[test]
    fn largest_and_types() {
        let ix = sample();
        assert_eq!(ix.largest(0, 2).iter().map(|&i| ix.name(i)).collect::<Vec<_>>(), ["big.MP4", "a.txt"]);
        let t = ix.by_extension(0);
        assert_eq!((t[0].ext.as_str(), t[0].files, t[0].logical), ("mp4", 1, 1000));
        assert_eq!((t[1].ext.as_str(), t[1].files), ("txt", 3));
    }

    #[test]
    fn deleting_updates_ancestors() {
        let ix = sample();
        ix.mark_deleted(ix.find(r"C:\docs\sub").unwrap());
        assert_eq!((ix.logical(0), ix.files(0)), (16, 3));
        assert!(ix.search(0, &Query::parse("big")).is_empty());
        assert_eq!(ix.find(r"C:\docs\sub"), None);
        let b = ix.find(r"C:\b.txt").unwrap();
        ix.mark_deleted(b);
        ix.mark_deleted(b);
        assert_eq!(ix.logical(0), 11);
    }

    #[test]
    fn round_trip_and_rejects_garbage() {
        let ix = sample();
        let mut buf = Vec::new();
        ix.write_to(&mut buf).unwrap();
        let back = Index::read_from(&mut buf.as_slice()).unwrap();
        assert_eq!((back.logical(0), back.path(5), back.stats), (ix.logical(0), ix.path(5), ix.stats));
        let parents = 64 + ix.names.len() + 4 * (ix.len() + 1);
        buf[parents + 4] = 200;
        assert!(Index::read_from(&mut buf.as_slice()).is_err());
    }

    #[test]
    fn empty_drive() {
        let ix = Index::build(vec![], 0, "X:").unwrap();
        assert_eq!((ix.len(), ix.alloc(0)), (1, 0));
        assert!(ix.subtree(0).is_empty() && ix.largest(0, 5).is_empty());
    }
}
