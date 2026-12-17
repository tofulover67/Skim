//! The elevated helper.
//!
//! Reading the MFT needs administrator rights, but a file manager should not have them:
//! everything opened from it would inherit them. So the window stays unprivileged and starts
//! a second copy of itself as administrator. That copy can do one thing: read the file table
//! of a drive letter it is given and send the resulting index back over a private pipe.

use crate::index::Index;
use crate::mft;
use crate::scan::Progress;
use crate::win::wide;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::core::{PCWSTR, w};

pub const FLAG: &str = "--scan-helper";

/// The window's connection to its helper. Dropping it closes the pipe, which ends the helper.
pub struct Helper {
    pipe: BufReader<File>,
}

impl Helper {
    /// Starts the helper, which makes Windows show its administrator prompt.
    pub fn start(exe: &std::path::Path) -> Result<Helper, String> {
        let name = format!(r"\\.\pipe\skim-{}-{:016x}", std::process::id(), random());
        let wname = wide(&name);
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(wname.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                1 << 20,
                1 << 16,
                0,
                None,
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            return Err(format!("cannot create a pipe: {}", io::Error::last_os_error()));
        }
        let file = unsafe { File::from_raw_handle(pipe.0) };

        let exe = wide(exe);
        let args = wide(format!("{FLAG} {name} {}", std::process::id()));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(exe.as_ptr()),
            lpParameters: PCWSTR(args.as_ptr()),
            nShow: 0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut info) }.map_err(|e| {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                "administrator access was declined".to_owned()
            } else {
                format!("cannot start the scan helper: {}", e.message())
            }
        })?;
        let process = info.hProcess;
        let connected = wait_for_client(pipe, process);
        unsafe {
            if !process.is_invalid() {
                _ = CloseHandle(process);
            }
            connected?;
            SetNamedPipeHandleState(pipe, Some(&PIPE_WAIT), None, None).map_err(|e| e.message())?;
        }
        Ok(Helper { pipe: BufReader::with_capacity(1 << 20, file) })
    }

    pub fn scan(&mut self, letter: char, progress: &Progress) -> Result<Index, String> {
        let gone = |e: io::Error| format!("the scan helper stopped: {e}");
        self.pipe.get_mut().write_all(&[letter as u8]).map_err(gone)?;
        loop {
            let mut tag = [0];
            self.pipe.read_exact(&mut tag).map_err(gone)?;
            match tag[0] {
                b'P' => {
                    let mut b = [0; 24];
                    self.pipe.read_exact(&mut b).map_err(gone)?;
                    let v = |i: usize| u64::from_le_bytes(b[i * 8..][..8].try_into().unwrap());
                    progress.done.store(v(0), Relaxed);
                    progress.total.store(v(1), Relaxed);
                    progress.items.store(v(2), Relaxed);
                }
                b'I' => return Index::read_from(&mut self.pipe).map_err(gone),
                b'E' => {
                    let mut len = [0; 2];
                    self.pipe.read_exact(&mut len).map_err(gone)?;
                    let mut msg = vec![0; u16::from_le_bytes(len) as usize];
                    self.pipe.read_exact(&mut msg).map_err(gone)?;
                    return Err(String::from_utf8_lossy(&msg).into_owned());
                }
                _ => return Err("the scan helper sent something unexpected".into()),
            }
        }
    }
}

/// Waits for our helper, and only our helper, to connect.
fn wait_for_client(pipe: HANDLE, process: HANDLE) -> Result<(), String> {
    let t0 = Instant::now();
    loop {
        match unsafe { ConnectNamedPipe(pipe, None) } {
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => break,
            _ => {}
        }
        let exited = !process.is_invalid() && unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0;
        if exited || t0.elapsed() > Duration::from_secs(20) {
            return Err("the scan helper did not start".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut client = 0;
    unsafe { GetNamedPipeClientProcessId(pipe, &mut client) }.map_err(|e| e.message())?;
    if !process.is_invalid() && client != unsafe { GetProcessId(process) } {
        return Err("an unexpected program connected instead of the scan helper".into());
    }
    Ok(())
}

fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::hash::RandomState::new().build_hasher().finish()
}

/// Entry point of the elevated copy. Serves scans until the window goes away.
pub fn serve(pipe_name: &str, parent: u32) -> Result<(), String> {
    if !pipe_name.starts_with(r"\\.\pipe\skim-") {
        return Err("bad pipe name".into());
    }
    let name = wide(pipe_name);
    let pipe = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            // Do not let the other end act with our rights.
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
    }
    .map_err(|e| e.message())?;
    let mut pipe = unsafe { File::from_raw_handle(pipe.0) };
    let mut server = 0;
    unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut server) }.map_err(|e| e.message())?;
    if server != parent {
        return Err("the pipe belongs to another program".into());
    }
    let mut letter = [0];
    while pipe.read_exact(&mut letter).is_ok() {
        if letter[0].is_ascii_uppercase() {
            serve_one(&mut pipe, letter[0] as char).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn serve_one(pipe: &mut File, letter: char) -> io::Result<()> {
    let progress = Arc::new(Progress::default());
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let (p, c) = (progress.clone(), cancel.clone());
    std::thread::spawn(move || _ = tx.send(mft::scan(letter, &p, &c)));
    let result = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(r) => break r,
            Err(mpsc::RecvTimeoutError::Disconnected) => break Err("the scan crashed".into()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut b = vec![b'P'];
                for v in [&progress.done, &progress.total, &progress.items] {
                    b.extend(v.load(Relaxed).to_le_bytes());
                }
                if let Err(e) = pipe.write_all(&b) {
                    cancel.store(true, Relaxed);
                    return Err(e);
                }
            }
        }
    };
    let mut w = BufWriter::with_capacity(1 << 20, pipe);
    match result {
        Ok(ix) => {
            w.write_all(b"I")?;
            ix.write_to(&mut w)?;
        }
        Err(e) => {
            let e = &e.as_bytes()[..e.len().min(1000)];
            w.write_all(b"E")?;
            w.write_all(&(e.len() as u16).to_le_bytes())?;
            w.write_all(e)?;
        }
    }
    w.flush()
}
