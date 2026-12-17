//! Small Win32 helpers shared by the rest of the program.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::UI::Shell::IsUserAnAdmin;
use windows::core::PCWSTR;

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

/// The `\\?\` form of an absolute path, which lifts the 260-character limit.
pub fn verbatim(path: &str) -> String {
    if path.starts_with(r"\\?\") {
        path.to_owned()
    } else if let Some(rest) = path.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{rest}")
    } else {
        format!(r"\\?\{path}")
    }
}

pub fn is_elevated() -> bool {
    unsafe { IsUserAnAdmin().as_bool() }
}

#[derive(Clone, Default, Debug)]
pub struct Drive {
    pub letter: char,
    pub label: String,
    pub fs: String,
    pub total: u64,
    pub free: u64,
    pub network: bool,
}

/// Whether a path is on another machine.
pub fn is_remote(path: &str) -> bool {
    const REMOTE: u32 = 4;
    path.starts_with(r"\\") || path.get(..2).is_some_and(|d| {
        unsafe { GetDriveTypeW(PCWSTR(wide(format!("{d}\\")).as_ptr())) == REMOTE }
    })
}

/// Mounted drives. Can block on sleeping or disconnected ones, so keep it off the UI thread.
pub fn drives() -> Vec<Drive> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for letter in ('A'..='Z').filter(|c| mask >> (*c as u32 - 'A' as u32) & 1 == 1) {
        let root = wide(format!("{letter}:\\"));
        let root = PCWSTR(root.as_ptr());
        let (mut label, mut fs) = ([0u16; 64], [0u16; 32]);
        let mut d = Drive { letter, ..Default::default() };
        unsafe {
            d.network = is_remote(&format!("{letter}:\\"));
            if GetVolumeInformationW(root, Some(&mut label), None, None, None, Some(&mut fs)).is_err() {
                continue; // e.g. an empty card reader
            }
            _ = GetDiskFreeSpaceExW(root, None, Some(&mut d.total), Some(&mut d.free));
        }
        let text = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]);
        d.label = text(&label);
        d.fs = text(&fs);
        out.push(d);
    }
    out
}

/// "2026-12-17 14:05" in the user's time zone.
pub fn local_time(unix: u32) -> String {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let t = (unix as u64 + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
    let (mut utc, mut s) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut s).is_err() {
            return String::new();
        }
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}", s.wYear, s.wMonth, s.wDay, s.wHour, s.wMinute)
}

/// Whether a letter key is physically held right now.
pub fn key_down(letter: char) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    unsafe { GetAsyncKeyState(letter as i32) < 0 }
}
