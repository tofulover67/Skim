# Skim

A fast file explorer and disk usage browser for Windows.

- **Files**: browse with folder sizes filled in, sorted biggest first.
- **Size map**: everything in a folder drawn by size. Click to go in, right-click to go up.
- **Largest files** and **File types** for any folder or drive.
- **Search** as you type: words, `*.iso`, `ext:mp4,mkv`, `>1gb`, `<10kb`, in any combination.
- Copy, move, rename and delete go through Windows itself: same recycle bin, conflict prompts
  and progress windows, and you can copy and paste between Skim and File Explorer.

Keys: Ctrl+L path, Ctrl+F search, Backspace up, Alt+Left/Right history, F2 rename, F5 refresh,
Del recycle, or just type the start of a name.

## Download

Get `skim.exe` from the [latest release](https://github.com/tofulover67/Skim/releases/latest) and run
it. There is nothing to install.

## Scanning

A drive is scanned the first time you open it, and you can browse meanwhile. There are two ways:

| | Rescan | Fast scan |
|---|---|---|
| How | Lists folders on many threads | Reads the NTFS file table directly |
| Works on | Anything, including network drives | Local NTFS drives |
| Administrator | No | Yes, for a separate read-only helper |

Skim itself never runs as administrator, because everything opened from it would too.

File lists are always read live. Folder totals and search come from the last scan: deletions and
moves made in Skim are taken out right away, anything else shows up after a rescan.

## Building

Needs Rust with the MSVC toolchain.

    cargo build --release        # target\release\skim.exe, one self-contained file
    cargo test

`skim-bench` times scans from the command line. With `--mft` it also checks the file table scan
against the folder walk, file by file:

    target\release\skim-bench.exe --mft C:

## Code

| File | |
|---|---|
| `index.rs` | The in-memory index: flat arrays, search, totals |
| `scan.rs` | Folder listing and the parallel walk |
| `mft.rs` | The NTFS file table reader |
| `helper.rs` | The elevated helper and its pipe |
| `ops.rs` | File operations and clipboard, through the Windows shell |
| `app.rs`, `view.rs`, `table.rs`, `treemap.rs` | State, window, file list, size map |
