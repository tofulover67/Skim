//! Reads every file on an NTFS volume straight from its Master File Table.
//!
//! The MFT is one table with a record per file. Reading it is mostly sequential I/O, instead of
//! one open-and-list round trip per folder. Needs administrator rights, and only ever reads.

use crate::index::*;
use crate::scan::Progress;
use crate::win::wide;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::*;
use windows::Win32::System::Ioctl::*;
use windows::core::PCWSTR;

const ROOT_RECORD: u32 = 5;
const READ_SIZE: usize = 4 << 20;
const READERS: usize = 8;

struct Volume(HANDLE);
unsafe impl Send for Volume {}
impl Drop for Volume {
    fn drop(&mut self) {
        unsafe { _ = CloseHandle(self.0) }
    }
}

impl Volume {
    /// Unbuffered, so a rescan sees the disk rather than a stale cached copy.
    fn open(letter: char) -> Result<Volume, String> {
        let path = wide(format!(r"\\.\{letter}:"));
        unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_NO_BUFFERING,
                None,
            )
        }
        .map(Volume)
        .map_err(|e| format!("cannot open {letter}: for reading: {}", e.message()))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            let mut o = OVERLAPPED::default();
            o.Anonymous.Anonymous.Offset = at as u32;
            o.Anonymous.Anonymous.OffsetHigh = (at >> 32) as u32;
            let mut got = 0;
            unsafe { ReadFile(self.0, Some(&mut buf[done..]), Some(&mut got), Some(&mut o)) }
                .map_err(|e| format!("read failed at {at}: {}", e.message()))?;
            if got == 0 {
                return Err(format!("unexpected end of volume at {at}"));
            }
            done += got as usize;
        }
        Ok(())
    }
}

/// Sector-aligned memory, which unbuffered reads require.
struct AlignedBuf {
    pages: Vec<Page>,
    len: usize,
}
#[derive(Clone)]
#[repr(C, align(4096))]
struct Page([u8; 4096]);
impl AlignedBuf {
    fn new(len: usize) -> AlignedBuf {
        AlignedBuf { pages: vec![Page([0; 4096]); len.div_ceil(4096)], len }
    }
    fn slice(&mut self) -> &mut [u8] {
        // Pages are plain bytes laid end to end, and there are enough of them for `len`.
        unsafe { std::slice::from_raw_parts_mut(self.pages.as_mut_ptr().cast(), self.len) }
    }
}

/// A stretch of the MFT: `len` bytes at `file` within the table live at `disk` on the volume.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Extent {
    file: u64,
    disk: u64,
    len: u64,
}

fn read_table(v: &Volume, extents: &[Extent], mut at: u64, mut buf: &mut [u8]) -> Result<(), String> {
    while !buf.is_empty() {
        let e = extents
            .iter()
            .find(|e| at >= e.file && at < e.file + e.len)
            .ok_or("the file table has a hole in it")?;
        let n = (e.file + e.len - at).min(buf.len() as u64) as usize;
        let (head, tail) = buf.split_at_mut(n);
        v.read_at(e.disk + (at - e.file), head)?;
        at += n as u64;
        buf = tail;
    }
    Ok(())
}

pub fn scan(letter: char, progress: &Progress, cancel: &AtomicBool) -> Result<Index, String> {
    let t0 = Instant::now();
    let vol = Volume::open(letter)?;
    let mut d = NTFS_VOLUME_DATA_BUFFER::default();
    unsafe {
        DeviceIoControl(
            vol.0,
            FSCTL_GET_NTFS_VOLUME_DATA,
            None,
            0,
            Some((&raw mut d).cast()),
            size_of_val(&d) as u32,
            None,
            None,
        )
    }
    .map_err(|e| format!("{letter}: is not an NTFS drive: {}", e.message()))?;

    let rec = d.BytesPerFileRecordSegment as usize;
    let cluster = d.BytesPerCluster as u64;
    let table_len = d.MftValidDataLength as u64 / rec as u64 * rec as u64;
    if !(512..=65536).contains(&rec) || !rec.is_power_of_two() || table_len == 0 {
        return Err("unexpected NTFS layout".into());
    }
    if table_len / rec as u64 >= NONE as u64 {
        return Err("too many files for the index".into());
    }
    let extents = table_extents(&vol, d.MftStartLcn as u64 * cluster, rec, cluster, table_len)?;

    progress.total.store(table_len, Relaxed);
    let pieces = table_len.div_ceil(READ_SIZE as u64) as usize;
    let next = AtomicUsize::new(0);
    let results: Vec<Result<Parsed, String>> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..READERS.min(pieces))
            .map(|_| {
                s.spawn(|| {
                    let vol = Volume::open(letter)?;
                    let mut buf = AlignedBuf::new(READ_SIZE);
                    let mut out = Parsed::default();
                    loop {
                        let p = next.fetch_add(1, Relaxed);
                        if p >= pieces {
                            return Ok(out);
                        }
                        if cancel.load(Relaxed) {
                            return Err("cancelled".into());
                        }
                        let at = p as u64 * READ_SIZE as u64;
                        let len = (table_len - at).min(READ_SIZE as u64) as usize;
                        // Round up so the final short read is still whole sectors.
                        let buf = &mut buf.slice()[..len];
                        read_table(&vol, &extents, at, buf)?;
                        let before = out.chunk.entries.len();
                        for (i, r) in buf.chunks_exact_mut(rec).enumerate() {
                            parse_record(r, (at / rec as u64) as u32 + i as u32, &mut out);
                        }
                        progress.done.fetch_add(len as u64, Relaxed);
                        progress.items.fetch_add((out.chunk.entries.len() - before) as u64, Relaxed);
                    }
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap_or_else(|_| Err("a scan thread crashed".into()))).collect()
    });
    let parsed = results.into_iter().collect::<Result<Vec<_>, _>>()?;
    let chunks = resolve_split_records(parsed);
    let mut ix = Index::build(chunks, ROOT_RECORD, &format!("{letter}:"))?;
    ix.stats.millis = t0.elapsed().as_millis() as u64;
    ix.stats.from_mft = 1;
    Ok(ix)
}

/// Works out where the (usually fragmented) MFT itself sits on disk, from its own first record.
fn table_extents(vol: &Volume, start: u64, rec: usize, cluster: u64, need: u64) -> Result<Vec<Extent>, String> {
    let mut page = AlignedBuf::new(rec.max(4096));
    vol.read_at(start, page.slice())?;
    let r = &mut page.slice()[..rec];
    if !fix_up(r) {
        return Err("the first file table record is damaged".into());
    }
    let mut extents = Vec::new();
    let mut list: Option<Vec<u8>> = None;
    let mut list_extents = None;
    for a in attributes(r) {
        match a.kind {
            0x80 if a.unnamed() => decode_runs(a, cluster, &mut extents).ok_or("bad file table layout")?,
            0x20 => match a.resident() {
                Some(v) => list = Some(v.to_vec()),
                None => {
                    let mut e = Vec::new();
                    decode_runs(a, cluster, &mut e).ok_or("bad attribute list")?;
                    list_extents = Some((e, a.u64(0x30).unwrap_or(0)));
                }
            },
            _ => {}
        }
    }
    let covered = |e: &[Extent]| e.iter().map(|e| e.len).sum::<u64>();
    if covered(&extents) < need {
        // Very fragmented: the rest of the layout is spread over further records.
        if let Some((e, len)) = list_extents {
            let len = len.min(covered(&e)) as usize;
            let mut b = AlignedBuf::new(len.next_multiple_of(4096));
            read_table(vol, &e, 0, b.slice())?;
            list = Some(b.slice()[..len].to_vec());
        }
        let list = list.ok_or("the file table layout is incomplete")?;
        for number in list_data_records(&list) {
            let at = number as u64 * rec as u64;
            let mut page = AlignedBuf::new(rec.max(4096));
            let size = page.slice().len() as u64;
            read_table(vol, &extents, at / size * size, page.slice())?;
            let r = &mut page.slice()[(at % size) as usize..][..rec];
            if !fix_up(r) {
                return Err("a file table record is damaged".into());
            }
            for a in attributes(r).filter(|a| a.kind == 0x80 && a.unnamed()) {
                decode_runs(a, cluster, &mut extents).ok_or("bad file table layout")?;
            }
        }
    }
    if covered(&extents) < need {
        return Err("the file table layout is incomplete".into());
    }
    Ok(extents)
}

/// Records, other than record 0, that hold more of the unnamed $DATA attribute, in order.
fn list_data_records(list: &[u8]) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    let mut at = 0;
    while let (Some(kind), Some(len)) = (get32(list, at), get16(list, at + 4)) {
        if len < 0x1A {
            break;
        }
        let named = list.get(at + 6).is_some_and(|&n| n != 0);
        if let (0x80, false, Some(number)) = (kind, named, get32(list, at + 0x10))
            && number != 0
            && !out.contains(&number)
        {
            out.push(number);
        }
        at += len as usize;
    }
    out
}

fn get16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn get32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn get64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Undoes NTFS's torn-write protection: the last two bytes of each 512-byte stride are swapped
/// for a check value, with the originals kept in the header. False if the record is not valid.
fn fix_up(r: &mut [u8]) -> bool {
    if r.get(..4) != Some(b"FILE") {
        return false;
    }
    let (Some(at), Some(n)) = (get16(r, 4), get16(r, 6)) else { return false };
    let at = at as usize;
    let Some(check) = get16(r, at) else { return false };
    for i in 1..n as usize {
        let end = i * 512;
        let (Some(original), Some(found)) = (get16(r, at + 2 * i), get16(r, end - 2)) else { return false };
        if found != check {
            return false;
        }
        r[end - 2..end].copy_from_slice(&original.to_le_bytes());
    }
    true
}

#[derive(Clone, Copy)]
struct Attr<'a> {
    kind: u32,
    data: &'a [u8],
}

impl<'a> Attr<'a> {
    fn u64(&self, at: usize) -> Option<u64> {
        get64(self.data, at)
    }
    fn unnamed(&self) -> bool {
        self.data[9] == 0
    }
    fn resident(&self) -> Option<&'a [u8]> {
        if self.data[8] != 0 {
            return None;
        }
        let (len, off) = (get32(self.data, 0x10)? as usize, get16(self.data, 0x14)? as usize);
        self.data.get(off..off.checked_add(len)?)
    }
}

fn attributes(r: &[u8]) -> impl Iterator<Item = Attr<'_>> {
    let used = (get32(r, 0x18).unwrap_or(0) as usize).min(r.len());
    let mut at = get16(r, 0x14).unwrap_or(0) as usize;
    std::iter::from_fn(move || {
        let kind = get32(&r[..used], at)?;
        let len = get32(&r[..used], at + 4)? as usize;
        if kind == u32::MAX || len < 0x18 {
            return None;
        }
        let data = r[..used].get(at..at.checked_add(len)?)?;
        at += len;
        Some(Attr { kind, data })
    })
}

/// Expands a non-resident attribute's packed cluster runs, appending to `out`.
fn decode_runs(a: Attr, cluster: u64, out: &mut Vec<Extent>) -> Option<()> {
    let mut vcn = a.u64(0x10)?;
    let mut at = get16(a.data, 0x20)? as usize;
    let mut lcn = 0i64;
    loop {
        let head = *a.data.get(at)?;
        if head == 0 {
            return Some(());
        }
        let (len_size, off_size) = ((head & 15) as usize, (head >> 4) as usize);
        if len_size == 0 || len_size > 8 || off_size > 8 {
            return None;
        }
        let field = |at: usize, n: usize| -> Option<[u8; 8]> {
            let mut b = [0; 8];
            b[..n].copy_from_slice(a.data.get(at..at + n)?);
            Some(b)
        };
        let len = u64::from_le_bytes(field(at + 1, len_size)?);
        if off_size > 0 {
            let shift = 64 - 8 * off_size as u32;
            let raw = i64::from_le_bytes(field(at + 1 + len_size, off_size)?);
            lcn = lcn.checked_add(raw << shift >> shift)?;
            let disk = u64::try_from(lcn).ok()?.checked_mul(cluster)?;
            out.push(Extent { file: vcn.checked_mul(cluster)?, disk, len: len.checked_mul(cluster)? });
        }
        vcn = vcn.checked_add(len)?;
        at += 1 + len_size + off_size;
    }
}

/// One of a file's names; a hard-linked file has several.
#[derive(Clone, Copy)]
struct Name {
    parent: u32,
    off: u32,
    len: u16,
}

#[derive(Clone, Copy, Default)]
struct Facts {
    logical: u64,
    alloc: u64,
    mtime: u32,
    flags: u8,
}

/// A record whose attributes did not all fit, to be joined with its other parts later.
struct Part {
    base: u32,
    facts: Facts,
    names: Vec<(u32, String)>,
}

#[derive(Default)]
struct Parsed {
    chunk: Chunk,
    parts: Vec<Part>,
    names: Vec<Name>,
}

fn parse_record(r: &mut [u8], number: u32, out: &mut Parsed) {
    const IN_USE: u16 = 1;
    const IS_DIR: u16 = 2;
    // Check cheap header fields before undoing the fix-ups; much of a table can be unused.
    let Some(head) = get16(r, 0x16) else { return };
    if head & IN_USE == 0 || !fix_up(r) {
        return;
    }
    let base = get64(r, 0x20).unwrap_or(0) & 0xFFFF_FFFF_FFFF;
    let mut f = Facts::default();
    let mut split = base != 0;
    if head & IS_DIR != 0 {
        f.flags |= DIR;
    }
    out.names.clear();
    let names_start = out.chunk.names.len();
    for a in attributes(r) {
        match a.kind {
            0x10 => {
                if let Some(v) = a.resident() {
                    f.mtime = unix_time(get64(v, 8).unwrap_or(0) as i64);
                    f.flags |= attr_flags(get32(v, 0x20).unwrap_or(0));
                }
            }
            0x20 => split = true,
            0x30 => {
                let Some(v) = a.resident().filter(|v| v.len() >= 0x42) else { continue };
                const DOS_ONLY: u8 = 2;
                if v[0x41] == DOS_ONLY {
                    continue;
                }
                let Some(raw) = v.get(0x42..0x42 + 2 * v[0x40] as usize) else { continue };
                let parent = get64(v, 0).unwrap_or(0) & 0xFFFF_FFFF_FFFF;
                let Ok(parent) = u32::try_from(parent) else { continue };
                let (off, len) = out.chunk.push_name(raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])));
                out.names.push(Name { parent, off, len });
            }
            0x80 => data_size(a, &mut f),
            _ => {}
        }
    }
    if split {
        // Rare, so owned strings are fine here.
        let text = |n: &Name| {
            String::from_utf8_lossy(&out.chunk.names[n.off as usize..][..n.len as usize]).into_owned()
        };
        let names = out.names.iter().map(|n| (n.parent, text(n))).collect();
        out.chunk.names.truncate(names_start);
        out.parts.push(Part { base: if base != 0 { base as u32 } else { number }, facts: f, names });
        return;
    }
    for i in 0..out.names.len() {
        let n = out.names[i];
        out.chunk.entries.push(entry(number, f, n, i > 0));
    }
}

fn entry(key: u32, f: Facts, n: Name, extra: bool) -> RawEntry {
    RawEntry {
        logical: f.logical,
        alloc: f.alloc,
        key,
        parent: n.parent,
        name_off: n.off,
        mtime: f.mtime,
        name_len: n.len,
        flags: f.flags | if extra { EXTRA_LINK } else { 0 },
    }
}

/// Adds one $DATA attribute. Alternate streams count towards space on disk, because that is
/// where Windows keeps the real contents of system-compressed files.
fn data_size(a: Attr, f: &mut Facts) {
    if let Some(v) = a.resident() {
        if a.unnamed() {
            f.logical = v.len() as u64;
        }
        return;
    }
    // Only the first piece of a split attribute carries its sizes.
    if a.data[8] == 0 || a.u64(0x10) != Some(0) {
        return;
    }
    const COMPRESSED_OR_SPARSE: u16 = 0x80FF;
    let sparse = get16(a.data, 0x0C).unwrap_or(0) & COMPRESSED_OR_SPARSE != 0;
    f.alloc += a.u64(if sparse { 0x40 } else { 0x28 }).unwrap_or(0);
    if a.unnamed() {
        f.logical = a.u64(0x30).unwrap_or(0);
    }
}

pub fn attr_flags(a: u32) -> u8 {
    let has = |bit: FILE_FLAGS_AND_ATTRIBUTES, flag: u8| if a & bit.0 != 0 { flag } else { 0 };
    has(FILE_ATTRIBUTE_HIDDEN, HIDDEN) | has(FILE_ATTRIBUTE_SYSTEM, SYSTEM) | has(FILE_ATTRIBUTE_REPARSE_POINT, LINK)
}

/// Joins the parts of files too fragmented or too hard-linked to fit in one record.
fn resolve_split_records(parsed: Vec<Parsed>) -> Vec<Chunk> {
    let mut joined: HashMap<u32, Part> = HashMap::new();
    let mut chunks = Vec::with_capacity(parsed.len() + 1);
    for p in parsed {
        chunks.push(p.chunk);
        for part in p.parts {
            let j = joined.entry(part.base).or_insert_with(|| Part {
                base: part.base,
                facts: Facts::default(),
                names: Vec::new(),
            });
            j.facts.alloc += part.facts.alloc;
            j.facts.logical = j.facts.logical.max(part.facts.logical);
            j.facts.mtime = j.facts.mtime.max(part.facts.mtime);
            j.facts.flags |= part.facts.flags;
            j.names.extend(part.names);
        }
    }
    let mut last = Chunk::default();
    for (key, mut part) in joined {
        part.names.sort();
        for (i, (parent, name)) in part.names.iter().enumerate() {
            let (off, len) = last.push_name(name.encode_utf16());
            last.entries.push(entry(key, part.facts, Name { parent: *parent, off, len }, i > 0));
        }
    }
    chunks.push(last);
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resident(kind: u32, name_len: u8, value: &[u8]) -> Vec<u8> {
        let mut a = vec![0u8; 0x18];
        a[9] = name_len;
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&0x18u16.to_le_bytes());
        a.extend_from_slice(value);
        finish(kind, a)
    }

    #[allow(clippy::too_many_arguments)]
    fn non_resident(kind: u32, name_len: u8, flags: u16, first_vcn: u64, alloc: u64, size: u64, total: u64, runs: &[u8]) -> Vec<u8> {
        let mut a = vec![0u8; 0x48];
        a[8] = 1;
        a[9] = name_len;
        a[0x0C..0x0E].copy_from_slice(&flags.to_le_bytes());
        a[0x10..0x18].copy_from_slice(&first_vcn.to_le_bytes());
        a[0x20..0x22].copy_from_slice(&0x48u16.to_le_bytes());
        a[0x28..0x30].copy_from_slice(&alloc.to_le_bytes());
        a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
        a[0x40..0x48].copy_from_slice(&total.to_le_bytes());
        a.extend_from_slice(runs);
        finish(kind, a)
    }

    fn finish(kind: u32, mut a: Vec<u8>) -> Vec<u8> {
        a.resize(a.len().next_multiple_of(8), 0);
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        let len = a.len() as u32;
        a[4..8].copy_from_slice(&len.to_le_bytes());
        a
    }

    fn file_name(parent: u64, namespace: u8, name: &str) -> Vec<u8> {
        let n: Vec<u16> = name.encode_utf16().collect();
        let mut v = vec![0u8; 0x42];
        // The top 16 bits are a sequence number that must be ignored.
        v[0..8].copy_from_slice(&(parent | 7 << 48).to_le_bytes());
        v[0x40] = n.len() as u8;
        v[0x41] = namespace;
        v.extend(n.iter().flat_map(|c| c.to_le_bytes()));
        resident(0x30, 0, &v)
    }

    fn info(attrs: u32) -> Vec<u8> {
        let mut v = vec![0u8; 0x30];
        v[8..16].copy_from_slice(&((1_700_000_000u64 + 11_644_473_600) * 10_000_000).to_le_bytes());
        v[0x20..0x24].copy_from_slice(&attrs.to_le_bytes());
        resident(0x10, 0, &v)
    }

    fn record(flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; 1024];
        r[0..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        r[6..8].copy_from_slice(&3u16.to_le_bytes());
        r[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        r[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        r[0x20..0x28].copy_from_slice(&base.to_le_bytes());
        let mut at = 0x38;
        for a in attrs {
            r[at..at + a.len()].copy_from_slice(a);
            at += a.len();
        }
        r[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        r[0x18..0x1C].copy_from_slice(&(at as u32 + 8).to_le_bytes());
        // Apply the torn-write protection the way NTFS does.
        r[0x30..0x32].copy_from_slice(&0xABCDu16.to_le_bytes());
        for i in 1..3 {
            let end = i * 512;
            let original = [r[end - 2], r[end - 1]];
            r[0x30 + 2 * i..0x32 + 2 * i].copy_from_slice(&original);
            r[end - 2..end].copy_from_slice(&0xABCDu16.to_le_bytes());
        }
        r
    }

    fn parse(records: Vec<(u32, Vec<u8>)>) -> Index {
        let mut p = Parsed::default();
        for (n, mut r) in records {
            parse_record(&mut r, n, &mut p);
        }
        Index::build(resolve_split_records(vec![p]), ROOT_RECORD, "T:").unwrap()
    }

    fn sizes(ix: &Index, path: &str) -> (u64, u64) {
        let i = ix.find(path).unwrap_or_else(|| panic!("{path} missing"));
        (ix.logical(i), ix.alloc(i))
    }

    #[test]
    fn ordinary_files_and_folders() {
        let long = "n".repeat(230) + ".bin"; // long enough to cross the 512-byte fix-up
        let ix = parse(vec![
            (5, record(3, 0, &[info(0), file_name(5, 3, ".")])),
            (40, record(3, 0, &[info(2), file_name(5, 3, "dir")])),
            (41, record(1, 0, &[info(0), file_name(40, 2, "SHORT~1.TXT"), file_name(40, 1, "small file.txt"), resident(0x80, 0, b"hello")])),
            (42, record(1, 0, &[info(0), file_name(40, 1, &long), non_resident(0x80, 0, 0, 0, 8192, 5000, 0, &[0])])),
            (43, record(0, 0, &[info(0), file_name(40, 3, "deleted.txt"), resident(0x80, 0, b"gone")])),
        ]);
        assert_eq!(sizes(&ix, r"T:\dir\small file.txt"), (5, 0));
        assert_eq!(sizes(&ix, &format!(r"T:\dir\{long}")), (5000, 8192));
        assert_eq!(sizes(&ix, r"T:\dir"), (5005, 8192));
        assert_eq!((ix.stats.files, ix.stats.dirs), (2, 2));
        let dir = ix.find(r"T:\dir").unwrap();
        assert_eq!((ix.mtime(dir), ix.flags(dir)), (1_700_000_000, DIR | HIDDEN));
    }

    #[test]
    fn sparse_compressed_and_streams() {
        let ix = parse(vec![
            (50, record(1, 0, &[file_name(5, 3, "sparse"), non_resident(0x80, 0, 0x8000, 0, 1 << 30, 1 << 30, 4096, &[0])])),
            // System-compressed: an empty sparse main stream, real bytes in a named one.
            (51, record(1, 0, &[
                file_name(5, 3, "wof"),
                non_resident(0x80, 0, 0x8000, 0, 65536, 60000, 0, &[0]),
                non_resident(0x80, 4, 0, 0, 12288, 12000, 0, &[0]),
            ])),
        ]);
        assert_eq!(sizes(&ix, r"T:\sparse"), (1 << 30, 4096));
        assert_eq!(sizes(&ix, r"T:\wof"), (60000, 12288));
    }

    #[test]
    fn hard_links_count_once() {
        let ix = parse(vec![(
            60,
            record(1, 0, &[file_name(5, 3, "one"), file_name(5, 3, "two"), non_resident(0x80, 0, 0, 0, 4096, 4000, 0, &[0])]),
        )]);
        assert_eq!(sizes(&ix, r"T:\two"), (4000, 4096));
        assert_eq!(sizes(&ix, r"T:\"), (4000, 4096));
    }

    #[test]
    fn split_records_are_joined() {
        let ix = parse(vec![
            // The extension part arrives before its base record.
            (70, record(1, 80 | 3 << 48, &[
                file_name(5, 1, "huge.vhdx"),
                non_resident(0x80, 0, 0, 0, 1 << 40, (1 << 40) - 9, 0, &[0]),
            ])),
            (71, record(1, 80 | 3 << 48, &[non_resident(0x80, 0, 0, 999, 777, 777, 0, &[0])])),
            (80, record(1, 0, &[info(0), resident(0x20, 0, &[0; 32])])),
        ]);
        assert_eq!(sizes(&ix, r"T:\huge.vhdx"), ((1 << 40) - 9, 1 << 40));
        assert_eq!(ix.stats.files, 1);
    }

    #[test]
    fn damaged_records_are_skipped() {
        let good = record(1, 0, &[file_name(5, 3, "x"), resident(0x80, 0, b"abc")]);
        let mut torn = good.clone();
        torn[1022] ^= 1;
        assert_eq!(parse(vec![(90, torn)]).stats.files, 0);
        // No corruption anywhere in the record may panic.
        for i in 0..good.len() {
            for v in [0, 1, 0x7F, 0xFF] {
                let mut r = good.clone();
                r[i] = v;
                parse_record(&mut r, 90, &mut Parsed::default());
            }
        }
    }

    #[test]
    fn cluster_runs() {
        // 0x18 clusters at LCN 0x5634, then 8 clusters 0x10 *before* that, with a hole between.
        let runs = [0x21, 0x18, 0x34, 0x56, 0x01, 0x04, 0x11, 0x08, 0xF0, 0x00];
        let a = non_resident(0x80, 0, 0, 0, 0, 0, 0, &runs);
        let mut e = Vec::new();
        decode_runs(Attr { kind: 0x80, data: &a }, 4096, &mut e).unwrap();
        assert_eq!(e, [
            Extent { file: 0, disk: 0x5634 * 4096, len: 0x18 * 4096 },
            Extent { file: 0x1C * 4096, disk: 0x5624 * 4096, len: 8 * 4096 },
        ]);
    }
}
