//! Primus chat window: a Win32 frame hosting one WebView2 view of the bundled
//! page (`assets/chat.html`). The page only draws and sends JSON requests;
//! `crate::chat` decides, and the Gemini provider bridge generates. A second
//! view is the floating prompt; `crate::floating` adds the orb, tray and shortcut.
use crate::chat::{Action, Chat, Host, valid_model};
use crate::computer::{self, ControlPermission, Plan as ComputerPlan, Scroll, StepAction};
use crate::conversation::Store;
use crate::desktop::{self, CaptureDuration, Facts, Hotkey, Orb, Settings, Shortcut};
use crate::file_host::{self, FileHost, Note, RecycleBin};
use crate::files::{
    access::{self, Access},
    assistant::{Memory, Session},
    plan,
};
use crate::floating::{self, SystemKeys};
use crate::launcher;
use crate::provider::ImageInput;
use crate::provider::{self, ChatMessage, ChatProvider, Event};
use crate::screen_permission::ScreenPermission;
use freefall_client_core::backend::Capture;
use freefall_client_core::backend::{Accessibility, AxAction, Input};
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::{self, CapturePlan, TargetBinding};
use freefall_client_core::protocol::Mode;
use std::{
    cell::{Cell, OnceCell, RefCell},
    fs,
    mem::ManuallyDrop,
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
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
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
const WM_COMPUTER: u32 = WM_APP + 6;
const WM_APPROVE_PLAN: u32 = WM_APP + 7;
const WM_CHAIN: u32 = WM_APP + 8;
const WM_ROUTE: u32 = WM_APP + 9;
/// A request the model is reading: `(message, reply, from_prompt)`.
static ROUTE: std::sync::Mutex<Option<(serde_json::Value, String, bool)>> = std::sync::Mutex::new(None);
const CONTROL_TIMER: usize = 4;
/// The task waiting for its app to open: `(task, window, from_prompt)`.
static CHAIN: std::sync::Mutex<Option<(String, Option<isize>, bool)>> = std::sync::Mutex::new(None);
const WM_ADD_FOLDER: u32 = WM_APP + 10;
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
    ComputerPlanned {
        generation: u64,
        token: u64,
        target: TargetBinding,
        target_hwnd: isize,
        elements: Vec<freefall_client_core::protocol::AxElement>,
        task: Task,
        result: Result<ComputerPlan, String>,
    },
    ComputerProgress(u64, String),
    /// A file request ended. No reply means it was ordinary chat after all.
    FilesDone {
        generation: u64,
        token: u64,
        model: String,
        key: String,
        turns: Vec<(String, String)>,
        memory: Memory,
        changed: bool,
        result: Result<Option<String>, String>,
    },
    ComputerFinished(u64, u64, Result<String, String>),
}

struct PendingComputer {
    generation: u64,
    model: String,
    key: String,
    instruction: String,
    target_hwnd: isize,
}

/// One computer request across the plans it takes.
#[derive(Clone)]
struct Task {
    model: String,
    key: String,
    instruction: String,
    /// Plans already run.
    round: usize,
    done: Vec<String>,
    /// The last step may or may not have taken effect.
    unsure: bool,
}

struct PendingPlan {
    task: Task,
    generation: u64,
    token: u64,
    target: TargetBinding,
    target_hwnd: isize,
    elements: Vec<freefall_client_core::protocol::AxElement>,
    plan: ComputerPlan,
}

struct App {
    chat: Chat,
    host: Windows,
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
    capture_epoch: Arc<AtomicU64>,
    settings: Settings,
    screen_permission: ScreenPermission,
    control_permission: ControlPermission,
    /// Timed approval for computer tasks, held in memory only.
    control_grant: ScreenPermission,
    control_awaiting: bool,
    control_target_name: Option<String>,
    pending_computer: Option<PendingComputer>,
    pending_plan: Option<PendingPlan>,
    control_executing: bool,
    /// What the last file request left for the next, as "them".
    files_memory: Memory,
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
    // Never dropped: releasing web view objects while the thread is torn down
    // can hang the process, which then blocks the next launch.
    /// Files were listed, or a question asked, in this conversation.
    static FILES_OPEN: Cell<bool> = const { Cell::new(false) };
    static FILES_ASKED: Cell<bool> = const { Cell::new(false) };
    static UI: OnceCell<ManuallyDrop<Ui>> = const { OnceCell::new() };
    static APPROVING: Cell<bool> = const { Cell::new(false) };
    static CONTROL_APPROVING: Cell<bool> = const { Cell::new(false) };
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
    let foreground = unsafe { GetForegroundWindow() };
    let mut main_hwnd = HWND::default();
    let mut prompt_hwnd = HWND::default();
    let mut orb_hwnd = HWND::default();
    with_ui(|ui| {
        main_hwnd = ui.main.hwnd;
        prompt_hwnd = ui.prompt.hwnd;
        orb_hwnd = ui.orb;
        // SAFETY: a plain query.
        let minimized = unsafe { IsIconic(ui.main.hwnd) }.as_bool();
        reveal(&ui.main, if minimized { SW_RESTORE } else { SW_SHOW });
        focus(&ui.main);
    });
    if !foreground.0.is_null() && foreground != main_hwnd && foreground != prompt_hwnd && foreground != orb_hwnd {
        with_app(|app| app.previous = foreground.0 as isize);
    }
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
            control_awaiting: app.control_awaiting || CONTROL_APPROVING.get(),
            control_executing: app.control_executing,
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
    fn wants_files(&self, text: &str) -> bool {
        (plan::file_request(text) || (FILES_OPEN.get() && plan::follow_up(text)) || FILES_ASKED.get())
            && !allowed_folders().roots().is_empty()
    }
}

/// "Them" never carries over to another conversation or folder list.
fn forget_files(app: &mut App) {
    app.files_memory = Memory::default();
    FILES_OPEN.set(false);
    FILES_ASKED.set(false);
}

fn folders_file() -> Option<PathBuf> {
    local_dir().map(|d| d.join("folders.json"))
}

/// Read each time, so removing a folder applies at once.
fn allowed_folders() -> Access {
    folders_file().map(|f| Access::load(&f)).unwrap_or_default()
}

fn folder_list() -> serde_json::Value {
    let folders: Vec<String> = allowed_folders().roots().iter().map(|r| access::display(r)).collect();
    serde_json::json!({"type":"folders","folders":folders})
}

/// Runs on the UI thread, outside any web view callback.
fn add_folder(hwnd: HWND) {
    let Some(folder) = file_host::pick_folder(hwnd) else {
        return;
    };
    let mut allowed = allowed_folders();
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let result = allowed.add(&folder, home.as_deref()).and_then(|()| {
        let file = folders_file().ok_or("Could not find the application data folder.")?;
        allowed.save(&file)
    });
    with_app(|app| {
        if let Err(error) = result {
            emit(app, &serde_json::json!({"type":"notice","text":error}));
        }
        emit(app, &folder_list());
    });
}

fn run_files(
    app: &App,
    hwnd: HWND,
    generation: u64,
    model: String,
    key: String,
    instruction: String,
    turns: Vec<(String, String)>,
) {
    let window = hwnd.0 as usize;
    let wake = move || unsafe {
        let _ = PostMessageW(Some(HWND(window as *mut _)), WM_PROVIDER, WPARAM(0), LPARAM(0));
    };
    let tx = app.tx.clone();
    let epoch = app.capture_epoch.clone();
    let token = epoch.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    let mut memory = app.files_memory.clone();
    let worker_tx = tx.clone();
    let launched = thread::Builder::new().name("primus-files".into()).spawn(move || {
        let mut changed = false;
        let result = (|| {
            // COM, for the Recycle Bin.
            crate::win::init()?;
            let dir = local_dir().ok_or("Could not find the application data folder.")?;
            let access = allowed_folders();
            let ask = |prompt: String| ask_model(&model, &key, prompt);
            let note = |note: Note| {
                let reply = match note {
                    Note::Progress(text) => Reply::ComputerProgress(token, text),
                    Note::Show(text) => Reply::Delta(generation, text),
                };
                let _ = worker_tx.send(reply);
                wake();
            };
            let host = FileHost {
                epoch,
                token,
                ask: &ask,
                note: &note,
            };
            let now = SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let mut session = Session {
                access: &access,
                host: &host,
                trash: &RecycleBin,
                journal: &dir.join("file-history.json"),
                now,
                offset: file_host::utc_offset(),
                memory: &mut memory,
                changed: false,
            };
            let result = session.run(&instruction);
            changed = session.changed;
            result
        })();
        let _ = worker_tx.send(Reply::FilesDone {
            generation,
            token,
            model,
            key,
            turns,
            memory,
            changed,
            result,
        });
        wake();
    });
    if launched.is_err() {
        let _ = tx.send(Reply::Finished(
            generation,
            Some("Could not start the file worker.".into()),
        ));
        wake();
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
                app.control_permission.revoke();
                app.control_executing = false;
                app.pending_computer = None;
                app.pending_plan = None;
                app.control_awaiting = false;
                app.control_target_name = None;
                restore_after_capture(app);
                emit(app, &desktop_state(app));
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
            Action::Files {
                generation,
                model,
                key,
                instruction,
                turns,
            } => run_files(app, hwnd, generation, model, key, instruction, turns),
            Action::PlanComputer {
                generation,
                model,
                key,
                instruction,
                target_hwnd,
            } => {
                app.pending_computer = Some(PendingComputer {
                    generation,
                    model,
                    key,
                    instruction,
                    target_hwnd,
                });
                app.control_awaiting = true;
                let _ = unsafe { PostMessageW(Some(hwnd), WM_COMPUTER, WPARAM(0), LPARAM(0)) };
            }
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

fn computer_prompt(instruction: &str, title: &str, elements: &[freefall_client_core::protocol::AxElement]) -> String {
    let table = serde_json::to_string(elements).unwrap_or_else(|_| "[]".into());
    format!(
        "You are Primus, preparing a Windows computer task. User instruction: {instruction}\nTarget application: {title}\nAccessible controls, numbered exactly as shown: {table}\n\
Return ONLY one JSON object with this schema: {{\"summary\":string,\"steps\":[{{\"element\":integer,\"action\":\"press\"|\"focus\"|\"type\"|\"select\"|\"scroll\"|\"key\"|\"shortcut\",\"reason\":string, optional \"text\":string, optional \"direction\":\"up\"|\"down\", optional \"notches\":1..3, optional \"keys\":\"ctrl+a\"|\"ctrl+c\"|\"ctrl+x\"|\"ctrl+v\"|\"ctrl+z\"|\"ctrl+y\"|\"ctrl+f\"|\"ctrl+t\"|\"ctrl+n\"|\"ctrl+l\"|\"ctrl+s\"|\"ctrl+w\"|\"shift+tab\", optional \"key\":\"tab\"|\"escape\"|\"enter\"|\"up\"|\"down\"|\"left\"|\"right\"|\"home\"|\"end\"|\"pageup\"|\"pagedown\"}}],\"more\":boolean}}. \"select\" highlights the exact \"text\" inside a control. \"type\" works on fields, comboboxes and documents, always appends and never replaces a selection. When asked to write something, compose it yourself and put all of it in one type step of at most 900 characters. Shortcuts apply only to fields, comboboxes and documents. \"press\" works only on button, link, menuitem, tab, checkbox, radio and combobox roles. Never type into any other role. If there is no field or document to type into yet, only press the control that creates or opens one (such as Blank document or New) and set \"more\" to true. Set \"more\" to true only if further steps are needed after these, for example inside a dialog they open. Use at most six steps. Keep the target in the background: never use focus; type into fields with the type action. Use only element numbers present in the table. Never invent coordinates, controls, element IDs, or executable commands. If the target is ambiguous or the request cannot be performed with these controls, return {{\"summary\":\"Cannot safely identify the requested control\",\"steps\":[]}}. Do not plan sending/submitting/purchasing/deleting/installing/overwriting or other consequential actions unless the user explicitly requested that exact action."
    )
}

struct Target {
    binding: TargetBinding,
    hwnd: HWND,
    title: String,
    region: [f64; 4],
    frame: [u32; 2],
}

fn computer_target(raw_hwnd: isize, primus_pid: u32) -> Result<Target, String> {
    let hwnd = crate::win::probe::hwnd(raw_hwnd);
    if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err("The selected app is no longer available. Refresh the app list and try again.".into());
    }
    let listed = crate::win::probe::windows()
        .into_iter()
        .any(|(listed_hwnd, info)| listed_hwnd == raw_hwnd && info.on_screen);
    if !listed {
        return Err(
            "The selected app is minimized, hidden, or no longer available. Restore it and refresh the app list."
                .into(),
        );
    }
    let (pid, root) = crate::win::probe::owner_of(hwnd);
    if pid == 0 || pid == primus_pid {
        return Err("Primus could not identify the selected app to control.".into());
    }
    let image = crate::win::probe::image_path(pid).ok_or("Could not identify the target application.")?;
    if computer::blocked_app(&image) || crate::winlist::is_frame_host_image(&image) {
        return Err("Primus does not inspect or control terminals, system tools or shared app frames.".into());
    }
    let start_time = crate::win::probe::start_time(pid).ok_or("The target application exited.")?;
    let target = TargetBinding { pid, start_time };
    let h = crate::win::probe::hwnd(root);
    let mut rect = RECT::default();
    unsafe { GetWindowRect(h, &mut rect) }.map_err(|_| "Could not read the target app window bounds.")?;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 || width > 32768 || height > 32768 {
        return Err("The target app has invalid window bounds.".into());
    }
    let frame = [width as u32, height as u32];
    let region = [rect.left as f64, rect.top as f64, width as f64, height as f64];
    let title = crate::win::probe::title(root);
    Ok(Target {
        binding: target,
        hwnd: h,
        title: if title.is_empty() { image } else { title },
        region,
        frame,
    })
}

/// Visible app windows the user can target without bringing them to the front.
/// The HWND is only a picker token; `computer_target` revalidates it, its owner,
/// visibility, process instance, and supported app class before UIA reads.
fn open_apps() -> Vec<computer::App> {
    let primus_pid = std::process::id();
    crate::win::probe::windows()
        .into_iter()
        .filter(|(_, info)| info.on_screen && info.owner.pid != primus_pid)
        .filter_map(|(raw_hwnd, info)| {
            let image = crate::win::probe::image_path(info.owner.pid)?;
            if computer::blocked_app(&image) || crate::winlist::is_frame_host_image(&image) {
                return None;
            }
            let title = crate::win::probe::title(raw_hwnd);
            if title.trim().is_empty() {
                return None;
            }
            Some(computer::App {
                window: raw_hwnd,
                title,
                image,
            })
        })
        .collect()
}

fn computer_target_choices() -> Vec<serde_json::Value> {
    open_apps()
        .into_iter()
        .map(|app| {
            let program = app.image.rsplit(['\\', '/']).next().unwrap_or(&app.image);
            serde_json::json!({
                "target":app.window.to_string(),
                "label":format!("{} — {program}", app.title),
            })
        })
        .collect()
}

/// One text-only Gemini reply.
fn ask_model(model: &str, key: &str, prompt: String) -> Result<String, String> {
    let messages = [ChatMessage {
        role: "user".into(),
        content: prompt,
    }];
    let (mut raw, mut failed, mut complete) = (String::new(), None, false);
    provider::GeminiProvider.stream(model, key, &messages, &mut |event| match event {
        Event::Delta(text) => raw.push_str(&text),
        Event::Complete => complete = true,
        Event::Error(error) => failed = Some(error),
    })?;
    match failed {
        Some(error) => Err(error),
        None if !complete => Err("Gemini ended before completing its reply.".into()),
        None => Ok(raw),
    }
}

/// A plan that passes the checks. A rejected one is sent back once with the
/// reason, so the model can correct it; the checks themselves stay the same.
fn ask_plan(
    model: &str,
    key: &str,
    prompt: String,
    elements: &[freefall_client_core::protocol::AxElement],
) -> Result<ComputerPlan, String> {
    let raw = ask_model(model, key, prompt.clone())?;
    let error = match computer::parse_plan(&raw, elements) {
        Ok(plan) => return Ok(plan),
        Err(error) => error,
    };
    let retry = format!(
        "{prompt}\nYour previous reply was rejected: {error}. Reply again with a corrected plan that follows the rules for each control's role."
    );
    computer::parse_plan(&ask_model(model, key, retry)?, elements)
}

/// The open window the request names; see [`computer::pick_target`].
fn find_computer_target(instruction: &str) -> Result<isize, String> {
    let apps: Vec<_> = computer_target_choices()
        .iter()
        .filter_map(|app| {
            let window = app["target"].as_str()?.parse().ok()?;
            let (title, exe) = app["label"].as_str()?.rsplit_once(" \u{2014} ")?;
            Some((window, title.to_string(), exe.to_string()))
        })
        .collect();
    computer::pick_target(instruction, &apps)
}

fn read_computer_tree(
    ax: &mut crate::win::ax::WinAx,
    target: TargetBinding,
    hwnd: HWND,
) -> Result<
    (
        Vec<freefall_client_core::privacy::AxNode>,
        Vec<freefall_client_core::protocol::AxElement>,
    ),
    String,
> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.map_err(|_| "The target app window closed.")?;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 || crate::win::probe::start_time(target.pid) != Some(target.start_time) {
        return Err("The target app changed or closed.".into());
    }
    let region = [rect.left as f64, rect.top as f64, width as f64, height as f64];
    let frame = [width as u32, height as u32];
    let tree = ax.tree(target, region, frame)?;
    let (elements, _) = privacy::element_table(&tree, target, frame);
    Ok((tree, elements))
}

fn plan_computer(
    tx: Sender<Reply>,
    epoch: Arc<AtomicU64>,
    owner: HWND,
    generation: u64,
    token: u64,
    model: String,
    key: String,
    instruction: String,
    target_hwnd: isize,
    primus_pid: u32,
) {
    let window = owner.0 as usize;
    let wake = move || unsafe {
        let _ = PostMessageW(Some(HWND(window as *mut _)), WM_PROVIDER, WPARAM(0), LPARAM(0));
    };
    let worker_tx = tx.clone();
    let launched = thread::Builder::new()
        .name("primus-computer-plan".into())
        .spawn(move || {
            let result = (|| {
                if !capture_token_current(&epoch, token) {
                    return Err("Computer task canceled.".into());
                }
                crate::win::init()?;
                // The chosen window, or the open ones that fit the request.
                let candidates = if target_hwnd != 0 {
                    vec![target_hwnd]
                } else {
                    let apps = open_apps();
                    let mut found = computer::named_apps(&instruction, &apps);
                    if found.is_empty() && !apps.is_empty() {
                        let raw = ask_model(&model, &key, computer::pick_prompt(&instruction, &apps))?;
                        found = computer::parse_pick(&raw, &apps);
                    }
                    found.into_iter().map(|a| a.window).collect()
                };
                let mut why = "I could not find an open app for that. Open it (not minimized) and try again, or pick it from the list.".to_string();
                let mut ax = crate::win::ax::WinAx::new(false)?;
                for candidate in candidates {
                    if !capture_token_current(&epoch, token) {
                        return Err("Computer task canceled.".into());
                    }
                    let target = match computer_target(candidate, primus_pid) {
                        Ok(target) => target,
                        Err(error) => {
                            why = error;
                            continue;
                        }
                    };
                    let tree = ax.tree(target.binding, target.region, target.frame)?;
                    let (elements, _) = privacy::element_table(&tree, target.binding, target.frame);
                    if elements.is_empty() {
                        why = format!("Primus could not find accessible controls in {}.", target.title);
                        continue;
                    }
                    let plan = ask_plan(
                        &model,
                        &key,
                        computer_prompt(&instruction, &target.title, &elements),
                        &elements,
                    )?;
                    if !capture_token_current(&epoch, token) {
                        return Err("Computer task canceled.".into());
                    }

                    if plan.steps.is_empty() {
                        why = plan.summary;
                        continue;
                    }
                    return Ok((target.binding, target.hwnd.0 as isize, elements, plan));
                }
                Err(why)
            })();
            let reply = match result {
                Ok((target, target_hwnd, elements, plan)) => Reply::ComputerPlanned {
                    task: Task { model, key, instruction, round: 0, done: Vec::new(), unsure: false },
                    generation,
                    token,
                    target,
                    target_hwnd,
                    elements,
                    result: Ok(plan),
                },
                Err(error) => Reply::ComputerPlanned {
                    task: Task { model, key, instruction, round: 0, done: Vec::new(), unsure: false },
                    generation,
                    token,
                    target: TargetBinding { pid: 0, start_time: 0 },
                    target_hwnd,
                    elements: Vec::new(),
                    result: Err(error),
                },
            };
            if capture_token_current(&epoch, token) {
                let _ = worker_tx.send(reply);
                wake();
            }
        });
    if launched.is_err() {
        let _ = tx.send(Reply::ComputerFinished(
            generation,
            token,
            Err("Could not start the computer-planning worker.".into()),
        ));
        wake();
    }
}

/// The target's window to work in now: a dialog it opened, if it has one.
fn current_window(target: TargetBinding, fallback: isize, primus_pid: u32) -> Result<Target, String> {
    // SAFETY: a plain read.
    let front = unsafe { GetForegroundWindow() }.0 as isize;
    let windows = crate::win::probe::windows();
    let top = crate::winlist::paint_order(&windows, target).last().map(|(h, _)| *h);
    let front = (crate::win::probe::pid_of(crate::win::probe::hwnd(front)) == target.pid).then_some(front);
    let found = [front, top, Some(fallback)]
        .into_iter()
        .flatten()
        .find_map(|h| computer_target(h, primus_pid).ok().filter(|t| t.binding == target));
    found.ok_or_else(|| "The target app closed or is no longer on screen.".into())
}

enum Outcome {
    Verified,
    /// Sent, and Windows offers no way to see its effect.
    Unchecked,
    Unverified,
}

fn run_step(
    ax: &mut crate::win::ax::WinAx,
    input: &mut crate::win::input::WinInput,
    target: TargetBinding,
    hwnd: HWND,
    step: &computer::Step,
    elements: &[freefall_client_core::protocol::AxElement],
    live: &dyn Fn() -> bool,
) -> Result<Outcome, String> {
    let (_, before) = read_computer_tree(ax, target, hwnd)?;
    let original = elements
        .iter()
        .find(|e| e.n == Some(step.element))
        .ok_or("Planned UI element is missing.")?;
    let current = computer::find_revalidated_element(original, &before)?;
    // SAFETY: a plain read.
    let clipboard = unsafe { GetClipboardSequenceNumber() };
    if !live() {
        return Err("Computer task stopped.".into());
    }
    match &step.action {
        StepAction::Press => {
            ax.act(target, &current, &AxAction::Press)?;
        }
        StepAction::Focus => {
            ax.act(target, &current, &AxAction::Focus)?;
        }
        // An editor such as Notepad's has no value to set: the text is pasted
        // at its end, with the window in front.
        StepAction::Type(text) if current.role == "document" => {
            let image = crate::win::probe::image_path(target.pid).unwrap_or_default();
            if computer::browser_app(&image) {
                return Err("Primus does not type into a whole web page.".into());
            }
            // SAFETY: a stale window handle only makes this fail.
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
            ax.focus_element(target, &current)?;
            thread::sleep(Duration::from_millis(100));
            ax.has_focus(target, &current)?;
            if !live() {
                return Err("Computer task stopped.".into());
            }
            let events = [
                PlannedEvent::KeyDown { key: "ctrl".into() },
                PlannedEvent::KeyDown { key: "end".into() },
                PlannedEvent::KeyUp { key: "end".into() },
                PlannedEvent::KeyUp { key: "ctrl".into() },
                PlannedEvent::KeyDown { key: "ctrl".into() },
                PlannedEvent::KeyDown { key: "v".into() },
                PlannedEvent::KeyUp { key: "v".into() },
                PlannedEvent::KeyUp { key: "ctrl".into() },
            ];
            // Pasted, not typed: see win::clipboard.
            crate::win::clipboard::lend(text, || input.post(&events, Mode::Drive, Some(target)))?;
        }
        StepAction::Type(text) => {
            ax.act(target, &current, &AxAction::Insert(text.clone()))?;
        }
        StepAction::Select(text) => {
            ax.select_text(target, &current, text)?;
            return Ok(Outcome::Verified);
        }
        StepAction::Scroll { direction, notches } => {
            let mut r = RECT::default();
            // SAFETY: a query on the target window.
            unsafe { GetWindowRect(hwnd, &mut r) }.map_err(|_| "The target app window closed.")?;
            let dy = match direction {
                Scroll::Up => 3 * i64::from(*notches),
                Scroll::Down => -3 * i64::from(*notches),
            };
            let at = PlannedEvent::MouseMove {
                x: (r.left + current.x as i32 + current.w as i32 / 2) as f64,
                y: (r.top + current.y as i32 + current.h as i32 / 2) as f64,
            };
            input.post(
                &[at, PlannedEvent::Scroll { dx: 0, dy }],
                Mode::Background,
                Some(target),
            )?;
        }
        StepAction::Key(key) => {
            let key = key.name();
            let events = [
                PlannedEvent::KeyDown { key: key.into() },
                PlannedEvent::KeyUp { key: key.into() },
            ];
            input.post(&events, Mode::Background, Some(target))?;
        }
        StepAction::Shortcut(shortcut) => {
            // Windows only honors a shortcut in the app that is in front, so
            // bring it there; the input layer refuses if it is not.
            // SAFETY: a stale window handle only makes this fail.
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
            ax.focus_element(target, &current)?;
            thread::sleep(Duration::from_millis(100));
            ax.has_focus(target, &current)?;
            if !live() {
                return Err("Computer task stopped.".into());
            }
            let [modifier, key] = shortcut.keys();
            let events = [
                PlannedEvent::KeyDown { key: modifier.into() },
                PlannedEvent::KeyDown { key: key.into() },
                PlannedEvent::KeyUp { key: key.into() },
                PlannedEvent::KeyUp { key: modifier.into() },
            ];
            input.post(&events, Mode::Drive, Some(target))?;
        }
    }
    thread::sleep(Duration::from_millis(250));
    match &step.action {
        StepAction::Shortcut(computer::Shortcut::Copy | computer::Shortcut::Cut) => {
            // SAFETY: a plain read.
            return Ok(if unsafe { GetClipboardSequenceNumber() } != clipboard {
                Outcome::Verified
            } else {
                Outcome::Unverified
            });
        }
        // Selections and focus moves do not show in the control tree.
        StepAction::Shortcut(
            computer::Shortcut::SelectAll | computer::Shortcut::Address | computer::Shortcut::PreviousField,
        ) => return Ok(Outcome::Unchecked),
        _ => {}
    }
    // A dialog that the step closed is itself the effect.
    // SAFETY: a plain query.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool()
        && crate::win::probe::start_time(target.pid) == Some(target.start_time)
    {
        return Ok(Outcome::Verified);
    }
    let (_, after) = read_computer_tree(ax, target, hwnd)?;
    let verified = match &step.action {
        StepAction::Type(text) if current.role == "document" => {
            // Read here only to check the result; it is not sent anywhere.
            computer::find_revalidated_element(original, &after)
                .and_then(|e| ax.document_text(target, &e))
                .is_ok_and(|all| computer::holds_typed(&all, text))
        }
        StepAction::Type(text) => computer::find_revalidated_element(original, &after)
            .is_ok_and(|e| e.value.as_deref().is_some_and(|v| v.contains(text.as_str()))),
        _ => before != after,
    };
    Ok(if verified {
        Outcome::Verified
    } else {
        Outcome::Unverified
    })
}

fn execute_computer_plan(
    tx: Sender<Reply>,
    epoch: Arc<AtomicU64>,
    owner: HWND,
    pending: PendingPlan,
    permission: ControlPermission,
    primus_pid: u32,
) {
    let PendingPlan {
        mut task,
        generation,
        token,
        target,
        target_hwnd,
        elements,
        plan,
    } = pending;
    let window = owner.0 as usize;
    let wake = move || unsafe {
        let _ = PostMessageW(Some(HWND(window as *mut _)), WM_PROVIDER, WPARAM(0), LPARAM(0));
    };
    let worker_tx = tx.clone();
    let launched = thread::Builder::new()
        .name("primus-computer-actions".into())
        .spawn(move || {
            let result = (|| -> Result<Reply, String> {
                crate::win::init()?;
                let hwnd = crate::win::probe::hwnd(target_hwnd);
                let mut ax = crate::win::ax::WinAx::new(true)?;
                let mut input = crate::win::input::WinInput::default();
                let live = || permission.authorizes(target) && capture_token_current(&epoch, token);
                let mut verified = 0;
                let mut unchecked = 0;
                let mut problem = None;
                for (index, step) in plan.steps.iter().enumerate() {
                    if !live() {
                        return Err("Computer task stopped or control permission was revoked.".into());
                    }
                    let text = format!("Step {} of {}: {}", index + 1, plan.steps.len(), step.reason);
                    let _ = worker_tx.send(Reply::ComputerProgress(token, text));
                    wake();
                    let what = step_description(step, &elements);
                    match run_step(&mut ax, &mut input, target, hwnd, step, &elements, &live) {
                        Ok(Outcome::Verified) => {
                            verified += 1;
                            task.done.push(format!("Done and verified: {what}"));
                        }
                        Ok(Outcome::Unchecked) => {
                            unchecked += 1;
                            task.done.push(format!("Sent, effect not observable: {what}"));
                        }
                        Ok(Outcome::Unverified) => {
                            task.done.push(format!("Sent, but nothing visibly changed: {what}"));
                            problem = Some(format!("The result of \"{what}\" could not be verified."));
                            break;
                        }
                        Err(error) => {
                            if !live() {
                                return Err(error);
                            }
                            task.done.push(format!("Failed ({error}): {what}"));
                            problem = Some(format!("\"{what}\" failed: {error}"));
                            break;
                        }
                    }
                }
                let mut report = format!("Verified {verified} of {} action(s).", plan.steps.len());
                if unchecked > 0 {
                    report.push_str(&format!(" {unchecked} could not be checked."));
                }
                if let Some(problem) = &problem {
                    report.push(' ');
                    report.push_str(problem);
                }
                // Text that may be partly or wholly in place is never planned
                // again: that writes it twice.
                let typing_failed = problem.is_some()
                    && plan
                        .steps
                        .get(verified + unchecked)
                        .is_some_and(|s| matches!(s.action, StepAction::Type(_)));
                if typing_failed {
                    report.push_str(" Primus stopped so it does not type the text twice. Check the document.");
                    return Ok(Reply::ComputerFinished(generation, token, Ok(report)));
                }
                if problem.is_none() && !plan.more {
                    return Ok(Reply::ComputerFinished(generation, token, Ok(report)));
                }
                task.round += 1;
                task.unsure = problem.is_some();
                if task.round >= computer::MAX_ROUNDS {
                    report.push_str(" The task reached its limit and stopped here; check the app.");
                    return Ok(Reply::ComputerFinished(generation, token, Ok(report)));
                }
                let text = "Looking at the app again to plan the next steps…".to_string();
                let _ = worker_tx.send(Reply::ComputerProgress(token, text));
                wake();
                // A step may have opened a dialog that takes a moment to appear.
                thread::sleep(Duration::from_millis(400));
                let next = (|| {
                    let now = current_window(target, target_hwnd, primus_pid)?;
                    let (_, elements) = read_computer_tree(&mut ax, target, now.hwnd)?;
                    if !live() {
                        return Err("Computer task stopped.".to_string());
                    }
                    let prompt = computer_prompt(&task.instruction, &now.title, &elements)
                        + &computer::continuation_note(&task.done);
                    let plan = ask_plan(&task.model, &task.key, prompt, &elements)?;
                    Ok((now.hwnd.0 as isize, elements, plan))
                })();
                Ok(match next {
                    Ok((hwnd, elements, plan)) if !plan.steps.is_empty() => Reply::ComputerPlanned {
                        generation,
                        token,
                        target,
                        target_hwnd: hwnd,
                        elements,
                        task: task.clone(),
                        result: Ok(plan),
                    },
                    Ok((_, _, plan)) => {
                        Reply::ComputerFinished(generation, token, Ok(format!("{report} {}", plan.summary)))
                    }
                    Err(error) => Reply::ComputerFinished(
                        generation,
                        token,
                        Ok(format!("{report} I could not plan the next steps: {error}")),
                    ),
                })
            })();
            let reply = match result {
                Ok(reply) => reply,
                Err(error) => Reply::ComputerFinished(generation, token, Err(error)),
            };
            let _ = worker_tx.send(reply);
            wake();
        });
    if launched.is_err() {
        let _ = tx.send(Reply::ComputerFinished(
            generation,
            token,
            Err("Could not start the computer-action worker.".into()),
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
            Reply::ComputerPlanned {
                generation,
                token,
                target,
                target_hwnd,
                elements,
                task,
                result,
            } => {
                if token != app.capture_epoch.load(Ordering::SeqCst) {
                    continue;
                }
                match result {
                    Ok(plan) => {
                        // Each plan is authorized on its own.
                        app.control_permission.revoke();
                        app.control_executing = false;
                        app.pending_plan = Some(PendingPlan {
                            task,
                            generation,
                            token,
                            target,
                            target_hwnd,
                            elements,
                            plan,
                        });
                        app.control_awaiting = true;
                        let _ = unsafe { PostMessageW(Some(hwnd), WM_APPROVE_PLAN, WPARAM(0), LPARAM(0)) };
                        vec![
                            Action::Emit(
                                serde_json::json!({"type":"notice","text":"Gemini prepared a typed plan. Review and approve it in the native dialog before any control action."}),
                            ),
                            Action::Emit(desktop_state(app)),
                        ]
                    }
                    Err(error) => {
                        app.failed = true;
                        unsafe {
                            let _ = SetTimer(Some(hwnd), ERROR_TIMER, 4000, None);
                        }
                        app.control_awaiting = false;
                        app.control_target_name = None;
                        app.chat.finished(generation, Some(error), &app.host)
                    }
                }
            }
            Reply::ComputerProgress(token, text) => {
                if token != app.capture_epoch.load(Ordering::SeqCst) || !app.chat.is_busy() {
                    continue;
                }
                vec![Action::Emit(serde_json::json!({"type":"notice","text":text}))]
            }
            Reply::FilesDone {
                generation,
                token,
                model,
                key,
                turns,
                memory,
                changed,
                result,
            } => {
                if token != app.capture_epoch.load(Ordering::SeqCst) {
                    // Stopped, but what already happened must still be told.
                    if let Ok(Some(text)) = result
                        && changed
                    {
                        let actions = app.chat.report(&format!("Stopped part way. {text}"), &app.host);
                        perform(app, hwnd, actions);
                    }
                    continue;
                }
                FILES_OPEN.set(!memory.files.is_empty());
                FILES_ASKED.set(memory.question.is_some());
                app.files_memory = memory;
                match result {
                    Ok(None) => {
                        generate_request(app.tx.clone(), hwnd, generation, model, key, turns, None, None);
                        continue;
                    }
                    // A problem with the files is an answer, not a Gemini error.
                    Ok(Some(text)) | Err(text) => {
                        let mut actions = app.chat.delta(generation, &text);
                        actions.extend(app.chat.finished(generation, None, &app.host));
                        actions
                    }
                }
            }
            Reply::ComputerFinished(generation, token, result) => {
                if token != app.capture_epoch.load(Ordering::SeqCst) {
                    continue;
                }
                app.control_permission.revoke();
                app.control_executing = false;
                app.control_awaiting = false;
                app.control_target_name = None;
                let mut actions = match result {
                    Ok(text) => {
                        let mut out = app.chat.delta(generation, &text);
                        out.extend(app.chat.finished(generation, None, &app.host));
                        out
                    }
                    Err(error) => {
                        app.failed = true;
                        unsafe {
                            let _ = SetTimer(Some(hwnd), ERROR_TIMER, 4000, None);
                        }
                        app.chat.finished(generation, Some(error), &app.host)
                    }
                };
                actions.push(Action::Emit(desktop_state(app)));
                actions
            }
        };
        perform(app, hwnd, actions);
    }
}

/// The shortcut or the orb.
fn activate(hwnd: HWND) {
    let mut executing = false;
    with_app(|app| executing = app.control_executing);
    if executing {
        change_desktop(hwnd, &serde_json::json!({"revokeControlAuthorization":true}));
        refresh_orb();
        return;
    }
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

fn finish_computer_error(app: &mut App, hwnd: HWND, generation: u64, error: String) {
    app.control_awaiting = false;
    app.control_executing = false;
    app.control_permission.revoke();
    let actions = app.chat.finished(generation, Some(error), &app.host);
    perform(app, hwnd, actions);
}

/// The user said no to a plan. That is a normal reply, not a failure, and it
/// records what had already been done.
fn decline_computer(app: &mut App, hwnd: HWND, generation: u64, done: &[String], why: &str) {
    app.control_awaiting = false;
    app.control_executing = false;
    app.control_permission.revoke();
    let report = if done.is_empty() {
        format!("{why} No actions were performed.")
    } else {
        format!("{why} Nothing more was done. Earlier in this task: {}", done.join("; "))
    };
    let mut actions = app.chat.delta(generation, &report);
    actions.extend(app.chat.finished(generation, None, &app.host));
    perform(app, hwnd, actions);
}

fn approve_computer_inspection(hwnd: HWND) {
    let mut pending = None;
    with_app(|app| pending = app.pending_computer.take());
    let Some(pending) = pending else { return };
    if !with_chat_busy() {
        with_app(|app| app.control_awaiting = false);
        return;
    }
    let name = if pending.target_hwnd == 0 {
        String::new()
    } else {
        crate::win::probe::title(pending.target_hwnd)
    };
    CONTROL_APPROVING.set(true);
    refresh_orb();
    let disclosure = if pending.target_hwnd == 0 {
        format!(
            "To find the right app, Primus may send Gemini the titles of your open windows, and the accessible controls and visible text of up to {} of them, with your instruction, and again if the task needs more steps. Password fields are excluded. No screen capture is used. Continue?",
            computer::MAX_CANDIDATES
        )
    } else {
        format!(
            "Primus will inspect accessible controls and visible text in {name}, then send that UI information and your instruction to Gemini to prepare a plan, and again if the task needs more steps. Password fields and their contents are excluded. No screen capture is used. Continue?"
        )
    };
    let mut granted = false;
    let mut from_prompt = false;
    with_app(|app| (granted, from_prompt) = (control_granted(app), app.from_prompt));
    let mut approved = granted
        || unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(disclosure),
                w!("Allow UI inspection for this task?"),
                MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
            )
        } == IDOK;
    if approved && !granted {
        let mut asker = hwnd;
        with_ui(|ui| asker = if from_prompt { ui.prompt.hwnd } else { ui.main.hwnd });
        let choice = control_duration_menu(asker);
        approved = choice.is_some();
        if let Some(seconds) = choice.and_then(|d| d.seconds()) {
            with_app(|app| {
                app.control_grant
                    .grant(Duration::from_secs(seconds), Instant::now(), SystemTime::now());
                // SAFETY: a timer on our own window.
                unsafe { SetTimer(Some(hwnd), CONTROL_TIMER, 1000, None) };
                emit(app, &desktop_state(app));
            });
        }
    }
    CONTROL_APPROVING.set(false);
    if !approved {
        with_app(|app| {
            finish_computer_error(
                app,
                hwnd,
                pending.generation,
                "Computer task canceled. No UI information was sent.".into(),
            )
        });
        refresh_orb();
        return;
    }
    let (tx, epoch, token, primus_pid) = {
        let mut data = None;
        with_app(|app| {
            if app.chat.is_busy() {
                let token = app.capture_epoch.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
                app.control_target_name = (!name.is_empty()).then(|| name.clone());
                data = Some((
                    app.tx.clone(),
                    app.capture_epoch.clone(),
                    token,
                    crate::win::probe::pid_of(hwnd),
                ));
            }
        });
        let Some(data) = data else { return };
        data
    };
    plan_computer(
        tx,
        epoch,
        hwnd,
        pending.generation,
        token,
        pending.model,
        pending.key,
        pending.instruction,
        pending.target_hwnd,
        primus_pid,
    );
    let looking = if name.is_empty() {
        "Looking through your open apps and preparing a plan…".to_string()
    } else {
        format!("Inspecting accessible controls in {name} and preparing a typed plan…")
    };
    with_app(|app| emit(app, &serde_json::json!({"type":"notice","text":looking})));
    refresh_orb();
}

fn with_chat_busy() -> bool {
    let mut busy = false;
    with_app(|app| busy = app.chat.is_busy());
    busy
}

fn shorten(text: &str) -> String {
    match text.char_indices().nth(160) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.into(),
    }
}

fn step_description(step: &computer::Step, elements: &[freefall_client_core::protocol::AxElement]) -> String {
    let target = elements.iter().find(|e| e.n == Some(step.element));
    let label = target
        .and_then(|e| e.title.as_deref().or(e.label.as_deref()))
        .unwrap_or("unnamed control");
    let action = match &step.action {
        StepAction::Press => format!("click {label:?}"),
        StepAction::Focus => format!("focus {label:?}"),
        StepAction::Type(text) => format!("type {:?} into {label:?}", shorten(text)),
        StepAction::Select(text) => format!("select {:?} in {label:?}", shorten(text)),
        StepAction::Shortcut(s) => format!("press {} in {label:?}", s.name()),
        StepAction::Scroll { direction, notches } => format!("scroll {direction:?} {notches} notch(es) at {label:?}"),
        StepAction::Key(key) => format!("press {key:?}"),
    };
    format!("{action}: {}", step.reason)
}

fn approve_computer_plan(hwnd: HWND) {
    let mut pending = None;
    with_app(|app| pending = app.pending_plan.take());
    let Some(pending) = pending else { return };
    if !capture_token_current(&with_epoch(), pending.token) || !with_chat_busy() {
        with_app(|app| app.control_awaiting = false);
        refresh_orb();
        return;
    }
    let lines = pending
        .plan
        .steps
        .iter()
        .map(|step| step_description(step, &pending.elements))
        .collect::<Vec<_>>()
        .join("\n");
    let image = crate::win::probe::image_path(pending.target.pid).unwrap_or_default();
    let warning = match (pending.task.unsure, pending.task.round) {
        (true, _) => "The last step could not be confirmed. Check the app first, so that nothing is done twice.\n\n",
        (false, 0) => "",
        (false, _) => "These are the next steps of the same task.\n\n",
    };
    let prompt = format!(
        "{warning}App: {}\n\nGemini proposes this task in {} step(s):\n{}\n\n{}\n\nAllow Primus to interact with this app for this task? You can stop it at any time.",
        crate::win::probe::title(pending.target_hwnd),
        pending.plan.steps.len(),
        pending.plan.summary,
        lines
    );
    CONTROL_APPROVING.set(true);
    refresh_orb();
    // An unconfirmed last step is always shown, so nothing is done twice.
    let mut granted = false;
    with_app(|app| granted = control_granted(app) && !pending.task.unsure);
    let approved = granted
        || unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(prompt),
                w!("Approve computer-control plan?"),
                MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
            )
        } == IDOK;
    if approved {
        for step in pending
            .plan
            .steps
            .iter()
            .filter(|step| computer::consequential_step(step, &pending.elements, &image))
        {
            let question = format!(
                "This step may have an important effect:\n\n{}\n\nAllow this consequential action?",
                step_description(step, &pending.elements)
            );
            if unsafe {
                MessageBoxW(
                    None,
                    &HSTRING::from(question),
                    w!("Confirm consequential action"),
                    MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
                )
            } != IDOK
            {
                CONTROL_APPROVING.set(false);
                with_app(|app| {
                    decline_computer(
                        app,
                        hwnd,
                        pending.generation,
                        &pending.task.done,
                        "Consequential action was not approved.",
                    )
                });
                refresh_orb();
                return;
            }
        }
    }
    CONTROL_APPROVING.set(false);
    if !approved {
        with_app(|app| {
            decline_computer(
                app,
                hwnd,
                pending.generation,
                &pending.task.done,
                "Computer-control plan canceled.",
            )
        });
        refresh_orb();
        return;
    }
    let mut launched = None;
    with_app(|app| {
        if app.chat.is_busy() && capture_token_current(&app.capture_epoch, pending.token) {
            app.control_permission.grant(pending.target);
            app.control_awaiting = false;
            app.control_executing = true;
            app.control_target_name = Some(crate::win::probe::title(pending.target_hwnd));
            launched = Some((
                app.tx.clone(),
                app.capture_epoch.clone(),
                app.control_permission,
                crate::win::probe::pid_of(hwnd),
            ));
            emit(
                app,
                &serde_json::json!({"type":"notice","text":"Computer-control permission granted for this task only. Working through the approved steps…"}),
            );
            emit(app, &desktop_state(app));
        }
    });
    if let Some((tx, epoch, permission, primus_pid)) = launched {
        execute_computer_plan(tx, epoch, hwnd, pending, permission, primus_pid);
    }
    refresh_orb();
}

fn with_epoch() -> Arc<AtomicU64> {
    let mut epoch = None;
    with_app(|app| epoch = Some(app.capture_epoch.clone()));
    epoch.unwrap_or_else(|| Arc::new(AtomicU64::new(u64::MAX)))
}

fn ask_computer(hwnd: HWND, text: &str, target_hwnd: &str, from_prompt: bool) {
    with_app(|app| {
        if app.chat.is_busy() || app.capturing || APPROVING.get() || CONTROL_APPROVING.get() {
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
        let request = serde_json::json!({"type":"computer","text":text,"target":target_hwnd}).to_string();
        let actions = app.chat.handle(&request, &mut app.host);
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
    let custom = load_settings().capture_duration;
    let custom_text = match custom {
        CaptureDuration::CustomMinutes(m) => format!("Use preferred duration ({m} minutes)"),
        _ => "Use preferred duration from Settings".into(),
    };
    let disclosure = unsafe {
        MessageBoxW(
            Some(parent),
            w!(
                "Primus will capture the primary display and send it to Gemini for this answer. The image is not saved. Choose OK to select how long explicit screen-inspection requests may proceed without another prompt. This never enables monitoring."
            ),
            w!("Approve screen inspection"),
            MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
        )
    };
    if disclosure != IDOK {
        return None;
    }

    // Use the existing user32 popup menu rather than TaskDialogIndirect, which
    // requires the Common Controls v6 activation manifest. The user approves
    // by choosing an item; closing the menu cancels without capture.
    match floating::menu(
        parent,
        &[
            (1, "Allow this request only", true),
            (2, "Allow explicit requests for 5 minutes", true),
            (3, "Allow explicit requests for 10 minutes", true),
            (4, "Allow explicit requests for 15 minutes", true),
            (5, "Allow explicit requests for 30 minutes", true),
            (6, "Allow explicit requests for 1 hour", true),
            (7, &custom_text, true),
        ],
    ) {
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

fn control_granted(app: &App) -> bool {
    app.control_grant.remaining(Instant::now(), SystemTime::now()).is_some()
}

/// How long to stop asking about computer tasks. None cancels.
fn control_duration_menu(parent: HWND) -> Option<CaptureDuration> {
    match floating::menu(
        parent,
        &[
            (1, "Allow this task only", true),
            (2, "Allow computer tasks for 5 minutes", true),
            (3, "Allow computer tasks for 10 minutes", true),
            (4, "Allow computer tasks for 15 minutes", true),
            (5, "Allow computer tasks for 30 minutes", true),
            (6, "Allow computer tasks for 1 hour", true),
        ],
    ) {
        1 => Some(CaptureDuration::AskEveryTime),
        2 => Some(CaptureDuration::Minutes(5)),
        3 => Some(CaptureDuration::Minutes(10)),
        4 => Some(CaptureDuration::Minutes(15)),
        5 => Some(CaptureDuration::Minutes(30)),
        6 => Some(CaptureDuration::Minutes(60)),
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
        "controlActive":app.control_permission.is_active() || control_granted(app),
        "controlRemaining":app.control_grant.remaining(Instant::now(),SystemTime::now()).unwrap_or_default().as_secs(),
        "controlTarget":app.control_target_name,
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
        if request["revokeControlAuthorization"].as_bool() == Some(true) {
            app.control_grant.revoke();
            app.capture_epoch.fetch_add(1, Ordering::SeqCst);
            app.control_permission.revoke();
            app.control_executing = false;
            app.control_awaiting = false;
            app.pending_computer = None;
            app.pending_plan = None;
            provider::cancel();
            if app.chat.is_busy() {
                let actions = app.chat.handle(r#"{"type":"stop"}"#, &mut app.host);
                perform(app, hwnd, actions);
            }
            emit(
                app,
                &serde_json::json!({"type":"notice","text":"Computer-control permission revoked. The current task was stopped."}),
            );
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
            (8, "Stop computer task and revoke control", true),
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
        8 => change_desktop(hwnd, &serde_json::json!({"revokeControlAuthorization":true})),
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
const NO_WINDOW: u32 = 0x0800_0000;
/// `(name, app id)` of everything on the Start menu, Store apps included.
static START_APPS: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();

fn start_apps() -> &'static [(String, String)] {
    START_APPS.get_or_init(|| {
        let mut command = std::process::Command::new("powershell.exe");
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; ConvertTo-Json -Compress @(Get-StartApps)",
        ]);
        std::os::windows::process::CommandExt::creation_flags(&mut command, NO_WINDOW);
        let listed: Vec<serde_json::Value> = command
            .output()
            .ok()
            .and_then(|out| serde_json::from_slice(&out.stdout).ok())
            .unwrap_or_default();
        listed
            .iter()
            .filter_map(|app| Some((app["Name"].as_str()?.to_string(), app["AppID"].as_str()?.to_string())))
            .collect()
    })
}

/// Windows of other programs, minimized ones included: `(window, program, title)`.
fn closable_windows() -> Vec<(isize, String, String)> {
    crate::win::probe::windows()
        .into_iter()
        .filter(|(_, info)| info.owner.pid != std::process::id())
        .filter_map(|(window, info)| {
            let image = crate::win::probe::image_path(info.owner.pid)?;
            let program = image.rsplit(['\\', '/']).next()?.to_string();
            let title = crate::win::probe::title(window);
            (!title.trim().is_empty()).then_some((window, program, title))
        })
        .collect()
}

/// Does an open or close request and says what happened. None means this is
/// not one, or names no app, so it is handled as usual.
fn launch(text: &str) -> Option<String> {
    match launcher::parse(text)? {
        launcher::Request::Open(name) => {
            let apps = start_apps();
            let names: Vec<String> = apps.iter().map(|a| a.0.clone()).collect();
            let blank = launcher::blank_word(&name);
            match launcher::matches(&launcher::app_name(&name), &names).as_slice() {
                [] => None,
                [one] => {
                    let (app, id) = &apps[*one];
                    // The id comes from Windows' own list and is one argument.
                    let started = start_app(id, blank);
                    Some(match started {
                        Ok(_) => format!("Opening {app}."),
                        Err(e) => format!("I could not open {app}: {e}"),
                    })
                }
                many => Some(format!(
                    "Which one should I open: {}?",
                    many.iter().map(|i| names[*i].as_str()).collect::<Vec<_>>().join(", ")
                )),
            }
        }
        launcher::Request::Switch(name) => {
            let open = closable_windows();
            let listed: Vec<(String, String)> = open.iter().map(|w| (w.1.clone(), w.2.clone())).collect();
            match launcher::matching_windows(&name, &listed) {
                Ok(found) => {
                    let (window, _, title) = &open[*found.first()?];
                    let window = crate::win::probe::hwnd(*window);
                    // SAFETY: a stale window handle only makes these fail.
                    let switched = unsafe {
                        if IsIconic(window).as_bool() {
                            let _ = ShowWindow(window, SW_RESTORE);
                        }
                        SetForegroundWindow(window).as_bool()
                    };
                    Some(if switched {
                        format!("Switched to {title}.")
                    } else {
                        format!("Windows would not let me switch to {title}. Click it in the taskbar.")
                    })
                }
                Err(titles) => Some(format!("Which one should I switch to: {}?", titles.join("; "))),
            }
        }
        launcher::Request::Close(name) => {
            let open = closable_windows();
            let listed: Vec<(String, String)> = open.iter().map(|w| (w.1.clone(), w.2.clone())).collect();
            match launcher::matching_windows(&name, &listed) {
                Ok(found) if found.is_empty() => None,
                Ok(found) => {
                    for i in &found {
                        // Like clicking X: the app can still ask to save.
                        // SAFETY: a stale window handle only makes this fail.
                        let _ = unsafe {
                            PostMessageW(
                                Some(crate::win::probe::hwnd(open[*i].0)),
                                WM_CLOSE,
                                WPARAM(0),
                                LPARAM(0),
                            )
                        };
                    }
                    Some(format!(
                        "Asked {} to close. If there is unsaved work, it may ask you first.",
                        open[found[0]].2
                    ))
                }
                Err(titles) => Some(format!("Which one should I close: {}?", titles.join("; "))),
            }
        }
    }
}

/// Starts a Start-menu app; `blank` starts Word on an empty document.
fn start_app(id: &str, blank: bool) -> std::io::Result<std::process::Child> {
    if blank {
        let mut command = std::process::Command::new("cmd.exe");
        // A fixed command line: nothing from the request goes into it.
        command.args(["/C", "start", "", "winword.exe", "/w"]);
        std::os::windows::process::CommandExt::creation_flags(&mut command, NO_WINDOW);
        return command.spawn();
    }
    std::process::Command::new("explorer.exe")
        .arg(format!("shell:AppsFolder\\{id}"))
        .spawn()
}

/// Opens the app, then hands the rest of the request to computer control once
/// its window is there. False when this is not such a request.
fn chained(hwnd: HWND, text: &str, from_prompt: bool) -> bool {
    let Some((name, task)) = launcher::parse_chain(text) else {
        return false;
    };
    let mut ready = false;
    with_app(|app| ready = !app.chat.is_busy() && !app.capturing && !app.paused);
    if !ready || CHAIN.lock().is_ok_and(|c| c.is_some()) {
        return false;
    }
    let apps = start_apps();
    let names: Vec<String> = apps.iter().map(|a| a.0.clone()).collect();
    let blank = launcher::blank_word(&name);
    let [one] = launcher::matches(&launcher::app_name(&name), &names)[..] else {
        return false;
    };
    open_then(hwnd, text, one, task, blank, from_prompt);
    true
}

/// Opens app `one`, then does `task` in it once its window is there.
fn open_then(hwnd: HWND, text: &str, one: usize, task: String, blank: bool, from_prompt: bool) {
    let apps = start_apps();
    let (app_name, id) = apps[one].clone();
    let before: Vec<isize> = closable_windows().iter().map(|w| w.0).collect();
    if let Err(e) = start_app(&id, blank) {
        with_app(|app| {
            let actions = app
                .chat
                .answered(text, &format!("I could not open {app_name}: {e}"), &app.host);
            perform(app, hwnd, actions);
        });
        return;
    }
    if task.is_empty() {
        with_app(|app| {
            let actions = app.chat.answered(text, &format!("Opening {app_name}."), &app.host);
            perform(app, hwnd, actions);
        });
        return;
    }
    if let Ok(mut chain) = CHAIN.lock() {
        *chain = Some((format!("In {app_name}: {task}"), None, from_prompt));
    }
    with_app(|app| {
        emit(
            app,
            &serde_json::json!({"type":"notice","text":format!("Opening {app_name}, then doing the rest…")}),
        )
    });
    let window = hwnd.0 as usize;
    thread::spawn(move || {
        let mut found = None;
        for attempt in 0..50 {
            thread::sleep(Duration::from_millis(300));
            let open = closable_windows();
            let listed: Vec<(String, String)> = open.iter().map(|w| (w.1.clone(), w.2.clone())).collect();
            let matching = launcher::matching_windows(&app_name, &listed).unwrap_or_default();
            // A new window first; after 3 s, one the app already had.
            found = matching
                .iter()
                .find(|i| !before.contains(&open[**i].0))
                .or_else(|| matching.first().filter(|_| !blank && attempt >= 10))
                .map(|i| open[*i].0);
            if found.is_some() {
                break;
            }
        }
        // Give the new window time to build its controls.
        thread::sleep(Duration::from_millis(if blank { 3000 } else { 800 }));
        if let Ok(mut chain) = CHAIN.lock()
            && let Some(chain) = chain.as_mut()
        {
            chain.1 = found;
        }
        // SAFETY: posting to our own window.
        let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_CHAIN, WPARAM(0), LPARAM(0)) };
    });
}

/// Asks the model about a request the fixed phrases missed. False when it is
/// not worth asking, so it is handled as usual.
fn routed(hwnd: HWND, request: &serde_json::Value, from_prompt: bool) -> bool {
    let text = request["text"].as_str().unwrap_or_default().trim().to_string();
    if request["routed"].as_bool() == Some(true)
        || !request["target"].as_str().unwrap_or_default().is_empty()
        || !launcher::may_be_action(&text)
    {
        return false;
    }
    let mut key = None;
    with_app(|app| {
        if !app.chat.is_busy() && !app.capturing && !app.paused {
            key = app.host.api_key();
        }
    });
    let Some(key) = key else { return false };
    if ROUTE.lock().is_ok_and(|r| r.is_some()) || CHAIN.lock().is_ok_and(|c| c.is_some()) {
        return false;
    }
    let mut again = request.clone();
    again["routed"] = true.into();
    if let Ok(mut route) = ROUTE.lock() {
        *route = Some((again, String::new(), from_prompt));
    }
    with_app(|app| {
        emit(
            app,
            &serde_json::json!({"type":"notice","text":"Working out what you need…"}),
        )
    });
    let model = load_model();
    let window = hwnd.0 as usize;
    thread::spawn(move || {
        let names: Vec<String> = start_apps().iter().map(|a| a.0.clone()).collect();
        // A failed call leaves the reply empty: the message is handled as usual.
        let raw = ask_model(&model, &key, launcher::route_prompt(&text, &names)).unwrap_or_default();
        if let Ok(mut route) = ROUTE.lock()
            && let Some(route) = route.as_mut()
        {
            route.1 = raw;
        }
        // SAFETY: posting to our own window.
        let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_ROUTE, WPARAM(0), LPARAM(0)) };
    });
    true
}

fn continue_route(hwnd: HWND) {
    let Some((request, raw, from_prompt)) = ROUTE.lock().ok().and_then(|mut r| r.take()) else {
        return;
    };
    let names: Vec<String> = start_apps().iter().map(|a| a.0.clone()).collect();
    match launcher::parse_route(&raw, &names) {
        Some((one, task, blank)) => {
            let text = request["text"].as_str().unwrap_or_default();
            open_then(hwnd, text, one, task, blank, from_prompt);
        }
        None => page_message(hwnd, &request.to_string(), from_prompt),
    }
}

fn continue_chain(hwnd: HWND) {
    let Some((task, window, from_prompt)) = CHAIN.lock().ok().and_then(|mut c| c.take()) else {
        return;
    };
    match window {
        Some(window) => ask_computer(hwnd, &task, &window.to_string(), from_prompt),
        None => with_app(|app| {
            let actions = app.chat.answered(
                &task,
                "I asked Windows to open the app but could not find its window, so I did not do the rest.",
                &app.host,
            );
            perform(app, hwnd, actions);
        }),
    }
}

/// Handles "open X", "close X" and "switch to X" without a model or API key.
fn launched(hwnd: HWND, text: &str, from_prompt: bool) -> bool {
    let mut ready = false;
    with_app(|app| ready = !app.chat.is_busy() && !app.capturing && !app.paused);
    if !ready {
        return false;
    }
    // No borrow here: listing windows and apps can take a moment.
    let Some(reply) = launch(text) else { return false };
    with_app(|app| {
        app.from_prompt = from_prompt;
        if from_prompt {
            let actions = app.chat.handle(r#"{"type":"new"}"#, &mut app.host);
            perform(app, hwnd, actions);
            grow_prompt();
        }
        let actions = app.chat.answered(text, &reply, &app.host);
        perform(app, hwnd, actions);
    });
    refresh_orb();
    true
}

fn page_message(hwnd: HWND, message: &str, from_prompt: bool) {
    let Ok(request) = serde_json::from_str::<serde_json::Value>(message) else {
        return;
    };
    let text = request["text"].as_str().unwrap_or_default().trim();
    let kind = request["type"].as_str().unwrap_or_default();
    if matches!(kind, "send" | "computer" | "inspect") && launcher::dismisses(text) {
        // Posted: the window must not be destroyed inside its own page's
        // callback. Closing it quits Primus, orb and tray icon included.
        // SAFETY: our own window.
        let _ = unsafe { PostMessageW(Some(owner()), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        return;
    }
    if matches!(kind, "send" | "computer") && chained(hwnd, text, from_prompt) {
        return;
    }
    if matches!(kind, "send" | "computer") && launched(hwnd, text, from_prompt) {
        return;
    }
    // The floating prompt starts a new conversation each time.
    if matches!(kind, "new" | "open" | "delete") || (kind == "send" && from_prompt) {
        with_app(forget_files);
    }
    // A file request is never handed to the model that opens apps.
    if matches!(kind, "send" | "computer")
        && !(kind == "send" && Windows.wants_files(text))
        && routed(hwnd, &request, from_prompt)
    {
        return;
    }
    match kind {
        "send" if !text.is_empty() => return ask(hwnd, text, false, from_prompt),
        "inspect" if !text.is_empty() => return ask(hwnd, text, true, from_prompt),
        "computer" if !text.is_empty() => {
            let chosen = request["target"].as_str().unwrap_or_default();
            let found = if chosen.is_empty() {
                find_computer_target(text).map(|window| window.to_string())
            } else {
                Ok(chosen.to_string())
            };
            // Opened over some app: the prompt falls back to it. Otherwise
            // Primus searches the open apps, after asking; see
            // `approve_computer_inspection`.
            let target = found.unwrap_or_else(|_| {
                let mut previous = 0;
                with_app(|app| previous = app.previous);
                let previous = previous.to_string();
                if from_prompt
                    && computer_target_choices()
                        .iter()
                        .any(|a| a["target"] == previous.as_str())
                {
                    previous
                } else {
                    String::new()
                }
            });
            return ask_computer(hwnd, text, &target, from_prompt);
        }
        "computerTargets" if !from_prompt => with_app(|app| {
            emit(
                app,
                &serde_json::json!({"type":"computerTargets","apps":computer_target_choices()}),
            );
        }),
        "openMain" => {
            // Keep the answer: hide the prompt without stopping the reply.
            with_app(|app| app.from_prompt = false);
            with_ui(|ui| {
                // SAFETY: our own window.
                let _ = unsafe { ShowWindow(ui.prompt.hwnd, SW_HIDE) };
            });
            open_main();
        }
        "folders" if !from_prompt => with_app(|app| emit(app, &folder_list())),
        // Posted: a modal box must not open inside the page's callback.
        "addFolder" if !from_prompt => {
            // SAFETY: our own window.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_ADD_FOLDER, WPARAM(0), LPARAM(0)) };
        }
        "removeFolder" if !from_prompt => with_app(|app| {
            // Whatever is running may be using the folder.
            let stopped = app.chat.handle(r#"{"type":"stop"}"#, &mut app.host);
            perform(app, hwnd, stopped);
            let mut allowed = allowed_folders();
            if let Some(index) = request["index"].as_u64() {
                allowed.remove(index as usize);
            }
            if folders_file().is_none_or(|f| allowed.save(&f).is_err()) {
                emit(
                    app,
                    &serde_json::json!({"type":"notice","text":"Could not save the folder list."}),
                );
            }
            forget_files(app);
            emit(app, &folder_list());
        }),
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
        // Closing Primus exits the hub so the next launch starts a fresh process.
        WM_CLOSE => {
            // SAFETY: our own main window. WM_DESTROY performs the shared
            // provider, permission, shortcut, and tray cleanup below.
            let _ = unsafe { DestroyWindow(h) };
        }
        WM_DESTROY if !is_prompt => {
            with_ui(|ui| {
                floating::show_orb(ui.orb, false);
                // SAFETY: our own window.
                let _ = unsafe { ShowWindow(ui.prompt.hwnd, SW_HIDE) };
            });
            provider::cancel();
            with_app(|app| {
                app.capture_epoch.fetch_add(1, Ordering::SeqCst);
                app.screen_permission.revoke();
                app.control_grant.revoke();
                app.control_permission.revoke();
                app.shortcut.release(&mut SystemKeys(h));
            });
            floating::remove_tray(h);
            with_ui(|ui| {
                floating::show_orb(ui.orb, false);
                // SAFETY: our own windows and controllers, on their thread.
                // Closing the web views here keeps them from holding the
                // process open after the message loop ends.
                unsafe {
                    let _ = DestroyWindow(ui.orb);
                    let _ = ui.prompt.controller.Close();
                    let _ = DestroyWindow(ui.prompt.hwnd);
                    let _ = ui.main.controller.Close();
                }
            });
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
        WM_COMPUTER => approve_computer_inspection(h),
        WM_APPROVE_PLAN => approve_computer_plan(h),
        WM_CHAIN => continue_chain(h),
        WM_ROUTE => continue_route(h),
        WM_TIMER if w.0 == CONTROL_TIMER => {
            let mut expired = false;
            with_app(|app| {
                expired = !control_granted(app);
                if expired {
                    app.control_grant.revoke();
                    emit(
                        app,
                        &serde_json::json!({"type":"notice","text":"Computer-control approval expired. Primus will ask again."}),
                    );
                }
                emit(app, &desktop_state(app));
            });
            if expired {
                // SAFETY: our own timer.
                let _ = unsafe { KillTimer(Some(h), CONTROL_TIMER) };
            }
        }
        WM_ADD_FOLDER => add_folder(h),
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

/// Shows the window of the instance that is already running. False if it has
/// none that answers, after giving one that is still starting time to.
fn show_running() -> bool {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        // SAFETY: messages to a window found by name; a stale handle fails.
        unsafe {
            if let Ok(running) = FindWindowW(w!("PrimusWebShell"), w!("Primus"))
                && SendMessageTimeoutW(running, WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 1000, None).0 != 0
            {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let _ = PostMessageW(Some(running), WM_SHOW_MAIN, WPARAM(0), LPARAM(0));
                return true;
            }
        }
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(Duration::from_millis(200));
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
            if show_running() {
                log("Primus is already running; showed its window");
                return Ok(());
            }
            // A leftover process must not stop Primus from opening.
            log("an earlier Primus is not responding; starting anyway");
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
        // Listing installed apps takes a second or two; do it before it is needed.
        let _ = thread::Builder::new().name("primus-apps".into()).spawn(|| {
            start_apps();
        });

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
                control_permission: ControlPermission::default(),
                control_grant: ScreenPermission::default(),
                control_awaiting: false,
                control_target_name: None,
                pending_computer: None,
                pending_plan: None,
                control_executing: false,
                files_memory: Memory::default(),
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
            let _ = ui.set(ManuallyDrop::new(Ui {
                main: main.clone(),
                prompt,
                orb,
            }));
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
    log("starting");
    // There is no console, so a crash would otherwise leave no trace.
    std::panic::set_hook(Box::new(|info| log(&format!("crashed: {info}"))));
    start().inspect_err(|e| {
        log(&format!("could not start: {e}"));
        // SAFETY: both strings live for the call.
        unsafe { MessageBoxW(None, &HSTRING::from(e.as_str()), w!("Primus"), MB_OK | MB_ICONERROR) };
    })
}
