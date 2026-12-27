//! The Windows side of file requests: the worker thread, the native
//! questions, the Recycle Bin and the folder picker.
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use windows::{
    Win32::{
        Foundation::HWND,
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
            Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION},
        },
        UI::{
            Shell::{
                FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
                FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SHFILEOPSTRUCTW,
                SHFileOperationW, SIGDN_FILESYSPATH, ShellExecuteW,
            },
            WindowsAndMessaging::{
                IDOK, MB_DEFBUTTON2, MB_ICONWARNING, MB_OKCANCEL, MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW,
                SW_SHOWNORMAL,
            },
        },
    },
    core::{HSTRING, PCWSTR, w},
};

use crate::files::{access::display, assistant::Host, ops::Trash};

/// What the worker tells the window.
pub enum Note {
    Progress(String),
    Show(String),
}

pub struct FileHost<'a> {
    pub epoch: Arc<AtomicU64>,
    pub token: u64,
    pub ask: &'a dyn Fn(String) -> Result<String, String>,
    pub note: &'a dyn Fn(Note),
}

impl Host for FileHost<'_> {
    fn ask(&self, prompt: String) -> Result<String, String> {
        if self.stopped() {
            return Err("Stopped.".into());
        }
        (self.ask)(prompt)
    }

    fn confirm(&self, title: &str, text: &str) -> bool {
        if self.stopped() {
            return false;
        }
        crate::voice_host::confirm(&format!("Please confirm on screen. {title}."));
        // SAFETY: both strings live for the call. No owner: this thread has
        // no window, and the box stays on top.
        let answer = unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(text),
                &HSTRING::from(title),
                MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
            )
        };
        crate::voice_host::confirmed();
        // Stop pressed while the box was open wins over OK.
        answer == IDOK && !self.stopped()
    }

    fn open(&self, path: &Path) -> Result<(), String> {
        let path = HSTRING::from(crate::files::access::display(path));
        // SAFETY: the strings live for the call. The caller allows only media,
        // documents and folders.
        let result = unsafe { ShellExecuteW(None, w!("open"), &path, None, None, SW_SHOWNORMAL) };
        // By Windows convention, above 32 means it started.
        if result.0 as usize > 32 {
            Ok(())
        } else {
            Err("Windows could not open it. Check that a program is set for this file type.".into())
        }
    }

    fn progress(&self, text: &str) {
        (self.note)(Note::Progress(text.into()));
    }

    fn show(&self, text: &str) {
        (self.note)(Note::Show(text.into()));
    }

    fn stopped(&self) -> bool {
        self.epoch.load(Ordering::SeqCst) != self.token
    }
}

pub struct RecycleBin;

impl Trash for RecycleBin {
    fn recycle(&self, path: &Path) -> Result<(), String> {
        let shown = display(path);
        // Network folders have no Recycle Bin: deleting there is permanent.
        if shown.starts_with(r"\\") {
            return Err("Network folders have no Recycle Bin, so Primus will not delete there.".into());
        }
        // The list of names ends with an extra zero.
        let from: Vec<u16> = shown.encode_utf16().chain([0, 0]).collect();
        let mut operation = SHFILEOPSTRUCTW {
            wFunc: FO_DELETE,
            pFrom: PCWSTR(from.as_ptr()),
            // If Windows could only delete for good, it asks first.
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOF_WANTNUKEWARNING).0 as u16,
            ..Default::default()
        };
        // SAFETY: `from` outlives the call.
        let code = unsafe { SHFileOperationW(&mut operation) };
        if code != 0 || operation.fAnyOperationsAborted.as_bool() {
            return Err(format!("Windows did not move {shown} to the Recycle Bin."));
        }
        Ok(())
    }
}

/// Seconds to add to UTC for local time.
pub fn utc_offset() -> i64 {
    let mut zone = TIME_ZONE_INFORMATION::default();
    // SAFETY: a valid out pointer.
    let state = unsafe { GetTimeZoneInformation(&mut zone) };
    let daylight = if state == 2 { zone.DaylightBias } else { 0 };
    -i64::from(zone.Bias + daylight) * 60
}

/// The folder the user picks, or None if they close the box.
pub fn pick_folder(owner: HWND) -> Option<PathBuf> {
    // SAFETY: COM is initialized on the UI thread; the returned string is
    // copied and freed once.
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let options = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        dialog.Show(Some(owner)).ok()?;
        let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as *const _));
        path
    }
}
