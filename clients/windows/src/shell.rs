//! Primus chat window: a Win32 frame hosting one WebView2 view of the bundled
//! page (`assets/chat.html`). The page only draws and sends JSON requests;
//! `crate::chat` decides, and the Gemini provider bridge generates. A second
//! view is the floating prompt; `crate::floating` adds the orb, tray and shortcut.
use crate::chat::{Action, Chat, Host, valid_model};
use crate::conversation::Store;
use crate::desktop::{self, CaptureDuration, Facts, Hotkey, Orb, Settings, Shortcut};
use crate::floating::{self, SystemKeys};
use crate::provider::ImageInput;
use crate::provider::{self, ChatMessage, ChatProvider, Event};
use crate::screen_permission::ScreenPermission;
use freefall_client_core::backend::Capture;
use freefall_client_core::privacy::CapturePlan;
use std::{
    cell::{Cell, OnceCell, RefCell},
    fs,
    path::PathBuf,
    result::Result,
    sync::mpsc::{self, Receiver, Sender},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
    time::{Instant, SystemTime},
};
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    Win32::{
        Foundation::{E_POINTER, ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmFlush, DwmSetWindowAttribute},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree},
            LibraryLoader::GetModuleHandleW,
            Threading::CreateMutexW,
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

const PAGE: &str = include_str!("../assets/chat.html");
const PROMPT: &str = include_str!("../assets/prompt.html");
const WM_PROVIDER: u32 = WM_APP + 1;
/// Ask for screen approval outside any WebView2 callback.
const WM_INSPECT: u32 = WM_APP + 4;
/// A second launch asks the running one to show itself.
const WM_SHOW_MAIN: u32 = WM_APP + 5;
const ERROR_TIMER: usize = 2;
const AUTH_TIMER: usize = 3;
const PROMPT_SIZE: (i32, i32) = (420, 230);
const PROMPT_TALL: i32 = 420;

const OPEN: usize = 1;
const INSPECT: usize = 2;
const SETTINGS: usize = 3;
const TOGGLE_ORB: usize = 4;
const PAUSE: usize = 5;
const EXIT: usize = 6;

fn capture_token_current(epoch: &AtomicU64, token: u64) -> bool {
    epoch.load(Ordering::SeqCst) == token
}

enum Reply {
    Delta(u64, String),
    Finished(u64, Option<String>),
    Captured {
        generation: u64,
        token: u64,
        model: String,
        key: String,
        turns: Vec<(String, String)>,
        result: Result<ImageInput, String>,
    },
}

struct App {
    chat: Chat,
    host: Windows,
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
    capture_epoch: Arc<AtomicU64>,
    settings: Settings,
    screen_permission: ScreenPermission,
    shortcut: Shortcut,
    /// Why the shortcut is not working, shown in Settings.
    shortcut_error: Option<String>,
    paused: bool,
    failed: bool,
    /// The running conversation was started from the floating prompt.
    from_prompt: bool,
    /// A screen question waiting for approval.
    pending: Option<String>,
    capturing: bool,
    /// The main window was visible when a capture hid it.
    restore_main: bool,
    /// The window in use before the prompt opened.
    previous: isize,
}

#[derive(Clone)]
struct View {
    hwnd: HWND,
    controller: ICoreWebView2Controller,
    view: ICoreWebView2,
}

struct Ui {
    main: View,
    prompt: View,
    orb: HWND,
}

// Everything runs on the UI thread; provider threads only use the channel.
// The windows are apart from the state so that window messages raised while
// the state is borrowed can still lay out and draw.
thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static UI: OnceCell<Ui> = const { OnceCell::new() };
    static APPROVING: Cell<bool> = const { Cell::new(false) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

fn with_app(f: impl FnOnce(&mut App)) {
    APP.with(|cell| {
        if let Ok(mut app) = cell.try_borrow_mut()
            && let Some(app) = app.as_mut()
        {
            f(app)
        }
    })
}

fn with_ui(f: impl FnOnce(&Ui)) {
    UI.with(|ui| {
        if let Some(ui) = ui.get() {
            f(ui)
        }
    })
}

fn post(view: &View, value: &serde_json::Value) {
    let json = HSTRING::from(value.to_string());
    // SAFETY: the view lives on this thread; json outlives the call.
    let _ = unsafe { view.view.PostWebMessageAsJson(&json) };
}

/// Sends to the main page, and to the prompt while it owns the conversation.
fn emit(app: &App, value: &serde_json::Value) {
    with_ui(|ui| {
        post(&ui.main, value);
        if app.from_prompt {
            post(&ui.prompt, value);
        }
    });
}

fn visible(hwnd: HWND) -> bool {
    // SAFETY: a plain query.
    unsafe { IsWindowVisible(hwnd) }.as_bool()
}

/// Shows a window and redraws its view; one created or laid out while hidden
/// can stay blank until its visibility and bounds are set again.
fn reveal(view: &View, command: SHOW_WINDOW_CMD) {
    // SAFETY: our own window and controller.
    unsafe {
        let _ = ShowWindow(view.hwnd, command);
        let _ = view.controller.SetIsVisible(false);
        let _ = view.controller.SetIsVisible(true);
        resize(view.hwnd, &view.controller);
        let _ = view.controller.NotifyParentWindowPositionChanged();
    }
}

fn focus(view: &View) {
    // SAFETY: as above.
    unsafe {
        let _ = SetForegroundWindow(view.hwnd);
        let _ = view.controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
    }
}

fn open_main() {
    with_ui(|ui| {
        // SAFETY: a plain query.
        let minimized = unsafe { IsIconic(ui.main.hwnd) }.as_bool();
        reveal(&ui.main, if minimized { SW_RESTORE } else { SW_SHOW });
        focus(&ui.main);
    });
}

fn refresh_orb() {
    with_app(|app| {
        let mut prompt_open = false;
        with_ui(|ui| prompt_open = visible(ui.prompt.hwnd));
        let state = Orb::from_facts(Facts {
            prompt_open,
            approving: APPROVING.get(),
            capturing: app.capturing,
            busy: app.chat.is_busy(),
            replying: app.chat.is_replying(),
            failed: app.failed,
            paused: app.paused,
            screen_authorized: app
                .screen_permission
                .remaining(Instant::now(), SystemTime::now())
                .is_some(),
        });
        with_ui(|ui| floating::set_orb(ui.orb, state));
    });
}

struct Windows;

impl Host for Windows {
    fn api_key(&self) -> Option<String> {
        crate::credential::read().ok().flatten()
    }
    fn save_key(&mut self, key: &str) -> Result<(), String> {
        crate::credential::write(key).map_err(|_| "Windows Credential Manager could not save the API key.".into())
    }
    fn remove_key(&mut self) {
        crate::credential::delete();
    }
    fn save_model(&mut self, model: &str) -> Result<(), String> {
        let mut settings = load_settings();
        settings.model = Some(model.into());
        save_settings(&settings)
    }
}

fn settings_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("Primus").join("settings.ini"))
}

fn load_settings() -> Settings {
    settings_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|text| Settings::parse(&text))
        .unwrap_or_default()
}

fn save_settings(settings: &Settings) -> Result<(), String> {
    let path = settings_path().ok_or("Could not find the user settings folder.")?;
    path.parent()
        .ok_or("Invalid settings path.")
        .and_then(|d| fs::create_dir_all(d).map_err(|_| "Could not create the settings folder."))
        .and_then(|_| fs::write(&path, settings.serialize()).map_err(|_| "Could not save the settings."))
        .map_err(Into::into)
}

fn local_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Primus"))
}

/// Startup trail in `%LOCALAPPDATA%\Primus\startup.log`. Never holds chat
/// text or the key.
fn log(line: &str) {
    if let Some(dir) = local_dir()
        && fs::create_dir_all(&dir).is_ok()
        && let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("startup.log"))
    {
        let _ = std::io::Write::write_fmt(&mut file, format_args!("{line}\n"));
    }
}

fn load_model() -> String {
    load_settings()
        .model
        .filter(|v| valid_model(v))
        .unwrap_or_else(|| "gemini-2.5-flash".into())
}

fn perform(app: &mut App, hwnd: HWND, actions: Vec<Action>) {
    for action in actions {
        match action {
            Action::Emit(value) => emit(app, &value),
            Action::Cancel => {
                provider::cancel();
                app.capture_epoch.fetch_add(1, Ordering::SeqCst);
                restore_after_capture(app);
            }
            Action::InspectScreen {
                generation,
                model,
                key,
                turns,
            } => {
                let token = app.capture_epoch.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
                capture_screen(
                    app.tx.clone(),
                    app.capture_epoch.clone(),
                    hwnd,
                    generation,
                    token,
                    model,
                    key,
                    turns,
                );
            }
            Action::Generate {
                generation,
                model,
                key,
                turns,
            } => generate(app.tx.clone(), hwnd, generation, model, key, turns),
        }
    }
}

fn generate(tx: Sender<Reply>, hwnd: HWND, generation: u64, model: String, key: String, turns: Vec<(String, String)>) {
    generate_request(tx, hwnd, generation, model, key, turns, None, None)
}

fn generate_request(
    tx: Sender<Reply>,
    hwnd: HWND,
    generation: u64,
    model: String,
    key: String,
    turns: Vec<(String, String)>,
    image: Option<ImageInput>,
    capture: Option<(Arc<AtomicU64>, u64)>,
) {
    let window = hwnd.0 as usize;
    let wake = move || {
        // SAFETY: posting to a closed window only fails.
        let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_PROVIDER, WPARAM(0), LPARAM(0)) };
    };
    let messages: Vec<ChatMessage> = turns
        .into_iter()
        .map(|(role, content)| ChatMessage { role, content })
        .collect();
    let worker_tx = tx.clone();
    let launched = thread::Builder::new().name("primus-gemini".into()).spawn(move || {
        let mut outcome = None;
        let mut on_event = |e| match e {
            Event::Delta(d) => {
                if capture
                    .as_ref()
                    .is_some_and(|(epoch, token)| !capture_token_current(epoch, *token))
                {
                    return;
                }
                let _ = worker_tx.send(Reply::Delta(generation, d));
                wake();
            }
            Event::Complete => outcome = Some(None),
            Event::Error(e) => outcome = Some(Some(e)),
        };
        let result = if let Some(image) = image {
            provider::GeminiProvider.stream_with_images(&model, &key, &messages, &[image], &mut on_event)
        } else {
            provider::GeminiProvider.stream(&model, &key, &messages, &mut on_event)
        };
        let error = match result {
            Err(e) => Some(e),
            Ok(()) => outcome.unwrap_or_else(|| Some("Gemini connection ended before completion.".into())),
        };
        let _ = worker_tx.send(Reply::Finished(generation, error));
        wake();
    });
    if launched.is_err() {
        let _ = tx.send(Reply::Finished(
            generation,
            Some("Could not start the worker thread.".into()),
        ));
        wake();
    }
}

fn capture_screen(
    tx: Sender<Reply>,
    epoch: Arc<AtomicU64>,
    hwnd: HWND,
    generation: u64,
    token: u64,
    model: String,
    key: String,
    turns: Vec<(String, String)>,
) {
    let window = hwnd.0 as usize;
    let wake = move || {
        let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_PROVIDER, WPARAM(0), LPARAM(0)) };
    };
    let worker_tx = tx.clone();
    let launched = thread::Builder::new()
        .name("primus-screen-capture".into())
        .spawn(move || {
            if !capture_token_current(&epoch, token) {
                return;
            }
            // Let the desktop redraw without the hidden Primus windows.
            thread::sleep(Duration::from_millis(350));
            if !capture_token_current(&epoch, token) {
                return;
            }
            let result = (|| {
                crate::win::init()?;
                let mut capture = crate::win::capture::WinCapture::new(None)?;
                let bounds = capture
                    .display_bounds(1)
                    .ok_or("capture: primary display unavailable")?;
                let frame = capture.grab(
                    1,
                    &CapturePlan {
                        region: bounds,
                        keep: None,
                        windows: None,
                    },
                )?;
                if frame.jpeg.is_empty() {
                    return Err("capture: no image data".into());
                }
                Ok(ImageInput {
                    mime_type: "image/jpeg",
                    jpeg: frame.jpeg,
                    width: frame.width,
                    height: frame.height,
                })
            })();
            if capture_token_current(&epoch, token) {
                let _ = worker_tx.send(Reply::Captured {
                    generation,
                    token,
                    model,
                    key,
                    turns,
                    result,
                });
                wake();
            }
        });
    if launched.is_err() {
        let _ = tx.send(Reply::Finished(
            generation,
            Some("Could not start the screen capture worker.".into()),
        ));
        wake();
    }
}

#[cfg(test)]
mod screen_tests {
    use super::*;
    #[test]
    fn cancelled_capture_token_cannot_reach_provider() {
        let epoch = AtomicU64::new(9);
        assert!(capture_token_current(&epoch, 9));
        epoch.fetch_add(1, Ordering::SeqCst);
        assert!(!capture_token_current(&epoch, 9));
    }
}

fn resize(hwnd: HWND, controller: &ICoreWebView2Controller) {
    let mut bounds = RECT::default();
    // SAFETY: hwnd and controller belong to this thread.
    unsafe {
        if GetClientRect(hwnd, &mut bounds).is_ok() {
            let _ = controller.SetBounds(bounds);
        }
    }
}

/// Hides every Primus window so the capture shows the user's own work.
fn hide_for_capture(app: &mut App) {
    app.capturing = true;
    with_ui(|ui| {
        app.restore_main = visible(ui.main.hwnd);
        floating::show_orb(ui.orb, false);
        // SAFETY: our own windows.
        unsafe {
            let _ = ShowWindow(ui.prompt.hwnd, SW_HIDE);
            let _ = ShowWindow(ui.main.hwnd, SW_HIDE);
            let _ = DwmFlush();
        }
    });
}

fn restore_after_capture(app: &mut App) {
    if !std::mem::take(&mut app.capturing) {
        return;
    }
    with_ui(|ui| {
        floating::show_orb(ui.orb, app.settings.orb);
        if app.restore_main {
            reveal(&ui.main, SW_SHOWNA);
        }
        if app.from_prompt {
            reveal(&ui.prompt, SW_SHOW);
            focus(&ui.prompt);
        }
    });
}

fn drain(app: &mut App, hwnd: HWND) {
    while let Ok(reply) = app.rx.try_recv() {
        let actions = match reply {
            Reply::Delta(g, text) => app.chat.delta(g, &text),
            Reply::Finished(g, error) => {
                if error.is_some() {
                    app.failed = true;
                    // SAFETY: a one-shot timer on our own window.
                    unsafe { SetTimer(Some(hwnd), ERROR_TIMER, 4000, None) };
                }
                app.chat.finished(g, error, &app.host)
            }
            Reply::Captured {
                generation,
                token,
                model,
                key,
                turns,
                result,
            } => {
                if token != app.capture_epoch.load(Ordering::SeqCst) {
                    continue;
                }
                restore_after_capture(app);
                match result {
                    Ok(image) => {
                        generate_request(
                            app.tx.clone(),
                            hwnd,
                            generation,
                            model,
                            key,
                            turns,
                            Some(image),
                            Some((app.capture_epoch.clone(), token)),
                        );
                        continue;
                    }
                    Err(error) => {
                        app.chat
                            .finished(generation, Some(format!("Screen capture failed: {error}")), &app.host)
                    }
                }
            }
        };
        perform(app, hwnd, actions);
    }
}

/// The shortcut or the orb.
fn activate(hwnd: HWND) {
    let mut open = None;
    with_app(|app| {
        if !app.paused && !app.capturing && !APPROVING.get() {
            open = Some(app.settings.open_main);
        }
    });
    match open {
        Some(true) => open_main(),
        Some(false) => open_prompt(hwnd),
        None => {}
    }
}

fn open_prompt(hwnd: HWND) {
    with_app(|app| {
        with_ui(|ui| {
            // A repeated press only focuses the prompt that is already open.
            if visible(ui.prompt.hwnd) {
                focus(&ui.prompt);
                return;
            }
            // SAFETY: a plain query.
            let current = unsafe { GetForegroundWindow() };
            if current != hwnd && current != ui.prompt.hwnd {
                app.previous = current.0 as isize;
            }
            // An answer still streaming stays in view.
            if !app.chat.is_busy() {
                app.from_prompt = false;
                post(&ui.prompt, &serde_json::json!({"type":"reset"}));
            }
            let at = floating::position(ui.orb);
            let area = floating::work_area(at);
            let size = (
                floating::scaled(ui.prompt.hwnd, PROMPT_SIZE.0),
                floating::scaled(ui.prompt.hwnd, PROMPT_SIZE.1),
            );
            // Beside the orb, on whichever side has room.
            let left = at.0 - size.0 - 8;
            let x = if left >= area.0 {
                left
            } else {
                at.0 + floating::scaled(ui.orb, 68)
            };
            let (x, y) = desktop::clamp((x, at.1 - size.1 / 2), size, area);
            // SAFETY: our own window.
            unsafe {
                let _ = SetWindowPos(ui.prompt.hwnd, Some(HWND_TOPMOST), x, y, size.0, size.1, SWP_NOACTIVATE);
            }
            reveal(&ui.prompt, SW_SHOW);
            focus(&ui.prompt);
            post(&ui.prompt, &serde_json::json!({"type":"open"}));
        });
    });
    refresh_orb();
}

fn grow_prompt() {
    with_ui(|ui| {
        let at = floating::position(ui.prompt.hwnd);
        let size = (
            floating::scaled(ui.prompt.hwnd, PROMPT_SIZE.0),
            floating::scaled(ui.prompt.hwnd, PROMPT_TALL),
        );
        let (x, y) = desktop::clamp(at, size, floating::work_area(at));
        // SAFETY: our own window.
        unsafe {
            let _ = SetWindowPos(ui.prompt.hwnd, None, x, y, size.0, size.1, SWP_NOZORDER);
        }
        resize(ui.prompt.hwnd, &ui.prompt.controller);
    });
}

fn dismiss_prompt(hwnd: HWND) {
    let mut previous = 0;
    with_app(|app| {
        if app.from_prompt {
            let actions = app.chat.handle(r#"{"type":"stop"}"#, &mut app.host);
            perform(app, hwnd, actions);
            app.from_prompt = false;
        }
        app.pending = None;
        previous = app.previous;
    });
    with_ui(|ui| {
        // SAFETY: a stale window handle only makes the call fail.
        unsafe {
            let _ = ShowWindow(ui.prompt.hwnd, SW_HIDE);
            let _ = SetForegroundWindow(HWND(previous as *mut _));
        }
    });
    refresh_orb();
}

/// A question, from either page. Screen questions wait for approval first.
fn ask(hwnd: HWND, text: &str, screen: bool, from_prompt: bool) {
    with_app(|app| {
        if app.chat.is_busy() || app.capturing || APPROVING.get() || app.pending.is_some() {
            with_ui(|ui| {
                let page = if from_prompt { &ui.prompt } else { &ui.main };
                post(
                    page,
                    &serde_json::json!({"type":"notice","text":"Primus is still busy with the last request."}),
                );
            });
            return;
        }
        app.from_prompt = from_prompt;
        app.failed = false;
        if from_prompt {
            let actions = app.chat.handle(r#"{"type":"new"}"#, &mut app.host);
            perform(app, hwnd, actions);
            grow_prompt();
        }
        if screen && app.host.api_key().is_some() {
            app.pending = Some(text.into());
            if app
                .screen_permission
                .authorizes(true, Instant::now(), SystemTime::now())
            {
                let request =
                    serde_json::json!({"type":"inspect","text":app.pending.take().unwrap_or_default()}).to_string();
                let actions = app.chat.handle(&request, &mut app.host);
                if actions.iter().any(|a| matches!(a, Action::InspectScreen { .. })) {
                    hide_for_capture(app);
                }
                perform(app, hwnd, actions);
            } else {
                // SAFETY: our own window.
                let _ = unsafe { PostMessageW(Some(hwnd), WM_INSPECT, WPARAM(0), LPARAM(0)) };
            }
        } else {
            // Without a key, `inspect` only reports that one is needed.
            let kind = if screen { "inspect" } else { "send" };
            let request = serde_json::json!({"type":kind,"text":text}).to_string();
            let actions = app.chat.handle(&request, &mut app.host);
            perform(app, hwnd, actions);
        }
    });
    refresh_orb();
}

/// The permission boundary: each capture follows a direct user request. A temporary
/// grant only removes this dialog; it never schedules or triggers a capture.
fn approve_inspection(hwnd: HWND) {
    let mut text = None;
    let mut from_prompt = false;
    with_app(|app| (text, from_prompt) = (app.pending.take(), app.from_prompt));
    let Some(text) = text else { return };
    if APPROVING.replace(true) {
        return;
    }
    refresh_orb();
    let mut asker = hwnd;
    with_ui(|ui| asker = if from_prompt { ui.prompt.hwnd } else { ui.main.hwnd });
    let duration = screen_approval_dialog(asker);
    APPROVING.set(false);
    with_app(|app| {
        let Some(duration) = duration else {
            emit(app, &serde_json::json!({"type":"permissionDenied"}));
            return;
        };
        if let Some(seconds) = duration.seconds() {
            app.screen_permission
                .grant(Duration::from_secs(seconds), Instant::now(), SystemTime::now());
            unsafe {
                SetTimer(Some(hwnd), AUTH_TIMER, 1000, None);
            }
            emit(
                app,
                &serde_json::json!({"type":"notice","text":format!("Screen access approved for {}. Captures still happen only when you ask.", duration_label(&duration))}),
            );
        }
        let request = serde_json::json!({"type":"inspect","text":text}).to_string();
        let actions = app.chat.handle(&request, &mut app.host);
        if actions.iter().any(|a| matches!(a, Action::InspectScreen { .. })) {
            hide_for_capture(app);
        }
        perform(app, hwnd, actions);
    });
    refresh_orb();
}

fn duration_label(duration: &CaptureDuration) -> String {
    match duration {
        CaptureDuration::AskEveryTime => "this request".into(),
        CaptureDuration::Minutes(m) | CaptureDuration::CustomMinutes(m) => {
            if *m == 60 {
                "1 hour".into()
            } else {
                format!("{m} minutes")
            }
        }
    }
}

fn screen_approval_dialog(parent: HWND) -> Option<CaptureDuration> {
    use windows::Win32::UI::Controls::*;
    let custom = load_settings().capture_duration;
    let custom_text = match custom {
        CaptureDuration::CustomMinutes(m) => format!("Use preferred duration ({m} minutes)"),
        _ => "Use preferred duration from Settings".into(),
    };
    let labels = [
        "Allow this request only",
        "Allow explicit requests for 5 minutes",
        "Allow explicit requests for 10 minutes",
        "Allow explicit requests for 15 minutes",
        "Allow explicit requests for 30 minutes",
        "Allow explicit requests for 1 hour",
        custom_text.as_str(),
    ];
    let strings: Vec<HSTRING> = labels.iter().map(|s| HSTRING::from(*s)).collect();
    let buttons: Vec<TASKDIALOG_BUTTON> = strings
        .iter()
        .enumerate()
        .map(|(i, s)| TASKDIALOG_BUTTON {
            nButtonID: (i + 1) as i32,
            pszButtonText: PCWSTR(s.as_ptr()),
        })
        .collect();
    let title = HSTRING::from("Approve screen inspection");
    let instruction = HSTRING::from(
        "Primus will capture the primary display and send it to Gemini for this answer. The image is not saved.",
    );
    let content = HSTRING::from(
        "A temporary choice allows later screen captures only after you explicitly ask Primus to inspect your screen. It does not enable monitoring.",
    );
    let config = TASKDIALOGCONFIG {
        cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: parent,
        dwFlags: TDF_USE_COMMAND_LINKS | TDF_ALLOW_DIALOG_CANCELLATION | TDF_POSITION_RELATIVE_TO_WINDOW,
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        pszMainInstruction: PCWSTR(instruction.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: 1,
        ..Default::default()
    };
    let mut selected = 0;
    // SAFETY: strings and button storage live through the modal call; optional outputs are valid.
    if unsafe { TaskDialogIndirect(&config, Some(&mut selected), None, None) }.is_err() {
        return None;
    }
    match selected {
        1 => Some(CaptureDuration::AskEveryTime),
        2 => Some(CaptureDuration::Minutes(5)),
        3 => Some(CaptureDuration::Minutes(10)),
        4 => Some(CaptureDuration::Minutes(15)),
        5 => Some(CaptureDuration::Minutes(30)),
        6 => Some(CaptureDuration::Minutes(60)),
        7 => Some(custom),
        _ => None,
    }
}

fn desktop_state(app: &App) -> serde_json::Value {
    serde_json::json!({
        "type":"desktop",
        "hotkey":app.settings.hotkey.label(),
        "orb":app.settings.orb,
        "activation":if app.settings.open_main { "main" } else { "prompt" },
        "error":app.shortcut_error,
        "captureDuration":app.settings.capture_duration.setting_value(),
        "customMinutes":match app.settings.capture_duration { CaptureDuration::CustomMinutes(m)=>m,_=>10 },
        "authorizationRemaining":app.screen_permission.remaining(Instant::now(),SystemTime::now()).unwrap_or_default().as_secs(),
    })
}

/// Stores the settings and tells the main page.
fn keep_settings(app: &App) {
    let saved = save_settings(&app.settings);
    with_ui(|ui| {
        floating::show_orb(ui.orb, app.settings.orb && !app.capturing);
        post(&ui.main, &desktop_state(app));
        if let Err(e) = saved {
            post(&ui.main, &serde_json::json!({"type":"notice","text":e}));
        }
    });
}

fn change_desktop(hwnd: HWND, request: &serde_json::Value) {
    with_app(|app| {
        app.settings.model = load_settings().model;
        if let Some(orb) = request["orb"].as_bool() {
            app.settings.orb = orb;
        }
        if let Some(value) = request["captureDuration"].as_str() {
            let custom = request["customMinutes"].as_u64().unwrap_or(10).clamp(1, 1440) as u16;
            app.settings.capture_duration = CaptureDuration::parse(value, custom);
        }
        if request["revokeCaptureAuthorization"].as_bool() == Some(true) {
            app.screen_permission.revoke();
            unsafe {
                let _ = KillTimer(Some(hwnd), AUTH_TIMER);
            }
            with_ui(|ui| {
                post(
                    &ui.main,
                    &serde_json::json!({"type":"notice","text":"Temporary screen authorization revoked."}),
                )
            });
        }
        if let Some(activation) = request["activation"].as_str() {
            app.settings.open_main = activation == "main";
        }
        if request["resetOrb"].as_bool() == Some(true) {
            app.settings.orb_position = None;
            with_ui(|ui| floating::place_orb(ui.orb, None));
        }
        if let Some(text) = request["hotkey"].as_str() {
            let result = match Hotkey::parse(text) {
                Some(next) => app.shortcut.set(&mut SystemKeys(hwnd), next.clone()).map(|()| next),
                None => Err("Use Ctrl, Alt or Win together with a letter, digit, F key or Space.".into()),
            };
            match result {
                Ok(next) => {
                    app.settings.hotkey = next;
                    app.shortcut_error = None;
                }
                Err(e) => {
                    with_ui(|ui| post(&ui.main, &serde_json::json!({"type":"notice","text":e})));
                    app.shortcut_error = Some(e);
                }
            }
        }
        keep_settings(app);
    });
}

fn show_menu(hwnd: HWND) {
    let (mut orb, mut paused) = (true, false);
    with_app(|app| (orb, paused) = (app.settings.orb, app.paused));
    // The menu runs its own message loop, so the state must not be borrowed.
    let chosen = floating::menu(
        hwnd,
        &[
            (OPEN, "Open Primus", true),
            (INSPECT, "Ask about screen", !paused),
            (7, "Revoke screen authorization", true),
            (SETTINGS, "Settings", true),
            (TOGGLE_ORB, if orb { "Hide orb" } else { "Show orb" }, true),
            (
                PAUSE,
                if paused {
                    "Resume activation"
                } else {
                    "Pause activation"
                },
                true,
            ),
            (EXIT, "Exit", true),
        ],
    );
    match chosen {
        OPEN => open_main(),
        INSPECT => {
            let mut ready = false;
            with_app(|app| ready = !app.capturing && !APPROVING.get());
            if ready {
                open_prompt(hwnd);
                with_ui(|ui| post(&ui.prompt, &serde_json::json!({"type":"askScreen"})));
            }
        }
        SETTINGS => {
            open_main();
            with_ui(|ui| post(&ui.main, &serde_json::json!({"type":"openSettings"})));
        }
        7 => change_desktop(hwnd, &serde_json::json!({"revokeCaptureAuthorization":true})),
        TOGGLE_ORB => change_desktop(hwnd, &serde_json::json!({"orb":!orb})),
        PAUSE => {
            with_app(|app| app.paused = !paused);
            refresh_orb();
        }
        // SAFETY: our own window.
        EXIT => {
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        _ => {}
    }
}

/// A message from the main page (`from_prompt` false) or the floating prompt.
fn page_message(hwnd: HWND, message: &str, from_prompt: bool) {
    let Ok(request) = serde_json::from_str::<serde_json::Value>(message) else {
        return;
    };
    let text = request["text"].as_str().unwrap_or_default().trim();
    match request["type"].as_str().unwrap_or_default() {
        "send" if !text.is_empty() => return ask(hwnd, text, false, from_prompt),
        "inspect" if !text.is_empty() => return ask(hwnd, text, true, from_prompt),
        "openMain" => {
            // Keep the answer: hide the prompt without stopping the reply.
            with_app(|app| app.from_prompt = false);
            with_ui(|ui| {
                // SAFETY: our own window.
                let _ = unsafe { ShowWindow(ui.prompt.hwnd, SW_HIDE) };
            });
            open_main();
        }
        "cancel" if from_prompt => dismiss_prompt(hwnd),
        "desktop" if !from_prompt => change_desktop(hwnd, &request),
        "ready" if !from_prompt => with_app(|app| {
            log("page script is running");
            let actions = app.chat.handle(message, &mut app.host);
            perform(app, hwnd, actions);
            emit(app, &desktop_state(app));
        }),
        "stop" => with_app(|app| {
            let actions = app.chat.handle(message, &mut app.host);
            perform(app, hwnd, actions);
        }),
        _ if !from_prompt => with_app(|app| {
            app.from_prompt = false;
            let actions = app.chat.handle(message, &mut app.host);
            perform(app, hwnd, actions);
        }),
        _ => {}
    }
    refresh_orb();
}

extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let mut is_prompt = false;
    with_ui(|ui| is_prompt = ui.prompt.hwnd == h);
    match m {
        WM_CLOSE if is_prompt => dismiss_prompt(owner()),
        // Closing keeps Primus in the tray; Exit is in the tray menu.
        WM_CLOSE => {
            // SAFETY: our own window.
            let _ = unsafe { ShowWindow(h, SW_HIDE) };
        }
        WM_DESTROY if !is_prompt => {
            provider::cancel();
            with_app(|app| {
                app.capture_epoch.fetch_add(1, Ordering::SeqCst);
                app.screen_permission.revoke();
                app.shortcut.release(&mut SystemKeys(h));
            });
            floating::remove_tray(h);
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
        }
        WM_SIZE => with_ui(|ui| {
            let view = if is_prompt { &ui.prompt } else { &ui.main };
            resize(h, &view.controller);
        }),
        WM_SETFOCUS => with_ui(|ui| {
            let view = if is_prompt { &ui.prompt } else { &ui.main };
            // SAFETY: our own controller.
            let _ = unsafe { view.controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
        }),
        WM_DPICHANGED => {
            // SAFETY: Windows passes the suggested rectangle in lparam.
            unsafe {
                let r = *(l.0 as *const RECT);
                let _ = SetWindowPos(
                    h,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        WM_PROVIDER => {
            with_app(|app| drain(app, h));
            refresh_orb();
        }
        WM_INSPECT => approve_inspection(h),
        WM_SHOW_MAIN => open_main(),
        WM_HOTKEY if w.0 as i32 == floating::HOTKEY_ID => activate(h),
        floating::WM_ORB => match w.0 {
            floating::ORB_CLICK => activate(h),
            floating::ORB_MENU => show_menu(h),
            floating::ORB_MOVED => with_app(|app| {
                with_ui(|ui| app.settings.orb_position = Some(floating::position(ui.orb)));
                app.settings.model = load_settings().model;
                keep_settings(app);
            }),
            _ => {}
        },
        floating::WM_TRAY => match l.0 as u32 {
            WM_LBUTTONUP => open_main(),
            WM_RBUTTONUP => show_menu(h),
            _ => {}
        },
        WM_TIMER if w.0 == ERROR_TIMER => {
            // SAFETY: our own timer.
            let _ = unsafe { KillTimer(Some(h), ERROR_TIMER) };
            with_app(|app| app.failed = false);
            refresh_orb();
        }
        WM_TIMER if w.0 == AUTH_TIMER => {
            let mut expired = false;
            with_app(|app| {
                expired = app
                    .screen_permission
                    .remaining(Instant::now(), SystemTime::now())
                    .is_none();
                if expired {
                    app.screen_permission.revoke();
                }
                emit(app, &desktop_state(app));
            });
            if expired {
                unsafe {
                    let _ = KillTimer(Some(h), AUTH_TIMER);
                }
                with_app(|app| {
                    emit(
                        app,
                        &serde_json::json!({"type":"notice","text":"Screen authorization expired. Primus will ask before the next screen inspection."}),
                    )
                });
            }
            refresh_orb();
        }
        // Explorer restarted and forgot the icon.
        _ if m != 0 && m == TASKBAR_CREATED.get() && !is_prompt => {
            floating::add_tray(h);
        }
        // SAFETY: default handling.
        _ => return unsafe { DefWindowProcW(h, m, w, l) },
    }
    LRESULT(0)
}

fn owner() -> HWND {
    let mut main = HWND::default();
    with_ui(|ui| main = ui.main.hwnd);
    main
}

fn create_webview(hwnd: HWND) -> webview2_com::Result<View> {
    // The default data folder is next to the exe, which is read only once installed.
    let data = HSTRING::from(
        local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("WebView2")
            .as_os_str(),
    );

    let (tx, rx) = mpsc::channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &data, None, &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |status, environment| {
            status?;
            let _ = tx.send(environment.ok_or_else(|| windows::core::Error::from(E_POINTER)));
            Ok(())
        }),
    )?;
    let environment = rx.recv().map_err(|_| webview2_com::Error::SendError)??;

    let (tx, rx) = mpsc::channel();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            environment
                .CreateCoreWebView2Controller(hwnd, &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |status, controller| {
            status?;
            let _ = tx.send(controller.ok_or_else(|| windows::core::Error::from(E_POINTER)));
            Ok(())
        }),
    )?;
    let controller = rx.recv().map_err(|_| webview2_com::Error::SendError)??;

    // SAFETY: COM calls on the thread that created the objects.
    let view = unsafe {
        let view = controller.CoreWebView2()?;
        let settings = view.Settings()?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;

        // The window shows the bundled page only. Web and file addresses are
        // refused; whatever address the runtime gives our own page passes.
        let mut token = 0;
        view.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    let mut uri = PWSTR::null();
                    args.Uri(&mut uri)?;
                    let address = uri.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(uri.0.cast()));
                    let outside = ["http:", "https:", "file:"].iter().any(|p| address.starts_with(p));
                    let start: String = address.chars().take(40).collect();
                    log(&format!("navigation starting: {start} refused={outside}"));
                    args.SetCancel(outside)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    let mut ok = Default::default();
                    args.IsSuccess(&mut ok)?;
                    let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                    args.WebErrorStatus(&mut status)?;
                    log(&format!(
                        "navigation completed: ok={} status={}",
                        ok.as_bool(),
                        status.0
                    ));
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    args.ProcessFailedKind(&mut kind)?;
                    log(&format!("WebView2 process failed: kind={}", kind.0));
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetHandled(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        view
    };
    Ok(View { hwnd, controller, view })
}

fn listen(owner: HWND, view: &ICoreWebView2, from_prompt: bool) -> windows::core::Result<()> {
    let window = owner.0 as usize;
    let mut token = 0;
    // SAFETY: the handler runs on the UI thread.
    unsafe {
        view.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut raw = PWSTR::null();
                args.TryGetWebMessageAsString(&mut raw)?;
                let message = raw.to_string().unwrap_or_default();
                CoTaskMemFree(Some(raw.0.cast()));
                page_message(HWND(window as *mut _), &message, from_prompt);
                Ok(())
            })),
            &mut token,
        )
    }
}

fn start() -> Result<(), String> {
    let fail = |e: windows::core::Error| e.to_string();
    // SAFETY: standard window setup on the UI thread.
    unsafe {
        // One instance: a second launch shows the first and leaves. The handle
        // stays open for the life of the process.
        CreateMutexW(None, false, w!("Local\\PrimusDesktop")).map_err(fail)?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(running) = FindWindowW(w!("PrimusWebShell"), w!("Primus")) {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let _ = PostMessageW(Some(running), WM_SHOW_MAIN, WPARAM(0), LPARAM(0));
            }
            return Ok(());
        }
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().map_err(fail)?;
        let store = local_dir().and_then(|d| Store::open(d.join("conversations.sqlite3")).ok());
        let instance = GetModuleHandleW(None).map_err(fail)?;
        let class = w!("PrimusWebShell");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(fail)?,
            ..Default::default()
        });
        let create = |title, style, ex, width, height| {
            CreateWindowExW(
                ex,
                class,
                title,
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                width,
                height,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .map_err(fail)
        };
        let hwnd = create(
            w!("Primus"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            WINDOW_EX_STYLE(0),
            1120,
            760,
        )?;
        let prompt_window = create(
            w!("Primus prompt"),
            WS_POPUP | WS_CLIPCHILDREN,
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            PROMPT_SIZE.0,
            PROMPT_SIZE.1,
        )?;
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            prompt_window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            std::ptr::from_ref(&round).cast(),
            size_of_val(&round) as u32,
        );
        let webview = |window| {
            create_webview(window).map_err(|e| {
                format!("Could not start the Microsoft Edge WebView2 Runtime. Install it and try again.\n\n{e:?}")
            })
        };
        let main = webview(hwnd)?;
        let prompt = webview(prompt_window)?;
        listen(hwnd, &main.view, false).map_err(fail)?;
        listen(hwnd, &prompt.view, true).map_err(fail)?;
        resize(hwnd, &main.controller);
        resize(prompt_window, &prompt.controller);

        let settings = load_settings();
        let mut shortcut = Shortcut::default();
        let shortcut_error = shortcut.set(&mut SystemKeys(hwnd), settings.hotkey.clone()).err();
        let orb = floating::create_orb(hwnd, settings.orb_position).map_err(fail)?;
        // Keep Primus's floating windows out of any screenshot, on top of
        // hiding them for its own captures.
        for window in [orb, prompt_window] {
            let _ = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
        }
        TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        if !floating::add_tray(hwnd) {
            log("could not add the tray icon");
        }
        floating::show_orb(orb, settings.orb);

        let (tx, rx) = mpsc::channel();
        APP.with(|cell| {
            *cell.borrow_mut() = Some(App {
                chat: Chat::new(store, load_model()),
                host: Windows,
                tx,
                rx,
                capture_epoch: Arc::new(AtomicU64::new(0)),
                settings,
                screen_permission: ScreenPermission::default(),
                shortcut,
                shortcut_error: shortcut_error.clone(),
                paused: false,
                failed: false,
                from_prompt: false,
                pending: None,
                capturing: false,
                restore_main: false,
                previous: 0,
            })
        });
        main.view.NavigateToString(&HSTRING::from(PAGE)).map_err(fail)?;
        prompt.view.NavigateToString(&HSTRING::from(PROMPT)).map_err(fail)?;
        UI.with(|ui| {
            let _ = ui.set(Ui {
                main: main.clone(),
                prompt,
                orb,
            });
        });
        reveal(&main, SW_SHOW);
        focus(&main);
        if let Some(e) = shortcut_error {
            MessageBoxW(Some(hwnd), &HSTRING::from(e), w!("Primus"), MB_OK | MB_ICONWARNING);
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

/// Runs the window until it is closed. A startup failure is shown in a dialog,
/// because the app has no console.
pub fn run() -> Result<(), String> {
    start().inspect_err(|e| {
        // SAFETY: both strings live for the call.
        unsafe { MessageBoxW(None, &HSTRING::from(e.as_str()), w!("Primus"), MB_OK | MB_ICONERROR) };
    })
}
