//! Win32 pieces of the desktop presence: the layered orb window, the tray
//! icon, the shortcut registration and popup menus.
use crate::desktop::{self, Area, Hotkey, Keyboard, Orb};
use std::cell::Cell;
use std::time::Instant;
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

/// Sent to the main window: the orb was clicked, right-clicked or moved.
pub const WM_ORB: u32 = WM_APP + 2;
pub const ORB_CLICK: usize = 1;
pub const ORB_MENU: usize = 2;
pub const ORB_MOVED: usize = 3;
/// The microphone button on the orb.
pub const ORB_TALK: usize = 4;
pub const WM_TRAY: u32 = WM_APP + 3;
pub const HOTKEY_ID: i32 = 1;

const ORB_SIZE: i32 = 60;

/// Cursor and window position when the button went down, and whether it moved.
type Drag = (POINT, (i32, i32), bool);

thread_local! {
    static OWNER: Cell<isize> = const { Cell::new(0) };
    static STATE: Cell<Orb> = const { Cell::new(Orb::Idle) };
    static MIC: Cell<bool> = const { Cell::new(false) };
    static DRAG: Cell<Option<Drag>> = const { Cell::new(None) };
    static START: Instant = Instant::now();
}

pub struct SystemKeys(pub HWND);

impl Keyboard for SystemKeys {
    fn register(&mut self, key: &Hotkey) -> bool {
        let mut mods = MOD_NOREPEAT;
        for (on, flag) in [
            (key.ctrl, MOD_CONTROL),
            (key.alt, MOD_ALT),
            (key.shift, MOD_SHIFT),
            (key.win, MOD_WIN),
        ] {
            if on {
                mods |= flag;
            }
        }
        // SAFETY: the window belongs to this thread.
        unsafe { RegisterHotKey(Some(self.0), HOTKEY_ID, mods, key.key) }.is_ok()
    }
    fn unregister(&mut self) {
        // SAFETY: as above.
        let _ = unsafe { UnregisterHotKey(Some(self.0), HOTKEY_ID) };
    }
}

/// The work area (screen minus taskbar) of the monitor nearest to `point`.
pub fn work_area(point: (i32, i32)) -> Area {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info is sized and lives for the call.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: point.0, y: point.1 }, MONITOR_DEFAULTTONEAREST);
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcWork;
            return (r.left, r.top, r.right, r.bottom);
        }
    }
    (0, 0, 1280, 720)
}

pub fn position(hwnd: HWND) -> (i32, i32) {
    let mut r = Default::default();
    // SAFETY: r lives for the call.
    let _ = unsafe { GetWindowRect(hwnd, &mut r) };
    (r.left, r.top)
}

pub fn scaled(hwnd: HWND, value: i32) -> i32 {
    // SAFETY: a plain query.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    value * dpi as i32 / 96
}

/// Creates the hidden orb. `owner` receives [`WM_ORB`].
pub fn create_orb(owner: HWND, saved: Option<(i32, i32)>) -> windows::core::Result<HWND> {
    OWNER.set(owner.0 as isize);
    // SAFETY: class and window setup on the UI thread.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("PrimusOrb");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(orb_proc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_HAND)?,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!("Primus orb"),
            WS_POPUP,
            saved.map_or(0, |p| p.0),
            saved.map_or(0, |p| p.1),
            ORB_SIZE,
            ORB_SIZE,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        place_orb(hwnd, saved);
        Ok(hwnd)
    }
}

/// Puts the orb at `saved`, or the default spot, on a monitor that exists.
pub fn place_orb(hwnd: HWND, saved: Option<(i32, i32)>) {
    if let Some((x, y)) = saved {
        move_to(hwnd, (x, y), None);
    }
    let size = scaled(hwnd, ORB_SIZE);
    let area = work_area(saved.unwrap_or((0, 0)));
    let target = saved.map_or_else(
        || desktop::default_position(size, area),
        |p| desktop::clamp(p, (size, size), area),
    );
    move_to(hwnd, target, Some((size, size)));
    paint(hwnd);
}

fn move_to(hwnd: HWND, at: (i32, i32), size: Option<(i32, i32)>) {
    let (w, h) = size.unwrap_or_default();
    let keep = if size.is_none() {
        SWP_NOSIZE
    } else {
        SET_WINDOW_POS_FLAGS(0)
    };
    // SAFETY: our own window.
    let _ = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), at.0, at.1, w, h, SWP_NOACTIVATE | keep) };
}

/// Shows or hides the orb; the animation timer only runs while it is visible.
pub fn show_orb(hwnd: HWND, visible: bool) {
    // SAFETY: our own window and timer.
    unsafe {
        if visible {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetTimer(Some(hwnd), 1, 50, None);
            paint(hwnd);
        } else {
            let _ = KillTimer(Some(hwnd), 1);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub fn set_orb(hwnd: HWND, state: Orb) {
    if STATE.replace(state) != state {
        paint(hwnd);
    }
}

/// The open-microphone dot on the orb, and the same in words on the tray icon.
pub fn set_microphone(owner: HWND, orb: HWND, open: bool) {
    if MIC.replace(open) == open {
        return;
    }
    paint(orb);
    let mut data = tray_data(owner);
    data.uFlags = NIF_TIP;
    let tip = if open { "Primus: microphone on" } else { "Primus" };
    data.szTip.fill(0);
    for (to, from) in data.szTip.iter_mut().zip(tip.encode_utf16()) {
        *to = from;
    }
    // SAFETY: data is complete.
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
}

fn bitmap_info(size: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            // Negative: rows top to bottom.
            biHeight: -size,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// A 32-bit bitmap holding the orb.
fn orb_bitmap(state: Orb, t: f32, size: i32) -> Option<HBITMAP> {
    let mut pixels = desktop::orb_pixels(state, t, size as usize);
    // Not on the tray icon, which is too small to hold a button.
    if size >= ORB_SIZE {
        desktop::talk_badge(&mut pixels, size as usize, MIC.get());
    }
    if MIC.get() {
        desktop::mic_dot(&mut pixels, size as usize);
    }
    let mut bits = std::ptr::null_mut();
    // SAFETY: the section holds size * size 32-bit pixels, exactly what is copied.
    unsafe {
        let bitmap = CreateDIBSection(None, &bitmap_info(size), DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u32>(), pixels.len());
        Some(bitmap)
    }
}

fn paint(hwnd: HWND) {
    let size = scaled(hwnd, ORB_SIZE);
    let t = START.with(|s| s.elapsed().as_secs_f32());
    let Some(bitmap) = orb_bitmap(STATE.get(), t, size) else {
        return;
    };
    // SAFETY: every GDI object created here is released before returning.
    unsafe {
        let dc = CreateCompatibleDC(None);
        let previous = SelectObject(dc, bitmap.into());
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
            ..Default::default()
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            None,
            None,
            Some(&SIZE { cx: size, cy: size }),
            Some(dc),
            Some(&POINT::default()),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        SelectObject(dc, previous);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(bitmap.into());
    }
}

fn tell_owner(what: usize) {
    let owner = HWND(OWNER.get() as *mut _);
    // SAFETY: posting to a closed window only fails.
    let _ = unsafe { PostMessageW(Some(owner), WM_ORB, WPARAM(what), LPARAM(0)) };
}

fn cursor() -> POINT {
    let mut p = POINT::default();
    // SAFETY: p lives for the call.
    let _ = unsafe { GetCursorPos(&mut p) };
    p
}

extern "system" fn orb_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        // Never take keyboard focus from the application in use.
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER | WM_DPICHANGED => paint(h),
        WM_LBUTTONDOWN => {
            DRAG.set(Some((cursor(), position(h), false)));
            // SAFETY: our own window.
            unsafe { SetCapture(h) };
        }
        WM_MOUSEMOVE => {
            if let Some((from, origin, moved)) = DRAG.get() {
                let now = cursor();
                let (dx, dy) = (now.x - from.x, now.y - from.y);
                if moved || dx.abs() + dy.abs() > scaled(h, 6) {
                    DRAG.set(Some((from, origin, true)));
                    move_to(h, (origin.0 + dx, origin.1 + dy), None);
                }
            }
        }
        WM_LBUTTONUP => {
            if let Some((_, _, moved)) = DRAG.take() {
                // SAFETY: releasing our own capture.
                let _ = unsafe { ReleaseCapture() };
                if moved {
                    place_orb(h, Some(position(h)));
                    tell_owner(ORB_MOVED);
                } else {
                    let (x, y) = (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32);
                    let talk = desktop::on_talk_button(x, y, scaled(h, ORB_SIZE) as usize);
                    tell_owner(if talk { ORB_TALK } else { ORB_CLICK });
                }
            }
        }
        WM_RBUTTONUP => tell_owner(ORB_MENU),
        // SAFETY: default handling.
        _ => return unsafe { DefWindowProcW(h, m, w, l) },
    }
    LRESULT(0)
}

fn tray_data(owner: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: owner,
        uID: 1,
        ..Default::default()
    }
}

/// The orb as an icon, for the notification area.
fn icon() -> Option<HICON> {
    let color = orb_bitmap(Orb::Idle, 1.0, 32)?;
    // SAFETY: CreateIconIndirect copies both bitmaps, which are then deleted.
    unsafe {
        let mask = CreateBitmap(32, 32, 1, 1, None);
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: true.into(),
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        });
        let _ = DeleteObject(mask.into());
        let _ = DeleteObject(color.into());
        icon.ok()
    }
}

pub fn add_tray(owner: HWND) -> bool {
    let mut data = tray_data(owner);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = icon().unwrap_or_default();
    for (to, from) in data.szTip.iter_mut().zip("Primus".encode_utf16()) {
        *to = from;
    }
    // SAFETY: data is complete; the shell copies the icon.
    unsafe {
        let added = Shell_NotifyIconW(NIM_ADD, &data).as_bool();
        let _ = DestroyIcon(data.hIcon);
        added
    }
}

/// A Windows notification from the tray icon.
pub fn notify(owner: HWND, title: &str, text: &str) {
    let mut data = tray_data(owner);
    data.uFlags = NIF_INFO;
    data.dwInfoFlags = NIIF_INFO;
    // Both fields end with a zero: the last unit is never written.
    let fill = |to: &mut [u16], from: &str| {
        to.fill(0);
        let room = to.len() - 1;
        for (to, from) in to[..room].iter_mut().zip(from.encode_utf16()) {
            *to = from;
        }
    };
    fill(&mut data.szInfoTitle, title);
    fill(&mut data.szInfo, text);
    // SAFETY: data is complete.
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
}

pub fn remove_tray(owner: HWND) {
    // SAFETY: identifies the icon by window and id.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &tray_data(owner)) };
}

/// Shows a menu at the cursor and returns the chosen id, or 0. An item is
/// `(id, label, enabled)`.
pub fn menu(owner: HWND, items: &[(usize, &str, bool)]) -> usize {
    // SAFETY: the menu is destroyed before returning; labels outlive AppendMenuW.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
        for (id, label, enabled) in items {
            let wide: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
            let flags = if *enabled { MF_STRING } else { MF_STRING | MF_GRAYED };
            let _ = AppendMenuW(menu, flags, *id, PCWSTR(wide.as_ptr()));
        }
        let at = cursor();
        // Without this the menu does not close when clicking elsewhere.
        let _ = SetForegroundWindow(owner);
        let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, None, owner, None);
        let _ = DestroyMenu(menu);
        chosen.0 as usize
    }
}

/// The real system calls, on a desktop session. Nothing is captured.
#[cfg(test)]
mod system_tests {
    use super::*;
    use crate::desktop::Shortcut;

    fn window() -> HWND {
        // SAFETY: a hidden window of a built-in class, used as the owner.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("test"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap()
    }

    #[test]
    fn shortcut_registers_conflicts_and_releases() {
        let (mine, other) = (window(), window());
        let key = Hotkey::parse("Ctrl+Alt+Shift+F11").unwrap();
        let mut first = Shortcut::default();
        first.set(&mut SystemKeys(mine), key.clone()).unwrap();
        let mut second = Shortcut::default();
        assert!(second.set(&mut SystemKeys(other), key.clone()).is_err());
        first.release(&mut SystemKeys(mine));
        second.set(&mut SystemKeys(other), key).unwrap();
        second.release(&mut SystemKeys(other));
    }

    #[test]
    fn orb_shows_on_screen_and_hides() {
        let orb = create_orb(window(), Some((99_999, 99_999))).unwrap();
        let (x, y) = position(orb);
        let area = work_area((x, y));
        assert!(x >= area.0 && x < area.2 && y >= area.1 && y < area.3, "{x},{y}");
        show_orb(orb, true);
        set_orb(orb, Orb::Processing);
        // SAFETY: a plain query.
        assert!(unsafe { IsWindowVisible(orb) }.as_bool());
        show_orb(orb, false);
        // SAFETY: as above.
        assert!(!unsafe { IsWindowVisible(orb) }.as_bool());
    }
}
