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
    media, plan,
};
use crate::floating::{self, SystemKeys};
use crate::launcher;
use crate::popups;
use crate::provider::ImageInput;
use crate::provider::{self, ChatMessage, ChatProvider, Event};
use crate::screen_permission::ScreenPermission;
use crate::task_host::TaskTools;
use crate::tasks;
use crate::voice::{
    self,
    commands::{self, Kind},
    engine::{Engine, Notice},
    session::{Event as VoiceEvent, State as VoiceState},
};
use crate::voice_host;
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
        atomic::{AtomicU64, AtomicUsize, Ordering},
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
        System::RemoteDesktop::{
            NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
        },
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree},
            LibraryLoader::GetModuleHandleW,
            Threading::{AttachThreadInput, CreateMutexW, GetCurrentThreadId},
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Shell::ShellExecuteW,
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
/// Handle what was said, outside any borrow of the state.
const WM_VOICE: u32 = WM_APP + 11;
static SAID: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
const WM_SESSION_CHANGE: u32 = 0x02B1; // WM_WTSSESSION_CHANGE
const SESSION_LOCK: usize = 7;
const SESSION_UNLOCK: usize = 8;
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
const TALK: usize = 9;
const END_TALK: usize = 10;
const WAKE_WORD: usize = 11;
const MUTE: usize = 12;
const HUSH: usize = 13;
const TASKS: usize = 14;
/// A background task wants the computer, or no longer does.
const WM_TASK_CONTROL: u32 = WM_APP + 13;
const WM_TASK_CONTROL_STOP: u32 = WM_APP + 14;
/// A background task asks whether it may look at the screen.
const WM_TASK_SCREEN: u32 = WM_APP + 16;
/// Its question: whether it is about to capture, and where to answer
/// `(unlocked and not paused, a timed screen approval is running)`.
static SCREEN_CHECK: std::sync::Mutex<Option<ScreenCheck>> = std::sync::Mutex::new(None);
type ScreenCheck = (bool, Sender<(bool, bool)>);
/// Watches a task's computer control until it ends.
const TASK_TIMER: usize = 5;
/// Held by whichever file request is running.
pub(crate) static FILES_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static MAIN_WINDOW: AtomicUsize = AtomicUsize::new(0);
/// A task's instruction waiting for the window thread.
static CONTROL_REQUEST: std::sync::Mutex<Option<(String, Sender<ControlReply>)>> = std::sync::Mutex::new(None);

enum ControlReply {
    Busy,
    Done(Result<String, String>),
}

/// Computer control running for a background task.
struct TaskControl {
    mark: usize,
    reply: Sender<ControlReply>,
    succeeded: bool,
}
/// A background task changed; sent by its worker thread.
const WM_TASKS: u32 = WM_APP + 12;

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
    /// What was done about pop-ups.
    Popups(String),
    Voice(Notice),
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
    voice: Option<Engine>,
    voice_state: VoiceState,
    /// The microphone is open right now.
    microphone: bool,
    /// A spoken request whose reply is being read out: the number of messages
    /// before it, and the reply length last passed on.
    voice_reply: Option<(usize, usize)>,
    /// None if its database could not be opened.
    tasks: Option<Arc<tasks::Manager>>,
    task_control: Option<TaskControl>,
    /// Finished tasks still to be written into the chat.
    task_posts: Vec<(String, String)>,
    locked: bool,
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
        // A spoken request is also answered in the floating window, if open.
        if app.from_prompt || (app.voice_reply.is_some() && visible(ui.prompt.hwnd)) {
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

/// Passes the reply to a spoken request on to the voice, as it arrives.
fn voice_sync(app: &mut App) {
    let Some((mark, sent)) = app.voice_reply else { return };
    let waiting = app.pending.is_some()
        || app.control_awaiting
        || APPROVING.get()
        || CONTROL_APPROVING.get()
        || ROUTE.lock().is_ok_and(|r| r.is_some())
        || CHAIN.lock().is_ok_and(|c| c.is_some());
    let finished = !app.chat.is_busy() && !waiting;
    let mut text = app.chat.reply_after(mark).to_string();
    if finished && text.is_empty() && app.failed {
        text = "Sorry, that did not work. The details are on screen.".into();
    }
    if finished {
        app.voice_reply = None;
    } else if text.len() == sent {
        return;
    } else {
        app.voice_reply = Some((mark, text.len()));
    }
    voice_host::send(VoiceEvent::Reply { text, finished });
}

fn voice_status(app: &App) -> serde_json::Value {
    serde_json::json!({
        "type":"voice",
        "state":app.voice_state.name(),
        "microphone":app.microphone,
        "wake":app.settings.voice.wake,
        "spoken":app.settings.voice.spoken,
        "phrase":app.settings.voice.phrase,
    })
}

/// Runs what was said, the same way as if it had been typed.
fn voice_submit(hwnd: HWND) {
    let Some(text) = SAID.lock().ok().and_then(|mut s| s.take()) else {
        return;
    };
    let mut ready = false;
    with_app(|app| {
        ready = !app.chat.is_busy() && !app.capturing && !app.paused && app.pending.is_none();
        if ready {
            app.voice_reply = Some((app.chat.turn_count(), 0));
        }
    });
    if !ready || APPROVING.get() || CONTROL_APPROVING.get() {
        voice_host::send(VoiceEvent::Reply {
            text: "I am still working on the last request.".into(),
            finished: true,
        });
        return;
    }
    let kind = match commands::kind(&text) {
        Kind::Send => "send",
        Kind::Screen => "inspect",
        Kind::Computer => "computer",
    };
    with_ui(|ui| {
        if visible(ui.prompt.hwnd) {
            post(&ui.prompt, &serde_json::json!({"type":"heard","text":text}));
            grow_prompt_window(ui);
        }
    });
    let request = serde_json::json!({"type":kind,"text":text}).to_string();
    page_message(hwnd, &request, false);
    refresh_orb();
}

fn voice_notice(app: &mut App, hwnd: HWND, notice: Notice) -> Vec<Action> {
    match notice {
        Notice::Status { state, microphone } => {
            app.voice_state = state;
            app.microphone = microphone;
            with_ui(|ui| {
                // The open microphone is always on show, orb setting or not.
                floating::show_orb(ui.orb, (app.settings.orb || microphone) && !app.capturing);
                floating::set_microphone(hwnd, ui.orb, microphone);
            });
            let status = voice_status(app);
            with_ui(|ui| {
                post(&ui.main, &status);
                post(&ui.prompt, &status);
            });
            vec![]
        }
        Notice::Submit(text) => {
            if let Ok(mut said) = SAID.lock() {
                *said = Some(text);
                // SAFETY: posting to our own window.
                let _ = unsafe { PostMessageW(Some(hwnd), WM_VOICE, WPARAM(0), LPARAM(0)) };
            }
            vec![]
        }
        Notice::CancelReply => {
            app.voice_reply = None;
            if let Ok(mut route) = ROUTE.lock() {
                *route = None;
            }
            if let Ok(mut chain) = CHAIN.lock() {
                *chain = None;
            }
            app.pending = None;
            app.chat.handle(r#"{"type":"stop"}"#, &mut app.host)
        }
        Notice::CloseApp => {
            // SAFETY: our own window.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            vec![]
        }
        Notice::Message(text) => {
            let notice = serde_json::json!({"type":"notice","text":text});
            with_ui(|ui| {
                post(&ui.main, &notice);
                if visible(ui.prompt.hwnd) {
                    post(&ui.prompt, &notice);
                }
            });
            vec![]
        }
    }
}

fn pause_voice(app: &App) {
    voice_host::send(VoiceEvent::Paused(app.paused || app.locked));
}

fn refresh_orb() {
    with_app(|app| {
        voice_sync(app);
        task_control_sync(app);
        post_tasks(app);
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
            voice: app.voice_state,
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
        // "Play me a video" is answered even with no folder yet, by saying so.
        media::request(text).is_some_and(|p| p.kind_named)
            || ((plan::file_request(text)
                || media::request(text).is_some()
                || (FILES_OPEN.get() && plan::follow_up(text))
                || FILES_ASKED.get())
                && !allowed_folders().roots().is_empty())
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
pub(crate) fn allowed_folders() -> Access {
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
        let _files = FILES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

pub(crate) fn local_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Primus"))
}

/// Startup trail in `%LOCALAPPDATA%\Primus\startup.log`. Never holds chat
/// text or the key.
pub(crate) fn log(line: &str) {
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

pub(crate) fn load_model() -> String {
    load_settings()
        .model
        .filter(|v| valid_model(v))
        .unwrap_or_else(|| "gemini-2.5-flash".into())
}

/// The stored Gemini key, for background tasks.
pub(crate) fn api_key() -> Option<String> {
    Windows.api_key()
}

pub(crate) fn web_search() -> bool {
    load_settings().web_search
}

/// Opens one installed app for a background task, after the user allowed it.
pub(crate) fn open_app_for_task(name: &str) -> Result<String, String> {
    let apps = start_apps();
    let names: Vec<String> = apps.iter().map(|a| a.0.clone()).collect();
    match launcher::matches(&launcher::app_name(name), &names)[..] {
        [one] => {
            let (app, id) = &apps[one];
            start_app(id, launcher::blank_word(name)).map_err(|e| format!("Could not open {app}: {e}"))?;
            Ok(format!("Opened {app}."))
        }
        [] => Err(format!("No installed app is called {name}.")),
        _ => Err(format!("More than one app matches {name}.")),
    }
}

fn tasks_json(manager: &tasks::Manager) -> serde_json::Value {
    match manager.list() {
        Ok(list) => serde_json::json!({
            "type":"tasks",
            "tasks":list.iter().map(tasks::Task::to_json).collect::<Vec<_>>(),
        }),
        Err(e) => serde_json::json!({"type":"notice","text":e}),
    }
}

/// Refreshes the Task Manager, and tells the user what finished or is asking.
fn tasks_changed(hwnd: HWND) {
    with_app(|app| {
        let Some(manager) = app.tasks.clone() else { return };
        with_ui(|ui| post(&ui.main, &tasks_json(&manager)));
        for event in manager.take_finished() {
            let what: String = event.description.chars().take(60).collect();
            let (title, chat) = match event.state {
                tasks::State::Pending => ("needs you", false),
                tasks::State::Completed => ("finished", true),
                tasks::State::Failed => ("failed", true),
                tasks::State::Running | tasks::State::Cancelled => continue,
            };
            let title = format!("Task {} {title}", event.id);
            let detail = if event.text.is_empty() {
                what.clone()
            } else {
                event.text.clone()
            };
            floating::notify(hwnd, &title, &detail);
            with_ui(|ui| {
                let notice = serde_json::json!({"type":"notice","text":format!("{title}: {what}")});
                post(&ui.main, &notice);
            });
            if chat {
                let mut reply: String = event.text.chars().take(4_000).collect();
                if reply.is_empty() {
                    reply = "Done.".into();
                }
                app.task_posts.push((format!("{title}: {what}"), reply));
            }
        }
    });
    refresh_orb();
}

/// Writes finished tasks into the chat once nothing else is using it.
fn post_tasks(app: &mut App) {
    if app.chat.is_busy() || app.voice_reply.is_some() || app.task_control.is_some() || app.pending.is_some() {
        return;
    }
    for (said, reply) in std::mem::take(&mut app.task_posts) {
        for action in app.chat.answered(&said, &reply, &app.host) {
            // The main window only, and the message box is left alone.
            if let Action::Emit(value) = action
                && value["type"] != "accepted"
            {
                with_ui(|ui| post(&ui.main, &value));
            }
        }
    }
}

/// The window thread owns the permissions, so a task's thread asks it.
fn screen_state(capturing: bool) -> (bool, bool) {
    let window = MAIN_WINDOW.load(Ordering::SeqCst);
    let (reply, answer) = mpsc::channel();
    if let Ok(mut check) = SCREEN_CHECK.lock() {
        *check = Some((capturing, reply));
    }
    // SAFETY: posting to a closed window only fails.
    let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_TASK_SCREEN, WPARAM(0), LPARAM(0)) };
    answer.recv_timeout(Duration::from_secs(5)).unwrap_or((false, false))
}

fn answer_screen_check(hwnd: HWND) {
    let Some((capturing, reply)) = SCREEN_CHECK.lock().ok().and_then(|mut c| c.take()) else {
        return;
    };
    let mut state = (false, false);
    with_app(|app| {
        state = (
            !app.locked && !app.paused,
            app.screen_permission
                .remaining(Instant::now(), SystemTime::now())
                .is_some(),
        );
    });
    if capturing && state.0 {
        floating::notify(hwnd, "Primus is looking at your screen", "For a background task.");
    }
    let _ = reply.send(state);
}

pub(crate) fn screen_granted_for_task() -> bool {
    let (ready, granted) = screen_state(false);
    ready && granted
}

/// One capture for an allowed task step. The picture is not saved.
pub(crate) fn capture_for_task() -> Result<ImageInput, String> {
    if !screen_state(true).0 {
        return Err("The screen is locked or Primus is paused, so nothing was captured.".into());
    }
    grab_primary_display()
}

/// Where the old copy of a file a task changed is kept.
pub(crate) fn backups_dir() -> Option<std::path::PathBuf> {
    local_dir().map(|d| d.join("agent-backups"))
}

/// For a task's worker thread: does `instruction` with computer control and
/// waits for it to end.
pub(crate) fn control_for_task(instruction: &str, stop: &Arc<std::sync::atomic::AtomicBool>) -> Result<String, String> {
    let window = MAIN_WINDOW.load(Ordering::SeqCst);
    let tell = |message| {
        // SAFETY: posting to a closed window only fails.
        let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), message, WPARAM(0), LPARAM(0)) };
    };
    loop {
        let (reply, answer) = mpsc::channel();
        if let Ok(mut request) = CONTROL_REQUEST.lock() {
            *request = Some((instruction.to_string(), reply));
        }
        tell(WM_TASK_CONTROL);
        loop {
            if stop.load(Ordering::SeqCst) {
                tell(WM_TASK_CONTROL_STOP);
                return Err("Cancelled.".into());
            }
            match answer.recv_timeout(Duration::from_millis(200)) {
                Ok(ControlReply::Done(result)) => return result,
                Ok(ControlReply::Busy) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("Computer control stopped.".into()),
            }
        }
        // Something else is using the computer: wait for it.
        for _ in 0..20 {
            if stop.load(Ordering::SeqCst) {
                return Err("Cancelled.".into());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn start_task_control(hwnd: HWND) {
    let Some((instruction, reply)) = CONTROL_REQUEST.lock().ok().and_then(|mut r| r.take()) else {
        return;
    };
    let (mut busy, mut key, mut mark, mut previous) = (true, false, 0, 0);
    with_app(|app| {
        busy = app.chat.is_busy()
            || app.capturing
            || app.paused
            || app.locked
            || app.control_awaiting
            || app.control_executing
            || app.task_control.is_some();
        key = app.host.api_key().is_some();
        mark = app.chat.turn_count();
        previous = app.previous;
    });
    if busy || APPROVING.get() || CONTROL_APPROVING.get() {
        let _ = reply.send(ControlReply::Busy);
        return;
    }
    if !key {
        let _ = reply.send(ControlReply::Done(Err("Add your Gemini API key in Settings.".into())));
        return;
    }
    // The first line names the app; what follows is only text to use.
    let request = instruction.lines().next().unwrap_or_default();
    let target = find_computer_target(request)
        .ok()
        .or_else(|| open_apps().iter().any(|a| a.window == previous).then_some(previous))
        .map(|w| w.to_string())
        .unwrap_or_default();
    with_app(|app| {
        app.task_control = Some(TaskControl {
            mark,
            reply,
            succeeded: false,
        });
    });
    // SAFETY: a repeating timer on our own window, stopped when control ends.
    unsafe { SetTimer(Some(hwnd), TASK_TIMER, 500, None) };
    ask_computer(hwnd, &instruction, &target, false);
}

/// Answers the waiting task once computer control has ended, however it did.
fn task_control_sync(app: &mut App) {
    if app.task_control.is_none()
        || app.chat.is_busy()
        || app.pending_computer.is_some()
        || app.pending_plan.is_some()
        || APPROVING.get()
        || CONTROL_APPROVING.get()
    {
        return;
    }
    let Some(control) = app.task_control.take() else { return };
    let said = app.chat.reply_after(control.mark).to_string();
    // Computer control reports a part-done task as an answer, not an error.
    let unfinished = said.contains("task is not finished") || said.contains("could not plan the next steps");
    let result = if control.succeeded && !unfinished {
        Ok(said)
    } else if said.is_empty() {
        Err("Computer control did not complete.".into())
    } else {
        Err(said)
    };
    let _ = control.reply.send(ControlReply::Done(result));
}

/// A request from the Task Manager panel.
fn task_request(request: &serde_json::Value) {
    with_app(|app| {
        let Some(manager) = app.tasks.clone() else {
            emit(
                app,
                &serde_json::json!({"type":"notice","text":"The task list could not be opened. See startup.log."}),
            );
            return;
        };
        let id = request["id"].as_i64().unwrap_or_default();
        let done = match request["action"].as_str().unwrap_or_default() {
            "create" => {
                let mut text = request["text"].as_str().unwrap_or_default().to_string();
                let mut when = tasks::Schedule {
                    run_at: request["runAt"].as_i64(),
                    daily: request["daily"].as_bool() == Some(true),
                };
                if when.run_at.is_none() {
                    let (rest, read) = tasks::schedule::split(&text, tasks::store::now(), file_host::utc_offset());
                    text = rest;
                    when.run_at = read.run_at;
                    when.daily |= read.daily;
                }
                if when.daily && when.run_at.is_none() {
                    when.run_at = Some(tasks::store::now());
                }
                manager.schedule(&text, when).map(|_| ())
            }
            "cancel" => manager.cancel(id),
            "allow" if app.control_executing => {
                Err("Primus is controlling the computer. Allow this once it has finished.".into())
            }
            "allow" => manager.allow(id),
            "retry" => manager.retry(id).map(|_| ()),
            "resume" => manager.resume(id).map(|_| ()),
            "pause" => manager.pause(id),
            "answer" => manager.answer(id, request["text"].as_str().unwrap_or_default()),
            "remove" => manager.remove(id),
            _ => Ok(()),
        };
        with_ui(|ui| {
            post(&ui.main, &tasks_json(&manager));
            if let Err(e) = done {
                post(&ui.main, &serde_json::json!({"type":"notice","text":e}));
            } else if request["action"] == "create" {
                post(&ui.main, &serde_json::json!({"type":"taskCreated"}));
            }
        });
    });
}

/// "14:05 on 2026-12-27", in local time.
fn local_time(ms: i64) -> String {
    let local = ms / 1000 + file_host::utc_offset();
    let (year, month, day) = crate::files::assistant::date(local);
    let minutes = local.rem_euclid(86_400) / 60;
    format!(
        "{:02}:{:02} on {year:04}-{month:02}-{day:02}",
        minutes / 60,
        minutes % 60
    )
}

/// "Task: ...", "in the background, ..." or "remind me ..." starts a task.
fn background_task(hwnd: HWND, text: &str, from_prompt: bool) -> bool {
    let (timeless, when) = tasks::schedule::split(text, tasks::store::now(), file_host::utc_offset());
    let Some(description) = tasks::from_request(&timeless) else {
        return false;
    };
    // "Remind me what we said" is a question, not a reminder.
    let lower = description.to_lowercase();
    if lower.starts_with("remind me") && !lower.starts_with("remind me to ") && when.run_at.is_none() {
        return false;
    }
    let mut handled = false;
    with_app(|app| {
        let Some(manager) = app.tasks.clone() else { return };
        if app.chat.is_busy() || app.capturing {
            return;
        }
        let reply = match manager.schedule(&description, when) {
            Ok(task) => match task.run_at {
                Some(at) => format!(
                    "Task {} is set for {}{}. Keep Primus running; open Tasks to change it.",
                    task.id,
                    local_time(at),
                    if task.daily { ", every day" } else { "" }
                ),
                None => format!(
                    "Task {} is queued. I will work on it in the background; open Tasks to follow it.",
                    task.id
                ),
            },
            Err(e) => e,
        };
        app.from_prompt = from_prompt;
        if from_prompt {
            let actions = app.chat.handle(r#"{"type":"new"}"#, &mut app.host);
            perform(app, hwnd, actions);
            grow_prompt();
        }
        let actions = app.chat.answered(text, &reply, &app.host);
        perform(app, hwnd, actions);
        handled = true;
    });
    handled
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
        } else if load_settings().web_search {
            provider::GeminiProvider.stream_searching(&model, &key, &messages, &mut on_event)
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

/// One picture of the primary display.
fn grab_primary_display() -> Result<ImageInput, String> {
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
            let result = grab_primary_display();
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
Return ONLY one JSON object with this schema: {{\"summary\":string,\"steps\":[{{\"element\":integer,\"action\":\"press\"|\"focus\"|\"type\"|\"select\"|\"scroll\"|\"key\"|\"shortcut\",\"reason\":string, optional \"text\":string, optional \"direction\":\"up\"|\"down\", optional \"notches\":1..3, optional \"keys\":\"ctrl+a\"|\"ctrl+c\"|\"ctrl+x\"|\"ctrl+v\"|\"ctrl+z\"|\"ctrl+y\"|\"ctrl+f\"|\"ctrl+t\"|\"ctrl+n\"|\"ctrl+l\"|\"ctrl+s\"|\"ctrl+w\"|\"shift+tab\", optional \"key\":\"tab\"|\"escape\"|\"enter\"|\"up\"|\"down\"|\"left\"|\"right\"|\"home\"|\"end\"|\"pageup\"|\"pagedown\"}}],\"more\":boolean}}. \"select\" highlights the exact \"text\" inside a control. \"type\" works on fields, comboboxes and documents, always appends and never replaces a selection. When asked to write something, compose it yourself and write it at the full length asked for and put all of it in one type step of at most 10000 characters. Shortcuts apply only to fields, comboboxes and documents. \"press\" works only on button, link, menuitem, tab, checkbox, radio and combobox roles. Never type into any other role. If there is no field or document to type into yet, only press the control that creates or opens one (such as Blank document or New) and set \"more\" to true. Set \"more\" to false only if the whole instruction is finished once these steps have run; otherwise true, and you will be shown the app again. If a pop-up or dialog that the instruction did not ask for is in the way, first press its Close, Not now or Cancel button; never accept, agree, buy, sign in or install to get past it. Use at most six steps. Keep the target in the background: never use focus; type into fields with the type action. Use only element numbers present in the table. Never invent coordinates, controls, element IDs, or executable commands. If the target is ambiguous or the request cannot be performed with these controls, return {{\"summary\":\"Cannot safely identify the requested control\",\"steps\":[]}}. Do not plan sending/submitting/purchasing/deleting/installing/overwriting or other consequential actions unless the user explicitly requested that exact action."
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
    computer::parse_plan_prefix(&ask_model(model, key, retry)?, elements)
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
                    let tree = match ax.tree(target.binding, target.region, target.frame) {
                        Ok(tree) => tree,
                        Err(error) => {
                            why = error;
                            continue;
                        }
                    };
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
    /// A click or key was accepted, but nothing in the control list changed:
    /// a toggle, or an effect the list cannot show.
    NoChange,
    /// Text was sent and cannot be found afterwards.
    Unverified,
}

/// How long a slow app gets to show the effect of a step.
const EFFECT_WAIT: Duration = Duration::from_millis(3000);
const EFFECT_POLL: Duration = Duration::from_millis(250);

/// Puts the app in front, so keys reach it. Windows ignores the plain call
/// from a background process, so the input queues are joined for the moment.
fn to_front(hwnd: HWND) {
    // SAFETY: plain window calls; a stale handle only makes them fail.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if SetForegroundWindow(hwnd).as_bool() {
            return;
        }
        let front = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let me = GetCurrentThreadId();
        if front != 0 && front != me && AttachThreadInput(me, front, true).as_bool() {
            let _ = SetForegroundWindow(hwnd);
            let _ = AttachThreadInput(me, front, false);
        }
    }
}

/// Pastes into a focused control: at its end, or over all of it.
fn paste(
    ax: &mut crate::win::ax::WinAx,
    input: &mut crate::win::input::WinInput,
    target: TargetBinding,
    hwnd: HWND,
    element: &freefall_client_core::protocol::AxElement,
    text: &str,
    over: bool,
    live: &dyn Fn() -> bool,
) -> Result<(), String> {
    to_front(hwnd);
    ax.focus_element(target, element)?;
    thread::sleep(Duration::from_millis(150));
    ax.has_focus(target, element)?;
    if !live() {
        return Err("Computer task stopped.".into());
    }
    let first = if over { "a" } else { "end" };
    let events = [
        PlannedEvent::KeyDown { key: "ctrl".into() },
        PlannedEvent::KeyDown { key: first.into() },
        PlannedEvent::KeyUp { key: first.into() },
        PlannedEvent::KeyUp { key: "ctrl".into() },
        PlannedEvent::KeyDown { key: "ctrl".into() },
        PlannedEvent::KeyDown { key: "v".into() },
        PlannedEvent::KeyUp { key: "v".into() },
        PlannedEvent::KeyUp { key: "ctrl".into() },
    ];
    // Pasted, not typed: see win::clipboard.
    crate::win::clipboard::lend(text, || input.post(&events, Mode::Drive, Some(target))).map(|_| ())
}

fn run_step(
    ax: &mut crate::win::ax::WinAx,
    input: &mut crate::win::input::WinInput,
    target: TargetBinding,
    hwnd: HWND,
    step: &computer::Step,
    elements: &[freefall_client_core::protocol::AxElement],
    live: &dyn Fn() -> bool,
    // Set once text may have reached the app.
    sent: &mut bool,
) -> Result<Outcome, String> {
    let original = elements
        .iter()
        .find(|e| e.n == Some(step.element))
        .ok_or("Planned UI element is missing.")?;
    // A control made by the step before can take a moment to appear.
    let started = Instant::now();
    let (before, current) = loop {
        let (_, before) = read_computer_tree(ax, target, hwnd)?;
        match computer::find_revalidated_element(original, &before) {
            Ok(current) => break (before, current),
            Err(error) if started.elapsed() >= EFFECT_WAIT || !live() => return Err(error),
            Err(_) => thread::sleep(EFFECT_POLL),
        }
    };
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
            paste(ax, input, target, hwnd, &current, text, false, live)?;
            *sent = true;
        }
        // Appending to the address shown would make a broken one.
        StepAction::Type(text)
            if computer::address_bar(&current)
                && computer::browser_app(&crate::win::probe::image_path(target.pid).unwrap_or_default()) =>
        {
            paste(ax, input, target, hwnd, &current, text, true, live)?;
            *sent = true;
        }
        StepAction::Type(text) => match ax.act(target, &current, &AxAction::Insert(text.clone())) {
            Ok(_) => *sent = true,
            // Many search and address boxes take no value, only keys.
            Err(error) if error.contains("takes no text") => {
                paste(ax, input, target, hwnd, &current, text, false, live)?;
                *sent = true;
            }
            Err(error) => return Err(error),
        },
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
            // Office, browsers and Store apps ignore keys posted to them in
            // the background, so the app is brought to the front.
            to_front(hwnd);
            if matches!(current.role.as_str(), "field" | "combobox" | "document") {
                ax.focus_element(target, &current)?;
                thread::sleep(Duration::from_millis(100));
                ax.has_focus(target, &current)?;
            }
            if !live() {
                return Err("Computer task stopped.".into());
            }
            let key = key.name();
            let events = [
                PlannedEvent::KeyDown { key: key.into() },
                PlannedEvent::KeyUp { key: key.into() },
            ];
            input.post(&events, Mode::Drive, Some(target))?;
        }
        StepAction::Shortcut(shortcut) => {
            // Windows only honors a shortcut in the app that is in front, so
            // bring it there; the input layer refuses if it is not.
            to_front(hwnd);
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
    // Selections and focus moves do not show in the control tree.
    if matches!(
        step.action,
        StepAction::Focus
            | StepAction::Shortcut(
                computer::Shortcut::SelectAll | computer::Shortcut::Address | computer::Shortcut::PreviousField,
            )
    ) {
        thread::sleep(EFFECT_POLL);
        return Ok(Outcome::Unchecked);
    }
    let started = Instant::now();
    loop {
        thread::sleep(EFFECT_POLL);
        let done = match &step.action {
            // SAFETY: a plain read.
            StepAction::Shortcut(computer::Shortcut::Copy | computer::Shortcut::Cut) => unsafe {
                GetClipboardSequenceNumber() != clipboard
            },
            // A dialog that the step closed is itself the effect.
            // SAFETY: a plain query.
            _ if !unsafe { IsWindow(Some(hwnd)) }.as_bool() => {
                crate::win::probe::start_time(target.pid) == Some(target.start_time)
            }
            action => {
                let (_, after) = read_computer_tree(ax, target, hwnd)?;
                match action {
                    // The control is read in full here only to check the
                    // result; it is not sent anywhere. The table itself keeps
                    // just the start of a long value.
                    StepAction::Type(text) => computer::find_revalidated_element(original, &after).is_ok_and(|e| {
                        ax.document_text(target, &e)
                            .is_ok_and(|all| computer::holds_typed(&all, text))
                            || ax
                                .field_value(target, &e)
                                .is_ok_and(|all| computer::holds_typed(&all, text))
                    }),
                    _ => before != after,
                }
            }
        };
        if done {
            return Ok(Outcome::Verified);
        }
        if started.elapsed() >= EFFECT_WAIT || !live() {
            break;
        }
    }
    Ok(match step.action {
        StepAction::Type(_) => Outcome::Unverified,
        _ => Outcome::NoChange,
    })
}

/// Waits until the app's controls stop changing, so the next plan is not made
/// from a half-drawn window.
fn settle(ax: &mut crate::win::ax::WinAx, target: TargetBinding, hwnd: HWND, live: &dyn Fn() -> bool) {
    let started = Instant::now();
    let mut last = None;
    while live() && started.elapsed() < Duration::from_secs(4) {
        thread::sleep(Duration::from_millis(400));
        let Ok((_, now)) = read_computer_tree(ax, target, hwnd) else {
            return;
        };
        if last.as_ref() == Some(&now) {
            return;
        }
        last = Some(now);
    }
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
                let mut quiet = 0;
                let mut typing_failed = false;
                for (index, step) in plan.steps.iter().enumerate() {
                    if !live() {
                        return Err("Computer task stopped or control permission was revoked.".into());
                    }
                    let text = format!("Step {} of {}: {}", index + 1, plan.steps.len(), step.reason);
                    let _ = worker_tx.send(Reply::ComputerProgress(token, text));
                    wake();
                    let what = step_description(step, &elements);
                    let mut sent = false;
                    match run_step(&mut ax, &mut input, target, hwnd, step, &elements, &live, &mut sent) {
                        Ok(Outcome::Verified) => {
                            verified += 1;
                            task.done.push(format!("Done and verified: {what}"));
                        }
                        Ok(Outcome::Unchecked) => {
                            unchecked += 1;
                            task.done.push(format!("Sent, effect not observable: {what}"));
                        }
                        Ok(Outcome::NoChange) => {
                            quiet += 1;
                            task.done.push(format!(
                                "Sent, but nothing visibly changed (it may still have worked): {what}"
                            ));
                        }
                        Ok(Outcome::Unverified) => {
                            typing_failed = true;
                            task.done.push(format!("Sent, but nothing visibly changed: {what}"));
                            problem = Some(format!("The result of \"{what}\" could not be verified."));
                            break;
                        }
                        Err(error) => {
                            if !live() {
                                return Err(error);
                            }
                            typing_failed = sent && matches!(step.action, StepAction::Type(_));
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
                if quiet > 0 {
                    report.push_str(&format!(" {quiet} showed no visible change."));
                }
                if let Some(problem) = &problem {
                    report.push(' ');
                    report.push_str(problem);
                }
                // Text that may be partly or wholly in place is never planned
                // again: that writes it twice.
                if typing_failed {
                    report.push_str(" Primus stopped so it does not type the text twice. Check the document.");
                    return Ok(Reply::ComputerFinished(generation, token, Ok(report)));
                }
                // A step with no visible effect is checked by looking again.
                if problem.is_none() && quiet == 0 && !plan.more {
                    return Ok(Reply::ComputerFinished(generation, token, Ok(report)));
                }
                task.round += 1;
                task.unsure = problem.is_some() || quiet > 0;
                if task.round >= computer::MAX_ROUNDS {
                    report.push_str(" The task is not finished: it reached its step limit. Ask me to carry on.");
                    return Ok(Reply::ComputerFinished(generation, token, Ok(report)));
                }
                let text = "Looking at the app again to plan the next steps…".to_string();
                let _ = worker_tx.send(Reply::ComputerProgress(token, text));
                wake();
                // A step may have opened a dialog that takes a moment to appear.
                thread::sleep(Duration::from_millis(400));
                let next = (|| {
                    let now = current_window(target, target_hwnd, primus_pid)?;
                    settle(&mut ax, target, now.hwnd, &live);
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
                if let Some(control) = app.task_control.as_mut() {
                    control.succeeded = result.is_ok();
                }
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
            Reply::Popups(text) => vec![Action::Emit(serde_json::json!({"type":"notice","text":text}))],
            Reply::Voice(notice) => voice_notice(app, hwnd, notice),
        };
        perform(app, hwnd, actions);
    }
}

/// The microphone button on the orb: starts listening, with the floating
/// window to show what is heard and answered, or stops.
fn orb_talk(hwnd: HWND) {
    let (mut state, mut usable) = (VoiceState::Off, false);
    with_app(|app| {
        state = app.voice_state;
        usable = !app.paused && !app.capturing && !APPROVING.get();
    });
    match state {
        VoiceState::Speaking => voice_host::send(VoiceEvent::Hush),
        VoiceState::Listening | VoiceState::FollowUp | VoiceState::Transcribing | VoiceState::Thinking => {
            voice_host::send(VoiceEvent::End)
        }
        // A spoken request never answers an approval.
        VoiceState::Confirming => {}
        VoiceState::Off | VoiceState::Standby | VoiceState::MicUnavailable if usable => {
            open_prompt(hwnd);
            voice_host::send(VoiceEvent::Talk);
        }
        _ => {}
    }
}

/// The shortcut or the orb.
fn activate(hwnd: HWND) {
    let mut speaking = false;
    with_app(|app| speaking = app.voice_state == VoiceState::Speaking);
    if speaking {
        voice_host::send(VoiceEvent::Hush);
        return;
    }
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
    with_ui(grow_prompt_window);
}

fn grow_prompt_window(ui: &Ui) {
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
    voice_host::confirm("Please approve on screen. Primus wants to capture your screen.");
    let duration = screen_approval_dialog(asker);
    voice_host::confirmed();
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
    if !granted {
        voice_host::confirm("Please approve on screen. Primus wants to look at your apps.");
    }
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
    voice_host::confirmed();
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
    match text.char_indices().nth(600) {
        Some((end, _)) => format!("{}… ({} characters in all)", &text[..end], text.chars().count()),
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
    with_app(|app| {
        // A task's plan is always shown: it may carry text read elsewhere.
        granted = control_granted(app) && !pending.task.unsure && app.task_control.is_none();
    });
    if !granted {
        voice_host::confirm("Please check the plan on screen, and click to approve it.");
    }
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
            voice_host::confirm("Please confirm on screen. This step may have an important effect.");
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
                voice_host::confirmed();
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
    voice_host::confirmed();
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
        "closePopups":app.settings.close_popups,
        "webSearch":app.settings.web_search,
        "activation":if app.settings.open_main { "main" } else { "prompt" },
        "error":app.shortcut_error,
        "captureDuration":app.settings.capture_duration.setting_value(),
        "customMinutes":match app.settings.capture_duration { CaptureDuration::CustomMinutes(m)=>m,_=>10 },
        "authorizationRemaining":app.screen_permission.remaining(Instant::now(),SystemTime::now()).unwrap_or_default().as_secs(),
        "controlActive":app.control_permission.is_active() || control_granted(app),
        "controlRemaining":app.control_grant.remaining(Instant::now(),SystemTime::now()).unwrap_or_default().as_secs(),
        "controlTarget":app.control_target_name,
        "voice":{
            "wake":app.settings.voice.wake,
            "phrase":app.settings.voice.phrase,
            "sensitivity":app.settings.voice.sensitivity_name(),
            "microphone":app.settings.voice.microphone,
            "voice":app.settings.voice.voice,
            "rate":app.settings.voice.rate,
            "spoken":app.settings.voice.spoken,
            "followUp":app.settings.voice.follow_up,
            "recognizer":app.settings.voice.recognizer_name(),
            "bargeIn":app.settings.voice.barge_in_name(),
        },
    })
}

/// Stores the settings and tells the main page.
fn keep_settings(app: &App) {
    let saved = save_settings(&app.settings);
    with_ui(|ui| {
        floating::show_orb(ui.orb, (app.settings.orb || app.microphone) && !app.capturing);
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
        if let Some(close) = request["closePopups"].as_bool() {
            app.settings.close_popups = close;
        }
        if let Some(search) = request["webSearch"].as_bool() {
            app.settings.web_search = search;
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
        if let Some(changes) = request["voice"].as_object() {
            for (name, key) in [
                ("wake", "voice_wake"),
                ("phrase", "voice_phrase"),
                ("sensitivity", "voice_sensitivity"),
                ("microphone", "voice_microphone"),
                ("voice", "voice_name"),
                ("rate", "voice_rate"),
                ("spoken", "voice_spoken"),
                ("followUp", "voice_follow_up"),
                ("recognizer", "voice_recognizer"),
                ("bargeIn", "voice_barge_in"),
            ] {
                let value = match changes.get(name) {
                    Some(serde_json::Value::Bool(on)) => if *on { "on" } else { "off" }.to_string(),
                    Some(serde_json::Value::String(text)) => text.clone(),
                    Some(serde_json::Value::Number(n)) => n.to_string(),
                    _ => continue,
                };
                if name == "phrase" && voice::valid_phrase(&value).is_none() {
                    emit(
                        app,
                        &serde_json::json!({"type":"notice","text":"The wake phrase needs two to four plain words, such as \"Hey Primus\"."}),
                    );
                    continue;
                }
                app.settings.voice.read(key, &value);
            }
            voice_host::send(VoiceEvent::Settings(app.settings.voice.clone()));
            emit(app, &voice_status(app));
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
    let (mut wake, mut spoken, mut talking) = (false, true, false);
    with_app(|app| {
        (orb, paused) = (app.settings.orb, app.paused);
        (wake, spoken) = (app.settings.voice.wake, app.settings.voice.spoken);
        talking = !matches!(app.voice_state, VoiceState::Off | VoiceState::Standby);
    });
    // The menu runs its own message loop, so the state must not be borrowed.
    let chosen = floating::menu(
        hwnd,
        &[
            (OPEN, "Open Primus", true),
            (TALK, "Talk to Primus", !paused),
            (END_TALK, "End voice conversation", talking),
            (HUSH, "Stop speaking", talking),
            (
                WAKE_WORD,
                if wake {
                    "Turn wake word off"
                } else {
                    "Turn wake word on"
                },
                true,
            ),
            (
                MUTE,
                if spoken {
                    "Mute spoken replies"
                } else {
                    "Unmute spoken replies"
                },
                true,
            ),
            (INSPECT, "Ask about screen", !paused),
            (7, "Revoke screen authorization", true),
            (8, "Stop computer task and revoke control", true),
            (TASKS, "Task Manager", true),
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
        TASKS => {
            open_main();
            with_ui(|ui| post(&ui.main, &serde_json::json!({"type":"openTasks"})));
        }
        SETTINGS => {
            open_main();
            with_ui(|ui| post(&ui.main, &serde_json::json!({"type":"openSettings"})));
        }
        7 => change_desktop(hwnd, &serde_json::json!({"revokeCaptureAuthorization":true})),
        8 => change_desktop(hwnd, &serde_json::json!({"revokeControlAuthorization":true})),
        TOGGLE_ORB => change_desktop(hwnd, &serde_json::json!({"orb":!orb})),
        PAUSE => {
            with_app(|app| {
                app.paused = !paused;
                pause_voice(app);
            });
            refresh_orb();
        }
        TALK => voice_host::send(VoiceEvent::Talk),
        END_TALK => voice_host::send(VoiceEvent::End),
        HUSH => voice_host::send(VoiceEvent::Hush),
        WAKE_WORD => change_desktop(hwnd, &serde_json::json!({"voice":{"wake":!wake}})),
        MUTE => change_desktop(hwnd, &serde_json::json!({"voice":{"spoken":!spoken}})),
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

/// Puts away the pop-ups of the app that owns `window`, using only buttons
/// that accept nothing (see `popups`). The controls are read on this computer
/// and sent nowhere. Returns what was closed.
fn close_popups(ax: &mut crate::win::ax::WinAx, window: isize) -> Vec<String> {
    let mut closed = Vec::new();
    // One pop-up often hides another; never more than a few.
    for _ in 0..3 {
        let Ok(target) = computer_target(window, std::process::id()) else {
            break;
        };
        // The whole desktop, so a pop-up beside the main window is seen too.
        // SAFETY: plain queries.
        let (x, y, w, h) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        let frame = [w.max(1) as u32, h.max(1) as u32];
        let region = [f64::from(x), f64::from(y), f64::from(frame[0]), f64::from(frame[1])];
        let Ok(tree) = ax.tree(target.binding, region, frame) else {
            break;
        };
        let (elements, _) = privacy::element_table(&tree, target.binding, frame);
        let Some(button) = popups::find(&elements) else {
            break;
        };
        let said = popups::describe(button);
        // The same pop-up still there after pressing means the press failed.
        if closed.contains(&said) || ax.act(target.binding, button, &AxAction::Press).is_err() {
            break;
        }
        closed.push(said);
        thread::sleep(Duration::from_millis(700));
    }
    closed
}

/// The on-screen windows of an app, by the name it was opened under.
fn app_windows(app_name: &str) -> Vec<isize> {
    let open = closable_windows();
    let listed: Vec<(String, String)> = open.iter().map(|w| (w.1.clone(), w.2.clone())).collect();
    launcher::matching_windows(app_name, &listed)
        .unwrap_or_default()
        .into_iter()
        .map(|i| open[i].0)
        .collect()
}

/// Watches an app just opened for the pop-ups that appear as it starts. The
/// windows are looked up each time: a splash screen comes and goes.
fn watch_popups(app_name: &str) -> Vec<String> {
    let mut closed: Vec<String> = Vec::new();
    if !load_settings().close_popups || crate::win::init().is_err() {
        return closed;
    }
    let Ok(mut ax) = crate::win::ax::WinAx::new(true) else {
        return closed;
    };
    let started = Instant::now();
    // Office shows its pop-ups a few seconds after the window itself.
    let lower = app_name.to_lowercase();
    let office = ["word", "excel", "powerpoint", "outlook", "onenote"]
        .iter()
        .any(|a| lower.split(' ').any(|w| w == *a));
    let patience = Duration::from_secs(if office { 8 } else { 3 });
    while started.elapsed() < patience && closed.len() < 4 {
        let mut seen = Vec::new();
        for window in app_windows(app_name) {
            let owner = crate::win::probe::owner_of(crate::win::probe::hwnd(window)).0;
            if !seen.contains(&owner) && computer_target(window, std::process::id()).is_ok() {
                seen.push(owner);
                closed.extend(close_popups(&mut ax, window));
            }
        }
        thread::sleep(Duration::from_millis(1000));
    }
    closed
}

/// The window of an app that was just opened, once there is one.
fn new_window(app_name: &str, before: &[isize], reuse: bool) -> Option<isize> {
    for attempt in 0..60 {
        thread::sleep(Duration::from_millis(300));
        let open = closable_windows();
        let listed: Vec<(String, String)> = open.iter().map(|w| (w.1.clone(), w.2.clone())).collect();
        let matching = launcher::matching_windows(app_name, &listed).unwrap_or_default();
        // A new window first; after 3 s, one the app already had.
        let found = matching
            .iter()
            .find(|i| !before.contains(&open[**i].0))
            .or_else(|| matching.first().filter(|_| reuse && attempt >= 10))
            .map(|i| open[*i].0);
        if found.is_some() {
            return found;
        }
    }
    None
}

/// After a plain "open X": waits for the window and clears its pop-ups,
/// reporting through `tx`.
fn after_opening(hwnd: HWND, app_name: String, before: Vec<isize>) {
    let mut tx = None;
    with_app(|app| tx = Some(app.tx.clone()));
    let Some(tx) = tx else { return };
    let window = hwnd.0 as usize;
    thread::spawn(move || {
        if new_window(&app_name, &before, false).is_none() {
            return;
        }
        let closed = watch_popups(&app_name);
        if !closed.is_empty() && tx.send(Reply::Popups(closed_text(&closed))).is_ok() {
            // SAFETY: posting to our own window.
            let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_PROVIDER, WPARAM(0), LPARAM(0)) };
        }
    });
}

fn closed_text(closed: &[String]) -> String {
    format!("Closed a pop-up: {}", closed.join("; "))
}

/// Looks for a pop-up to close away from the window's thread, which cannot
/// use UI Automation this way, and reports when done.
fn close_popups_later(hwnd: HWND) {
    let mut tx = None;
    with_app(|app| tx = Some(app.tx.clone()));
    let Some(tx) = tx else { return };
    let window = hwnd.0 as usize;
    thread::spawn(move || {
        if tx.send(Reply::Popups(close_open_popups())).is_ok() {
            // SAFETY: posting to our own window.
            let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_PROVIDER, WPARAM(0), LPARAM(0)) };
        }
    });
}

/// "Close the popup": the first open app that has one that is safe to close.
fn close_open_popups() -> String {
    let Ok(mut ax) = crate::win::init().and_then(|()| crate::win::ax::WinAx::new(true)) else {
        return "I could not look at the open apps.".into();
    };
    let mut seen = Vec::new();
    for app in open_apps() {
        let owner = crate::win::probe::owner_of(crate::win::probe::hwnd(app.window)).0;
        if seen.contains(&owner) || seen.len() >= 8 {
            continue;
        }
        seen.push(owner);
        let closed = close_popups(&mut ax, app.window);
        if !closed.is_empty() {
            return closed_text(&closed);
        }
    }
    "I found no pop-up that is safe to close. Ones that ask you to accept, sign in, save or delete something are left for you.".into()
}

/// Does an open or close request and says what happened. None means this is
/// not one, or names no app, so it is handled as usual.
fn launch(hwnd: HWND, text: &str) -> Option<String> {
    match launcher::parse(text)? {
        launcher::Request::ClosePopup => {
            close_popups_later(hwnd);
            Some("Looking for a pop-up to close…".into())
        }
        launcher::Request::Open(name) => {
            let apps = start_apps();
            let names: Vec<String> = apps.iter().map(|a| a.0.clone()).collect();
            let blank = launcher::blank_word(&name);
            match launcher::matches(&launcher::app_name(&name), &names).as_slice() {
                [] => None,
                [one] => {
                    let (app, id) = &apps[*one];
                    let before: Vec<isize> = closable_windows().iter().map(|w| w.0).collect();
                    // The id comes from Windows' own list and is one argument.
                    let started = start_app(id, blank);
                    Some(match started {
                        Ok(_) => {
                            after_opening(hwnd, app.clone(), before);
                            format!("Opening {app}.")
                        }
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
        after_opening(hwnd, app_name, before);
        return;
    }
    if let Ok(mut chain) = CHAIN.lock() {
        *chain = Some((format!("In {app_name}: {task}"), None, from_prompt));
    }
    let mut tx = None;
    with_app(|app| {
        tx = Some(app.tx.clone());
        emit(
            app,
            &serde_json::json!({"type":"notice","text":format!("Opening {app_name}, then doing the rest…")}),
        )
    });
    let window = hwnd.0 as usize;
    thread::spawn(move || {
        let mut found = new_window(&app_name, &before, !blank);
        // Give the new window time to build its controls.
        thread::sleep(Duration::from_millis(if blank { 3000 } else { 800 }));
        // Clear the way before the task is planned.
        let closed = found.map(|_| watch_popups(&app_name)).unwrap_or_default();
        // The first window seen may have been a splash screen.
        if found.is_some_and(|w| !app_windows(&app_name).contains(&w)) {
            found = app_windows(&app_name).first().copied();
        }
        if let Ok(mut chain) = CHAIN.lock()
            && let Some(chain) = chain.as_mut()
        {
            chain.1 = found;
        }
        // SAFETY: posting to our own window.
        let wake = |message| unsafe { PostMessageW(Some(HWND(window as *mut _)), message, WPARAM(0), LPARAM(0)) };
        if !closed.is_empty()
            && let Some(tx) = tx
            && tx.send(Reply::Popups(closed_text(&closed))).is_ok()
        {
            let _ = wake(WM_PROVIDER);
        }
        let _ = wake(WM_CHAIN);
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
        None => {
            let mut request = request;
            if launcher::route_here(&raw) {
                request["type"] = "computer".into();
            }
            page_message(hwnd, &request.to_string(), from_prompt)
        }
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
    let Some(reply) = launch(hwnd, text) else {
        return false;
    };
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

/// The topmost open window of an app, by the name people use for it.
fn window_of(name: &str) -> Option<isize> {
    let programs: &[&str] = match name {
        "word" => &["winword"],
        "powerpoint" => &["powerpnt"],
        "edge" => &["msedge"],
        "vscode" => &["code"],
        "browser" => &["chrome", "msedge", "firefox", "brave"],
        "calculator" => &["calculatorapp"],
        _ => &[],
    };
    open_apps()
        .into_iter()
        .find(|app| {
            let image = app.image.rsplit(['\\', '/']).next().unwrap_or_default().to_lowercase();
            let stem = image.trim_end_matches(".exe");
            stem == name || programs.contains(&stem) || app.title.to_lowercase() == name
        })
        .map(|app| app.window)
}

/// A message that is plainly for an app goes to computer control by itself,
/// opening the app first if need be. The approvals are the same as for the
/// button. False when it is not such a message.
fn acted(hwnd: HWND, text: &str, from_prompt: bool) -> bool {
    let Some(act) = launcher::acts_in(text) else {
        return false;
    };
    let mut ready = false;
    with_app(|app| {
        ready = !app.chat.is_busy() && !app.capturing && !app.paused && app.host.api_key().is_some();
    });
    if !ready || CHAIN.lock().is_ok_and(|c| c.is_some()) {
        return false;
    }
    let name = match act {
        launcher::Act::In(name) => name,
        launcher::Act::Here => {
            // What the prompt was opened over, or the app in the request.
            let mut previous = 0;
            with_app(|app| previous = app.previous);
            let target = find_computer_target(text)
                .ok()
                .or_else(|| (from_prompt && open_apps().iter().any(|a| a.window == previous)).then_some(previous));
            let target = target.map(|w| w.to_string()).unwrap_or_default();
            ask_computer(hwnd, text, &target, from_prompt);
            return true;
        }
    };
    if let Some(window) = window_of(&name) {
        ask_computer(hwnd, text, &window.to_string(), from_prompt);
        return true;
    }
    let apps = start_apps();
    let names: Vec<String> = apps.iter().map(|a| a.0.clone()).collect();
    let wanted: &[&str] = match name.as_str() {
        "browser" => &["microsoft edge", "google chrome"],
        _ => &[],
    };
    let found = wanted
        .iter()
        .copied()
        .chain([name.as_str()])
        .find_map(|n| match launcher::matches(n, &names)[..] {
            [one] => Some(one),
            _ => None,
        });
    let Some(one) = found else { return false };
    let lower = text.to_lowercase();
    let blank = name == "word"
        && ["write", "create", "draft", "compose"]
            .iter()
            .any(|v| lower.contains(v));
    open_then(hwnd, text, one, text.to_string(), blank, from_prompt);
    true
}

/// Opens a link the user clicked in a reply, in their own browser.
fn open_link(url: &str) {
    if !launcher::web_link(url) {
        return;
    }
    let url = HSTRING::from(url);
    // SAFETY: the strings live for the call; only an https address gets here.
    unsafe {
        ShellExecuteW(None, w!("open"), &url, None, None, SW_SHOWNORMAL);
    }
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
    if matches!(kind, "send" | "computer" | "inspect") && background_task(hwnd, text, from_prompt) {
        return;
    }
    if matches!(kind, "send" | "computer") && chained(hwnd, text, from_prompt) {
        return;
    }
    if matches!(kind, "send" | "computer") && launched(hwnd, text, from_prompt) {
        return;
    }
    if kind == "send" && acted(hwnd, text, from_prompt) {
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
        "openLink" => open_link(request["url"].as_str().unwrap_or_default()),
        "openMain" => {
            // Keep the answer: hide the prompt without stopping the reply.
            with_app(|app| app.from_prompt = false);
            with_ui(|ui| {
                // SAFETY: our own window.
                let _ = unsafe { ShowWindow(ui.prompt.hwnd, SW_HIDE) };
            });
            open_main();
        }
        "voice" => match request["action"].as_str().unwrap_or_default() {
            "talk" => voice_host::send(VoiceEvent::Talk),
            "end" => voice_host::send(VoiceEvent::End),
            "hush" => voice_host::send(VoiceEvent::Hush),
            _ => {}
        },
        "voiceDevices" if !from_prompt => with_app(|app| {
            emit(
                app,
                &serde_json::json!({
                    "type":"voiceDevices",
                    "microphones":crate::win::audio::devices(),
                    "voices":crate::win::tts::voices(),
                }),
            );
        }),
        "task" if !from_prompt => task_request(&request),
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
            emit(app, &voice_status(app));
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
            // Outside the borrow: recording the interruption calls back here.
            let mut tasks = None;
            with_app(|app| tasks = app.tasks.take());
            if let Some(tasks) = tasks {
                tasks.shutdown();
                provider::cancel_task();
            }
            provider::cancel();
            // Outside the borrow: this waits for the microphone to close.
            let mut voice = None;
            with_app(|app| voice = app.voice.take());
            drop(voice);
            // SAFETY: registered for this window at start.
            let _ = unsafe { WTSUnRegisterSessionNotification(h) };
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
        WM_VOICE => voice_submit(h),
        WM_TASKS => tasks_changed(h),
        WM_TASK_SCREEN => answer_screen_check(h),
        WM_TASK_CONTROL => start_task_control(h),
        WM_TASK_CONTROL_STOP => {
            with_app(|app| {
                if app.task_control.is_some() {
                    let actions = app.chat.handle(r#"{"type":"stop"}"#, &mut app.host);
                    perform(app, h, actions);
                }
            });
            refresh_orb();
        }
        WM_TIMER if w.0 == TASK_TIMER => {
            let mut over = false;
            refresh_orb();
            with_app(|app| over = app.task_control.is_none());
            if over {
                // SAFETY: our own timer.
                let _ = unsafe { KillTimer(Some(h), TASK_TIMER) };
            }
        }
        WM_SESSION_CHANGE if !is_prompt && (w.0 == SESSION_LOCK || w.0 == SESSION_UNLOCK) => {
            // A locked computer is not listened to.
            with_app(|app| {
                app.locked = w.0 == SESSION_LOCK;
                pause_voice(app);
            });
        }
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
            floating::ORB_TALK => orb_talk(h),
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
                let kind = serde_json::from_str::<serde_json::Value>(&message)
                    .ok()
                    .and_then(|m| m["type"].as_str().map(String::from))
                    .unwrap_or_default();
                if ["send", "inspect", "computer", "stop", "new", "open", "delete", "cancel"].contains(&kind.as_str()) {
                    with_app(|app| app.voice_reply = None);
                    voice_host::send(VoiceEvent::Typed);
                }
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

/// The Task Manager, with its worker running.
fn open_tasks(hwnd: HWND) -> Option<Arc<tasks::Manager>> {
    let window = hwnd.0 as usize;
    let changed = move || {
        // SAFETY: posting to a closed window only fails.
        let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_TASKS, WPARAM(0), LPARAM(0)) };
    };
    let opened = local_dir()
        .ok_or_else(|| "no settings folder".to_string())
        .and_then(|d| tasks::store::Store::open(d.join("tasks.sqlite3")).map_err(|e| e.to_string()))
        .and_then(|store| tasks::Manager::new(store, changed))
        .map(Arc::new)
        .and_then(|manager| manager.start(TaskTools).map(|()| manager).map_err(|e| e.to_string()));
    opened.inspect_err(|e| log(&format!("tasks could not start: {e}"))).ok()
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

        provider::warm();
        MAIN_WINDOW.store(hwnd.0 as usize, Ordering::SeqCst);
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
                voice: None,
                voice_state: VoiceState::Off,
                microphone: false,
                voice_reply: None,
                locked: false,
                tasks: open_tasks(hwnd),
                task_control: None,
                task_posts: Vec::new(),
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
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        let window = hwnd.0 as usize;
        with_app(|app| {
            let tx = app.tx.clone();
            let started = voice_host::start(app.settings.voice.clone(), load_model, move |notice| {
                if tx.send(Reply::Voice(notice)).is_ok() {
                    // SAFETY: posting to a closed window only fails.
                    let _ = PostMessageW(Some(HWND(window as *mut _)), WM_PROVIDER, WPARAM(0), LPARAM(0));
                }
            });
            match started {
                Ok(engine) => app.voice = Some(engine),
                Err(e) => log(&format!("voice could not start: {e}")),
            }
        });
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
