//! Listing folders, and the folder-walking scanner used when the MFT is out of reach
//! (no administrator rights, network shares, exFAT sticks).

use crate::index::*;
use crate::mft::attr_flags;
use crate::win::{is_remote, verbatim, wide};
use rayon::prelude::*;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};
use std::time::Instant;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::core::PCWSTR;

#[derive(Default)]
pub struct Progress {
    /// Bytes of the file table read so far, out of `total`. Both stay 0 for a folder walk.
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub items: AtomicU64,
}

/// One item as reported by the filesystem.
pub struct Found<'a> {
    pub name: &'a [u16],
    pub attrs: u32,
    pub logical: u64,
    pub alloc: u64,
    pub mtime: u32,
    pub id: u64,
    /// Reparse tag, when the item is a reparse point.
    pub tag: u32,
}

impl Found<'_> {
    pub fn flags(&self) -> u8 {
        let mut f = attr_flags(self.attrs) & !LINK;
        if self.attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
            f |= DIR;
        }
        // Only real redirects count as links; OneDrive folders are reparse points too.
        const NAME_SURROGATE: u32 = 0x2000_0000;
        if self.attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 && self.tag & NAME_SURROGATE != 0 {
            f |= LINK;
        }
        f
    }
}

/// Reusable listing buffer. Bigger than this made no measurable difference.
pub struct DirBuf(Vec<u64>);
impl Default for DirBuf {
    fn default() -> Self {
        DirBuf(vec![0; 64 * 1024 / 8])
    }
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { _ = CloseHandle(self.0) }
    }
}

/// Calls `each` for every item in a folder.
pub fn list_dir(path: &str, buf: &mut DirBuf, mut each: impl FnMut(Found)) -> Result<(), String> {
    let path = verbatim(path);
    let name = wide(&path);
    let h = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .map(Handle)
    .map_err(|e| e.message())?;
    let mut first = true;
    loop {
        // Not FileIdBothDirectoryInfo: that one also looks up 8.3 short names, which takes over
        // 15 seconds for C:\Windows\WinSxS\Manifests alone.
        let size = size_of_val(&buf.0[..]);
        let r = unsafe {
            GetFileInformationByHandleEx(h.0, FileIdExtdDirectoryInfo, buf.0.as_mut_ptr().cast(), size as u32)
        };
        if let Err(e) = r {
            return match e.code() {
                c if c == ERROR_NO_MORE_FILES.to_hresult() => Ok(()),
                // Some network filesystems do not support this query.
                c if first && c != ERROR_ACCESS_DENIED.to_hresult() => list_dir_simple(&path, each),
                _ => Err(e.message()),
            };
        }
        first = false;
        let mut at = 0;
        loop {
            // The kernel fills the buffer with 8-byte-aligned, in-bounds records.
            let (info, name) = unsafe {
                let p = buf.0.as_ptr().cast::<u8>().add(at).cast::<FILE_ID_EXTD_DIR_INFO>();
                let name = (&raw const (*p).FileName).cast::<u16>();
                (&*p, std::slice::from_raw_parts(name, (*p).FileNameLength as usize / 2))
            };
            if !is_dots(name) {
                each(Found {
                    name,
                    attrs: info.FileAttributes,
                    logical: info.EndOfFile as u64,
                    alloc: info.AllocationSize as u64,
                    mtime: unix_time(info.LastWriteTime),
                    id: u64::from_le_bytes(info.FileId.Identifier[..8].try_into().unwrap()),
                    tag: info.ReparsePointTag,
                });
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            at += info.NextEntryOffset as usize;
        }
    }
}

fn is_dots(n: &[u16]) -> bool {
    const DOT: u16 = b'.' as u16;
    n == [DOT] || n == [DOT, DOT]
}

fn list_dir_simple(path: &str, mut each: impl FnMut(Found)) -> Result<(), String> {
    for e in std::fs::read_dir(path).map_err(|e| e.to_string())?.flatten() {
        let Ok(m) = e.metadata() else { continue };
        let name: Vec<u16> = e.file_name().encode_wide().collect();
        each(Found {
            name: &name,
            attrs: m.file_attributes(),
            logical: m.file_size(),
            alloc: m.file_size(),
            mtime: unix_time(m.last_write_time() as i64),
            id: 0,
            tag: if m.file_type().is_symlink() { u32::MAX } else { 0 },
        });
    }
    Ok(())
}

struct Queue {
    jobs: Mutex<(Vec<(String, u32)>, usize)>, // waiting folders, and how many are being read
    wake: Condvar,
}

/// Scans everything under `root` by listing folders on many threads at once.
pub fn walk(root: &str, label: &str, progress: &Progress, cancel: &AtomicBool) -> Result<Index, String> {
    let cores = std::thread::available_parallelism().map_or(8, |n| n.get());
    // Locally, past about 16 threads they mostly wait on each other inside the kernel.
    let threads = if is_remote(root) { REMOTE_THREADS } else { cores.clamp(4, 16) };
    walk_with(threads, root, label, progress, cancel)
}

/// Over a network nearly all the time goes on waiting for replies, so wait for many at once.
const REMOTE_THREADS: usize = 32;

pub fn walk_with(threads: usize, root: &str, label: &str, progress: &Progress, cancel: &AtomicBool) -> Result<Index, String> {
    let t0 = Instant::now();
    let root = root.trim_end_matches('\\').to_owned() + "\\";
    list_dir(&root, &mut DirBuf::default(), |_| ())?;
    let q = Queue { jobs: Mutex::new((vec![(root, 0)], 0)), wake: Condvar::new() };
    let next_key = AtomicU32::new(1);
    let unreadable = AtomicU64::new(0);
    let parts: Vec<(Chunk, Vec<u64>)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| s.spawn(|| walk_worker(&q, &next_key, &unreadable, progress, cancel)))
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    if cancel.load(Relaxed) {
        return Err("cancelled".into());
    }
    let mut chunks = Vec::new();
    let mut ids = Vec::new();
    for (c, i) in parts {
        chunks.push(c);
        ids.push(i);
    }
    // File servers often reuse ids between shared volumes, which would hide real files.
    if !is_remote(label) {
        flag_hard_links(&mut chunks, &ids);
    }
    let mut ix = Index::build(chunks, 0, label)?;
    ix.stats.millis = t0.elapsed().as_millis() as u64;
    ix.stats.unreadable = unreadable.into_inner();
    Ok(ix)
}

fn walk_worker(q: &Queue, next_key: &AtomicU32, unreadable: &AtomicU64, progress: &Progress, cancel: &AtomicBool) -> (Chunk, Vec<u64>) {
    let mut chunk = Chunk::default();
    let mut ids = Vec::new();
    let mut buf = DirBuf::default();
    let mut found: Vec<(String, u32)> = Vec::new();
    loop {
        let (path, key) = {
            let mut g = q.jobs.lock().unwrap();
            loop {
                if cancel.load(Relaxed) {
                    q.wake.notify_all();
                    return (chunk, ids);
                }
                if let Some(j) = g.0.pop() {
                    g.1 += 1;
                    break j;
                }
                if g.1 == 0 {
                    q.wake.notify_all();
                    return (chunk, ids);
                }
                g = q.wake.wait(g).unwrap();
            }
        };
        let before = chunk.entries.len();
        let r = list_dir(&path, &mut buf, |f| {
            let flags = f.flags();
            let (name_off, name_len) = chunk.push_name(f.name.iter().copied());
            let mut my_key = 0;
            if flags & DIR != 0 {
                my_key = next_key.fetch_add(1, Relaxed);
                // Never follow junctions and symlinks: they lead to loops and double counting.
                if flags & LINK == 0 {
                    let name = String::from_utf16_lossy(f.name);
                    found.push((format!("{path}{name}\\"), my_key));
                }
            }
            chunk.entries.push(RawEntry {
                logical: f.logical,
                alloc: f.alloc,
                key: my_key,
                parent: key,
                name_off,
                mtime: f.mtime,
                name_len,
                flags,
            });
            ids.push(if flags & DIR == 0 { f.id } else { 0 });
        });
        if r.is_err() {
            unreadable.fetch_add(1, Relaxed);
        }
        progress.items.fetch_add((chunk.entries.len() - before) as u64, Relaxed);
        let mut g = q.jobs.lock().unwrap();
        g.1 -= 1;
        let n = found.len();
        g.0.append(&mut found);
        let finished = g.1 == 0 && g.0.is_empty();
        drop(g);
        if finished || n > 2 {
            q.wake.notify_all();
        } else {
            (0..n).for_each(|_| q.wake.notify_one());
        }
    }
}

/// Files reached under several names share a file id; count only the first of each.
fn flag_hard_links(chunks: &mut [Chunk], ids: &[Vec<u64>]) {
    let mut all: Vec<(u64, u32, u32)> = ids
        .par_iter()
        .enumerate()
        .flat_map_iter(|(c, v)| v.iter().enumerate().filter(|(_, id)| **id != 0).map(move |(i, &id)| (id, c as u32, i as u32)))
        .collect();
    all.par_sort_unstable();
    for w in all.windows(2) {
        if w[0].0 == w[1].0 {
            chunks[w[1].1 as usize].entries[w[1].2 as usize].flags |= EXTRA_LINK;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn walks_a_real_folder() {
        let dir = std::env::temp_dir().join(format!("skim-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let deep = dir.join("a").join("ü日本 dir");
        fs::create_dir_all(&deep).unwrap();
        fs::write(dir.join("one.bin"), vec![1; 10_000]).unwrap();
        fs::write(deep.join("two.txt"), b"hi").unwrap();
        fs::hard_link(dir.join("one.bin"), deep.join("again.bin")).unwrap();
        // Enough files to need several listing calls.
        let many = dir.join("many");
        fs::create_dir(&many).unwrap();
        for i in 0..3000 {
            fs::write(many.join(format!("{i}-{}", "x".repeat(60))), b"").unwrap();
        }
        // A path far beyond 260 characters.
        let mut long = verbatim(dir.to_str().unwrap());
        for _ in 0..3 {
            long = format!("{long}\\{}", "d".repeat(150));
        }
        fs::create_dir_all(&long).unwrap();
        fs::write(format!("{long}\\end.txt"), b"1234").unwrap();

        let root = dir.to_str().unwrap();
        let ix = walk(root, root, &Progress::default(), &AtomicBool::new(false)).unwrap();
        ix.validate().unwrap();
        assert_eq!(ix.stats.files, 3004);
        assert_eq!(ix.logical(0), 10_006);
        assert_eq!(ix.stats.unreadable, 0);
        let hit = ix.search(0, &Query::parse("end.txt"));
        assert_eq!(verbatim(&ix.path(hit[0])), format!("{long}\\end.txt"));
        fs::remove_dir_all(verbatim(root)).unwrap();
    }

    #[test]
    fn missing_folder_is_an_error() {
        assert!(walk(r"C:\definitely\not\here", "x", &Progress::default(), &AtomicBool::new(false)).is_err());
    }
}
