//! File operations, done by the Windows shell itself: the same recycle bin, progress window,
//! conflict prompts and undo history as File Explorer.

use crate::win::{verbatim, wide};
use std::path::Path;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::*;
use windows::Win32::UI::Shell::*;
use windows::core::{GUID, PCWSTR, w};

#[derive(Clone, Debug)]
pub enum Op {
    Recycle(Vec<String>),
    Copy(Vec<String>, String),
    Move(Vec<String>, String),
    Rename(String, String),
    NewFolder(String, String),
}

/// Runs an operation, blocking until the shell is done. Call it on its own thread.
/// `owner` is the window that prompts should belong to.
pub fn run(op: &Op, owner: isize) -> Result<(), String> {
    let _com = Com::init();
    let result = (|| unsafe {
        let job: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        job.SetOwnerWindow(HWND(owner as _))?;
        let mut flags = FOF_ALLOWUNDO | FOFX_ADDUNDORECORD | FOF_NOCONFIRMMKDIR;
        match op {
            Op::Recycle(paths) => {
                // Warn whenever something is too big for the recycle bin and would really be deleted.
                flags |= FOFX_RECYCLEONDELETE | FOF_WANTNUKEWARNING;
                for p in paths {
                    job.DeleteItem(&item(p)?, None)?;
                }
            }
            Op::Copy(paths, to) => {
                let dest = item(to)?;
                for p in paths {
                    // Pasting next to the original makes "name - Copy", as in File Explorer.
                    if Path::new(p).parent() == Some(Path::new(to)) {
                        flags |= FOF_RENAMEONCOLLISION;
                    }
                    job.CopyItem(&item(p)?, &dest, PCWSTR::null(), None)?;
                }
            }
            Op::Move(paths, to) => {
                let dest = item(to)?;
                for p in paths {
                    job.MoveItem(&item(p)?, &dest, PCWSTR::null(), None)?;
                }
            }
            Op::Rename(path, name) => job.RenameItem(&item(path)?, PCWSTR(wide(name).as_ptr()), None)?,
            Op::NewFolder(parent, name) => {
                const DIRECTORY: u32 = 0x10;
                job.NewItem(&item(parent)?, DIRECTORY, PCWSTR(wide(name).as_ptr()), PCWSTR::null(), None)?
            }
        }
        job.SetOperationFlags(flags)?;
        job.PerformOperations()
    })();
    result.map_err(|e: windows::core::Error| {
        const USER_CANCELLED: i32 = 0x8027_0000u32 as i32;
        if e.code().0 == USER_CANCELLED || e.code() == ERROR_CANCELLED.to_hresult() {
            String::new()
        } else {
            e.message()
        }
    })
}

fn item(path: &str) -> windows::core::Result<IShellItem> {
    unsafe { SHCreateItemFromParsingName(PCWSTR(wide(path).as_ptr()), None) }
}

struct Com;
impl Com {
    fn init() -> Com {
        unsafe { _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Com
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

/// Opens a file with its usual program.
pub fn open(path: &str) -> Result<(), String> {
    let _com = Com::init();
    let folder = Path::new(path).parent().map(wide).unwrap_or_else(|| wide(""));
    shell(path, PCWSTR::null(), PCWSTR(folder.as_ptr()), SEE_MASK_NOASYNC)
}

/// Must be called from a thread that keeps running, as the window lives on it.
pub fn properties(path: &str) -> Result<(), String> {
    shell(path, w!("properties"), PCWSTR::null(), SEE_MASK_INVOKEIDLIST)
}

fn shell(path: &str, verb: PCWSTR, folder: PCWSTR, mask: u32) -> Result<(), String> {
    let file = wide(path);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: mask,
        lpVerb: verb,
        lpFile: PCWSTR(file.as_ptr()),
        lpDirectory: folder,
        nShow: 1,
        ..Default::default()
    };
    match unsafe { ShellExecuteExW(&mut info) } {
        Err(e) if e.code() != ERROR_CANCELLED.to_hresult() => Err(e.message()),
        _ => Ok(()),
    }
}

/// Opens File Explorer with the item selected.
pub fn show_in_explorer(path: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{path}\""))
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub fn places() -> Vec<(&'static str, String)> {
    let folders: [(&str, GUID); 7] = [
        ("Home", FOLDERID_Profile),
        ("Desktop", FOLDERID_Desktop),
        ("Downloads", FOLDERID_Downloads),
        ("Documents", FOLDERID_Documents),
        ("Pictures", FOLDERID_Pictures),
        ("Videos", FOLDERID_Videos),
        ("Music", FOLDERID_Music),
    ];
    let path = |id: &GUID| unsafe {
        let p = SHGetKnownFolderPath(id, Default::default(), None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0.cast()));
        s
    };
    folders.iter().filter_map(|(n, id)| Some((*n, path(id)?))).collect()
}

// ---- copying and pasting files, interchangeably with File Explorer ----

struct Clipboard;
impl Clipboard {
    fn open(owner: isize) -> Result<Clipboard, String> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(Some(HWND(owner as _))) }.is_ok() {
                return Ok(Clipboard);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Err("another program is using the clipboard".into())
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe { _ = CloseClipboard() }
    }
}

fn drop_effect_format() -> u32 {
    unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) }
}

pub fn clipboard_put(paths: &[String], cut: bool, owner: isize) -> Result<(), String> {
    let head = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
    let mut data = unsafe { std::slice::from_raw_parts((&raw const head).cast::<u8>(), size_of_val(&head)) }.to_vec();
    for p in paths {
        data.extend(wide(p).iter().flat_map(|c| c.to_le_bytes()));
    }
    data.extend([0, 0]);
    let effect = if cut { DROPEFFECT_MOVE.0 } else { DROPEFFECT_COPY.0 | DROPEFFECT_LINK.0 };

    let _open = Clipboard::open(owner)?;
    let put = |format: u32, data: &[u8]| unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, data.len())?;
        let p = GlobalLock(mem);
        std::ptr::copy_nonoverlapping(data.as_ptr(), p.cast(), data.len());
        _ = GlobalUnlock(mem);
        // On success the clipboard owns the memory.
        SetClipboardData(format, Some(HANDLE(mem.0))).map(|_| ())
    };
    unsafe { EmptyClipboard() }
        .and_then(|_| put(CF_HDROP.0 as u32, &data))
        .and_then(|_| put(drop_effect_format(), &effect.to_le_bytes()))
        .map_err(|e| e.message())
}

/// Files on the clipboard, and whether they were cut rather than copied.
pub fn clipboard_get(owner: isize) -> Option<(Vec<String>, bool)> {
    unsafe {
        IsClipboardFormatAvailable(CF_HDROP.0 as u32).ok()?;
        let _open = Clipboard::open(owner).ok()?;
        let drop = HDROP(GetClipboardData(CF_HDROP.0 as u32).ok()?.0);
        let paths: Vec<String> = (0..DragQueryFileW(drop, u32::MAX, None))
            .map(|i| {
                let mut b = vec![0; DragQueryFileW(drop, i, None) as usize + 1];
                let n = DragQueryFileW(drop, i, Some(&mut b)) as usize;
                String::from_utf16_lossy(&b[..n])
            })
            .collect();
        let cut = GetClipboardData(drop_effect_format()).is_ok_and(|h| {
            let mem = HGLOBAL(h.0);
            let p = GlobalLock(mem).cast::<u32>();
            let v = if p.is_null() || GlobalSize(mem) < 4 { 0 } else { p.read_unaligned() };
            _ = GlobalUnlock(mem);
            v & DROPEFFECT_MOVE.0 != 0
        });
        (!paths.is_empty()).then_some((paths, cut))
    }
}

pub fn clipboard_clear(owner: isize) {
    if let Ok(_open) = Clipboard::open(owner) {
        unsafe { _ = EmptyClipboard() }
    }
}

/// Whether a path is certainly gone, as opposed to just unreadable.
pub fn is_gone(path: &str) -> bool {
    matches!(std::fs::symlink_metadata(verbatim(path)), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn create_rename_copy_move() {
        let dir = std::env::temp_dir().join(format!("skim-ops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let at = |s: &str| dir.join(s).to_str().unwrap().to_owned();
        let root = dir.to_str().unwrap().to_owned();
        run(&Op::NewFolder(root.clone(), "new".into()), 0).unwrap();
        assert!(Path::new(&at("new")).is_dir());
        fs::write(at("a.txt"), "hi").unwrap();
        run(&Op::Rename(at("a.txt"), "b.txt".into()), 0).unwrap();
        run(&Op::Copy(vec![at("b.txt")], at("new")), 0).unwrap();
        assert!(Path::new(&at("new\\b.txt")).exists() && Path::new(&at("b.txt")).exists());
        run(&Op::Copy(vec![at("b.txt")], root.clone()), 0).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3, "same-folder copy gets a new name");
        fs::write(at("c.txt"), "hi").unwrap();
        run(&Op::Move(vec![at("c.txt")], at("new")), 0).unwrap();
        assert!(is_gone(&at("c.txt")) && Path::new(&at("new\\c.txt")).exists());
        assert!(run(&Op::Recycle(vec![at("missing")]), 0).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
