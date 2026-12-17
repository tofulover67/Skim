//! Command-line timings and self-check.
//!
//!   skim-bench C: D:\some\folder      time the folder walk
//!   skim-bench --mft C: D:            also read the file table (asks for administrator
//!                                     rights) and compare the two results file by file

use skim::helper::{self, Helper};
use skim::index::*;
use skim::scan::{self, Progress};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == helper::FLAG) {
        _ = helper::serve(&args[1], args[2].parse().unwrap());
        return;
    }
    let use_mft = args.iter().position(|a| a == "--mft").map(|i| args.remove(i)).is_some();
    let threads = args.iter().position(|a| a == "--threads").map(|i| args.drain(i..i + 2).nth(1).unwrap().parse().unwrap());
    let mut helper = None;
    if use_mft {
        match Helper::start(&std::env::current_exe().unwrap()) {
            Ok(h) => helper = Some(h),
            Err(e) => println!("no file table scan: {e}"),
        }
    }
    for target in &args {
        let mut table = None;
        if let Some(h) = &mut helper {
            for _ in 0..2 {
                let t = Instant::now();
                match h.scan(target.chars().next().unwrap().to_ascii_uppercase(), &Progress::default()) {
                    Ok(ix) => {
                        report(target, "mft ", t.elapsed().as_secs_f64(), &ix);
                        table = Some(ix);
                    }
                    Err(e) => println!("{target} mft FAILED: {e}"),
                }
            }
        }
        let t = Instant::now();
        let (label, p, c) = (target.trim_end_matches('\\'), Progress::default(), AtomicBool::new(false));
        let walked = match threads {
            Some(n) => scan::walk_with(n, target, label, &p, &c),
            None => scan::walk(target, label, &p, &c),
        };
        match walked {
            Ok(ix) => {
                report(target, "walk", t.elapsed().as_secs_f64(), &ix);
                if let Some(table) = table {
                    compare(&table, &ix);
                }
            }
            Err(e) => println!("{target} walk FAILED: {e}"),
        }
    }
}

/// Walks both trees in step and reports where they disagree.
fn compare(table: &Index, walk: &Index) {
    let mut counts: HashMap<&str, (u64, Vec<String>)> = HashMap::new();
    let mut note = |what: &'static str, path: String| {
        let e = counts.entry(what).or_default();
        e.0 += 1;
        if e.1.len() < 6 {
            e.1.push(path);
        }
    };
    let mut same = 0u64;
    let mut todo = vec![(0u32, 0u32)];
    while let Some((t, w)) = todo.pop() {
        if walk.children(w).is_empty() && !table.children(t).is_empty() {
            note("folders the walk could not see into", table.path(t));
            continue;
        }
        let mut theirs: HashMap<&str, u32> = table.children(t).map(|c| (table.name(c), c)).collect();
        for c in walk.children(w) {
            match theirs.remove(walk.name(c)) {
                None => note("only in walk", walk.path(c)),
                Some(m) if walk.is_dir(c) != table.is_dir(m) => note("folder/file mismatch", walk.path(c)),
                Some(m) if walk.is_dir(c) => todo.push((m, c)),
                Some(m) if walk.logical(c) != table.logical(m) => {
                    note("size differs", format!("{} walk {} mft {}", walk.path(c), walk.logical(c), table.logical(m)))
                }
                Some(_) => same += 1,
            }
        }
        for m in theirs.into_values() {
            note("only in mft", table.path(m));
        }
    }
    println!("  compare: {same} files identical");
    for (what, (n, samples)) in counts {
        println!("    {n} {what}");
        samples.iter().for_each(|s| println!("        {s}"));
    }
}

fn report(target: &str, how: &str, secs: f64, ix: &Index) {
    const GB: f64 = (1u64 << 30) as f64;
    let s = ix.stats;
    println!(
        "{target} {how} {secs:.2}s  files {}  folders {}  size {:.2} GB  on disk {:.2} GB  unreadable {}  orphans {}  memory {} MB  valid {:?}",
        s.files, s.dirs, ix.logical(0) as f64 / GB, ix.alloc(0) as f64 / GB, s.unreadable, s.orphans, ix.memory() >> 20, ix.validate()
    );
    for q in ["report", "e", "*.dll", "ext:mp4 >100mb"] {
        let t = Instant::now();
        let n = ix.search(0, &Query::parse(q)).len();
        println!("    search {q:<16} {n:>9} hits  {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
    }
    let t = Instant::now();
    let n = ix.largest(0, 1000).len();
    println!("    largest {n} files {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
    let t = Instant::now();
    let n = ix.by_extension(0).len();
    println!("    {n} file types {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
}
