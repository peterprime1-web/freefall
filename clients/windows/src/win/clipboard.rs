//! Lends the clipboard for one paste. Sending long text key by key garbles it
//! in editors that fall behind, such as Windows 11 Notepad.
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

const UNICODE_TEXT: u32 = 13; // CF_UNICODETEXT

/// Runs `paste` with `text` on the clipboard, then puts the earlier text back.
/// Only text is kept: a copied picture or file list is lost.
pub fn lend<T>(text: &str, paste: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    // The clipboard needs an owner window; this one is never shown.
    // SAFETY: a message-only window of a system class, destroyed below.
    let owner = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }
    .map_err(|e| format!("clipboard: {e}"))?;
    let before = read(owner);
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let result = write(owner, &text).and_then(|()| {
        let done = paste();
        // The app reads the clipboard after the keys arrive.
        std::thread::sleep(std::time::Duration::from_millis(1000));
        done
    });
    if let Some(before) = before {
        let _ = write(owner, &before);
    }
    // SAFETY: the window created above, on this thread.
    let _ = unsafe { DestroyWindow(owner) };
    result
}

/// Another program may hold the clipboard for a moment.
fn open(owner: HWND) -> Result<(), String> {
    for _ in 0..20 {
        // SAFETY: a live window of ours; every success is paired with a close.
        if unsafe { OpenClipboard(Some(owner)) }.is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    Err("clipboard: another program is using it".into())
}

fn read(owner: HWND) -> Option<String> {
    open(owner).ok()?;
    // SAFETY: the clipboard is open, and the block is read within its size
    // while locked.
    unsafe {
        let text = GetClipboardData(UNICODE_TEXT).ok().and_then(|handle| {
            let block = HGLOBAL(handle.0);
            let data = GlobalLock(block) as *const u16;
            if data.is_null() {
                return None;
            }
            let units = std::slice::from_raw_parts(data, GlobalSize(block) / 2);
            let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
            let text = String::from_utf16_lossy(&units[..end]);
            let _ = GlobalUnlock(block);
            Some(text)
        });
        let _ = CloseClipboard();
        text
    }
}

fn write(owner: HWND, text: &str) -> Result<(), String> {
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    open(owner)?;
    // SAFETY: the block holds exactly `units`. The system owns it once
    // SetClipboardData succeeds; otherwise it is freed here.
    let result = unsafe {
        (|| {
            EmptyClipboard()?;
            let block = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2)?;
            let data = GlobalLock(block) as *mut u16;
            if data.is_null() {
                let _ = GlobalFree(Some(block));
                return Err(windows::core::Error::from_thread());
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), data, units.len());
            let _ = GlobalUnlock(block);
            if let Err(e) = SetClipboardData(UNICODE_TEXT, Some(HANDLE(block.0))) {
                let _ = GlobalFree(Some(block));
                return Err(e);
            }
            Ok(())
        })()
    };
    // SAFETY: opened above.
    let _ = unsafe { CloseClipboard() };
    result.map_err(|e: windows::core::Error| format!("clipboard: {e}"))
}
