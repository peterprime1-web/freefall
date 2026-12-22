//! Native Win32 Primus chat shell backed by the Gemini provider bridge.
use crate::conversation::{Conversation, Store};
use crate::provider::{self, ChatMessage, ChatProvider, Event};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Mutex, OnceLock,
        mpsc::{self, Receiver, Sender},
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
            FF_DONTCARE, FW_NORMAL, HBRUSH, HDC, HFONT, OUT_DEFAULT_PRECIS, SetBkColor, SetTextColor,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{EM_SCROLLCARET, EM_SETSEL},
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const NEW: i32 = 1;
const SETTINGS: i32 = 2;
const HISTORY: i32 = 3;
const INPUT: i32 = 4;
const SEND: i32 = 5;
const STOP: i32 = 6;
const MODEL: i32 = 7;
const KEY: i32 = 8;
const SAVE: i32 = 9;
const CANCEL: i32 = 10;
const CLEAR: i32 = 11;
const SEARCH: i32 = 12;
const LIST: i32 = 13;
const RENAME: i32 = 14;
const DELETE: i32 = 15;
const RENAME_TEXT: i32 = 16;
const WA: u32 = WM_APP + 1;
static TX: OnceLock<Sender<UiEvent>> = OnceLock::new();
static RX: OnceLock<Mutex<Receiver<UiEvent>>> = OnceLock::new();
static UI: OnceLock<Mutex<State>> = OnceLock::new();
enum UiEvent {
    Delta(u64, String),
    Done(u64),
    Failed(u64, String),
}
struct State {
    hwnd: HWND,
    title: HWND,
    subtitle: HWND,
    new: HWND,
    settings: HWND,
    history: HWND,
    input: HWND,
    status: HWND,
    send: HWND,
    stop: HWND,
    model_label: HWND,
    key_label: HWND,
    model: HWND,
    key: HWND,
    save: HWND,
    cancel: HWND,
    clear: HWND,
    search: HWND,
    conversations: HWND,
    rename: HWND,
    delete: HWND,
    rename_text: HWND,
    rows: Vec<Conversation>,
    settings_open: bool,
    busy: bool,
    generation: u64,
    messages: Vec<ChatMessage>,
    transcript: String,
    model_value: String,
    store: Option<Store>,
    active: Option<String>,
    font: HFONT,
    canvas_brush: HBRUSH,
    surface_brush: HBRUSH,
}
unsafe impl Send for State {}
impl Default for State {
    fn default() -> Self {
        Self {
            hwnd: HWND::default(),
            title: HWND::default(),
            subtitle: HWND::default(),
            new: HWND::default(),
            settings: HWND::default(),
            history: HWND::default(),
            input: HWND::default(),
            status: HWND::default(),
            send: HWND::default(),
            stop: HWND::default(),
            model_label: HWND::default(),
            key_label: HWND::default(),
            model: HWND::default(),
            key: HWND::default(),
            save: HWND::default(),
            cancel: HWND::default(),
            clear: HWND::default(),
            search: HWND::default(),
            conversations: HWND::default(),
            rename: HWND::default(),
            delete: HWND::default(),
            rename_text: HWND::default(),
            rows: vec![],
            settings_open: false,
            busy: false,
            generation: 0,
            messages: vec![],
            transcript: String::new(),
            model_value: load_model(),
            store: None,
            active: None,
            font: HFONT::default(),
            canvas_brush: HBRUSH::default(),
            surface_brush: HBRUSH::default(),
        }
    }
}
extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    if m == WM_SIZE {
        layout(h);
        return LRESULT(0);
    }
    if m == WM_CTLCOLORSTATIC || m == WM_CTLCOLOREDIT || m == WM_CTLCOLORLISTBOX {
        if let Some(ui) = UI.get() {
            if let Ok(s) = ui.lock() {
                let dc = HDC(w.0 as *mut _);
                let surface = m != WM_CTLCOLORSTATIC;
                unsafe {
                    let _ = SetTextColor(dc, COLORREF(0x002B2320));
                    let _ = SetBkColor(
                        dc,
                        if surface {
                            COLORREF(0x00FFFFFF)
                        } else {
                            COLORREF(0x00F7F5F5)
                        },
                    );
                }
                return LRESULT(if surface {
                    s.surface_brush.0 as isize
                } else {
                    s.canvas_brush.0 as isize
                });
            }
        }
    }
    if m == WA {
        drain();
        return LRESULT(0);
    }
    if m == WM_COMMAND {
        match w.0 as i32 {
            NEW => new_chat(),
            SETTINGS => settings(),
            SEND => send(),
            STOP => stop(),
            SAVE => save(),
            CANCEL => settings(),
            CLEAR => clear_key(),
            RENAME => rename_chat(),
            DELETE => delete_chat(),
            _ if (w.0 as i32) == LIST && ((w.0 >> 16) & 0xffff) == LBN_SELCHANGE as usize => open_selected(),
            _ if (w.0 as i32) == SEARCH && ((w.0 >> 16) & 0xffff) == EN_CHANGE as usize => refresh_conversations(),
            _ => {}
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(h, m, w, l) }
}
fn control(p: HWND, class: PCWSTR, text: PCWSTR, style: u32, id: i32) -> windows::core::Result<HWND> {
    let ex = if [HISTORY, INPUT, MODEL, KEY, SEARCH, LIST, RENAME_TEXT].contains(&id) {
        WS_EX_CLIENTEDGE
    } else {
        WINDOW_EX_STYLE(0)
    };
    unsafe {
        CreateWindowExW(
            ex,
            class,
            text,
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
            0,
            0,
            10,
            10,
            Some(p),
            Some(HMENU(id as isize as *mut _)),
            None,
            None,
        )
    }
}
fn label(p: HWND, t: PCWSTR) -> windows::core::Result<HWND> {
    control(p, w!("STATIC"), t, 0, 0)
}
fn text(h: HWND, s: &str) {
    let v = s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let _ = unsafe { SetWindowTextW(h, PCWSTR(v.as_ptr())) };
}
fn read(h: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(h).max(0) as usize;
        let mut v = vec![0; n + 1];
        let c = GetWindowTextW(h, &mut v);
        String::from_utf16_lossy(&v[..c.max(0) as usize])
    }
}
fn layout(h: HWND) {
    let Some(u) = UI.get() else { return };
    let Ok(s) = u.lock() else { return };
    let mut r = RECT::default();
    if unsafe { GetClientRect(h, &mut r) }.is_err() {
        return;
    }
    let (w, ht) = (r.right, r.bottom);
    let m = 30;
    let sidebar = 270;
    unsafe {
        let _ = MoveWindow(s.title, m, 20, 220, 34, true);
        let _ = MoveWindow(s.subtitle, m + 220, 24, 460, 28, true);
        let _ = MoveWindow(s.new, w - m - 232, 20, 112, 36, true);
        let _ = MoveWindow(s.settings, w - m - 110, 20, 110, 36, true);
        let _ = MoveWindow(s.status, m + sidebar + 28, 72, w - 2 * m - sidebar - 28, 25, true);
        if s.settings_open {
            for x in [
                s.history,
                s.input,
                s.send,
                s.stop,
                s.search,
                s.conversations,
                s.rename,
                s.delete,
                s.rename_text,
            ] {
                let _ = ShowWindow(x, SW_HIDE);
            }
            for x in [s.model_label, s.key_label, s.model, s.key, s.save, s.cancel, s.clear] {
                let _ = ShowWindow(x, SW_SHOW);
            }
            let _ = MoveWindow(s.model_label, m, 112, 180, 20, true);
            let _ = MoveWindow(s.model, m, 133, w - 2 * m, 30, true);
            let _ = MoveWindow(s.key_label, m, 172, 180, 20, true);
            let _ = MoveWindow(s.key, m, 193, w - 2 * m, 30, true);
            let _ = MoveWindow(s.save, w - m - 320, 245, 110, 32, true);
            let _ = MoveWindow(s.clear, w - m - 200, 245, 95, 32, true);
            let _ = MoveWindow(s.cancel, w - m - 95, 245, 95, 32, true);
        } else {
            for x in [
                s.history,
                s.input,
                s.send,
                s.stop,
                s.search,
                s.conversations,
                s.rename,
                s.delete,
                s.rename_text,
            ] {
                let _ = ShowWindow(x, SW_SHOW);
            }
            for x in [s.model_label, s.key_label, s.model, s.key, s.save, s.cancel, s.clear] {
                let _ = ShowWindow(x, SW_HIDE);
            }
            let _ = MoveWindow(s.search, m, 126, sidebar, 38, true);
            let _ = MoveWindow(s.conversations, m, 178, sidebar, (ht - 365).max(120), true);
            let _ = MoveWindow(s.rename, m, ht - 170, 126, 34, true);
            let _ = MoveWindow(s.delete, m + 136, ht - 170, 134, 34, true);
            let _ = MoveWindow(s.rename_text, m, ht - 126, sidebar, 36, true);
            let _ = MoveWindow(
                s.history,
                m + sidebar + 28,
                108,
                w - 2 * m - sidebar - 28,
                (ht - 220).max(120),
                true,
            );
            let _ = MoveWindow(s.input, m + sidebar + 28, ht - 76, w - 2 * m - sidebar - 196, 48, true);
            let _ = MoveWindow(s.send, w - m - 152, ht - 76, 96, 48, true);
            let _ = MoveWindow(s.stop, w - m - 48, ht - 76, 48, 48, true);
        }
    }
}
fn append(s: &mut State, t: &str) {
    if !s.transcript.is_empty() {
        s.transcript.push_str("\r\n\r\n")
    }
    s.transcript.push_str(t);
    text(s.history, &s.transcript);
    unsafe {
        SendMessageW(s.history, EM_SETSEL, Some(WPARAM(usize::MAX)), Some(LPARAM(-1)));
        SendMessageW(s.history, EM_SCROLLCARET, Some(WPARAM(0)), Some(LPARAM(0)));
    }
}
fn busy(s: &mut State, b: bool) {
    s.busy = b;
    unsafe {
        let _ = EnableWindow(s.input, !b);
        let _ = EnableWindow(s.send, !b);
        let _ = EnableWindow(s.stop, b);
    }
}
fn focus_input(s: &State) {
    let _ = unsafe { SetFocus(Some(s.input)) };
}
fn send() {
    let Some(u) = UI.get() else { return };
    let Ok(mut s) = u.lock() else { return };
    if s.busy || s.settings_open {
        return;
    }
    let prompt = read(s.input).trim().to_string();
    if prompt.is_empty() {
        text(s.status, "Enter a message first.");
        return;
    }
    if s.active.is_none() {
        if let Some(store) = &s.store {
            if let Ok(c) = store.create() {
                s.active = Some(c.id);
            }
        }
    }
    if let (Some(store), Some(id)) = (&s.store, &s.active) {
        if store.save_message(id, "user", &prompt).is_err() {
            text(s.status, "Could not save message to local history; send cancelled.");
            return;
        }
    }
    s.messages.push(ChatMessage {
        role: "user".into(),
        content: prompt.clone(),
    });
    refresh_conversations_locked(&mut s);
    let Ok(Some(key)) = crate::credential::read() else {
        text(s.status, "Gemini API key is missing. Open Settings to add it.");
        return;
    };
    let model = s.model_value.clone();
    if !valid_model(&model) {
        text(
            s.status,
            "Invalid model name. Use letters, numbers, dot, underscore or hyphen.",
        );
        return;
    }
    append(&mut s, &format!("You:\r\n{prompt}"));
    s.transcript.push_str("\r\n\r\nGemini (streaming):\r\n");
    text(s.history, &s.transcript);
    text(s.input, "");
    text(s.status, "Connecting to Gemini…");
    busy(&mut s, true);
    let generation = s.generation;
    let hwnd = s.hwnd.0 as usize;
    let messages = s.messages.clone();
    drop(s);
    let launched = thread::Builder::new().name("primus-gemini".into()).spawn(move || {
        let mut outcome = None;
        let gemini = provider::GeminiProvider;
        let result = gemini.stream(&model, &key, &messages, &mut |e| {
            match e {
                Event::Delta(d) => {
                    if let Some(tx) = TX.get() {
                        let _ = tx.send(UiEvent::Delta(generation, d));
                    }
                }
                Event::Complete => outcome = Some(Ok(())),
                Event::Error(e) => outcome = Some(Err(e)),
            }
            let _ = unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WA, WPARAM(0), LPARAM(0)) };
        });
        let event = match result {
            Err(e) => UiEvent::Failed(generation, e),
            Ok(_) => match outcome {
                Some(Ok(())) => UiEvent::Done(generation),
                Some(Err(e)) => UiEvent::Failed(generation, e),
                None => UiEvent::Failed(generation, "Gemini connection ended before completion.".into()),
            },
        };
        if let Some(tx) = TX.get() {
            let _ = tx.send(event);
        }
        let _ = unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WA, WPARAM(0), LPARAM(0)) };
    });
    if launched.is_err() {
        if let Some(ui) = UI.get() {
            if let Ok(mut s) = ui.lock() {
                busy(&mut s, false);
                text(s.status, "Could not start the Gemini worker thread.");
            }
        }
    }
}
fn drain() {
    let (Some(rx), Some(ui)) = (RX.get(), UI.get()) else {
        return;
    };
    let Ok(rx) = rx.lock() else { return };
    let Ok(mut s) = ui.lock() else { return };
    while let Ok(e) = rx.try_recv() {
        match e {
            UiEvent::Delta(g, d) if g == s.generation => {
                s.transcript.push_str(&d);
                text(s.history, &s.transcript)
            }
            UiEvent::Done(g) if g == s.generation => {
                if let Some(start) = s.transcript.rfind("Gemini (streaming):\r\n") {
                    s.transcript
                        .replace_range(start..start + "Gemini (streaming):".len(), "Gemini (complete):")
                }
                let answer = s
                    .transcript
                    .rsplit("Gemini (complete):\r\n")
                    .next()
                    .unwrap_or("")
                    .to_string();
                s.messages.push(ChatMessage {
                    role: "assistant".into(),
                    content: answer,
                });
                if let (Some(store), Some(id)) = (&s.store, &s.active) {
                    let answer = s.messages.last().unwrap().content.clone();
                    let _ = store.save_message(id, "assistant", &answer);
                }
                text(s.history, &s.transcript);
                text(s.status, "Gemini response complete.");
                busy(&mut s, false);
                focus_input(&s);
            }
            UiEvent::Failed(g, e) if g == s.generation => {
                if let Some(start) = s.transcript.rfind("Gemini (streaming):") {
                    s.transcript
                        .replace_range(start..start + "Gemini (streaming):".len(), "Gemini (failed):")
                }
                text(s.history, &s.transcript);
                text(s.status, &format!("Gemini error: {e}"));
                busy(&mut s, false);
                focus_input(&s);
            }
            _ => {}
        }
    }
}
fn stop() {
    provider::cancel();
    if let Some(u) = UI.get() {
        if let Ok(mut s) = u.lock() {
            if s.busy {
                s.generation = s.generation.wrapping_add(1);
                if let Some(start) = s.transcript.rfind("Gemini (streaming):") {
                    s.transcript
                        .replace_range(start..start + "Gemini (streaming):".len(), "Gemini (stopped):");
                    text(s.history, &s.transcript);
                }
                text(s.status, "Generation stopped.");
                busy(&mut s, false);
                focus_input(&s);
            }
        }
    }
}
fn new_chat() {
    provider::cancel();
    if let Some(u) = UI.get() {
        if let Ok(mut s) = u.lock() {
            s.generation = s.generation.wrapping_add(1);
            s.messages.clear();
            s.active = s.store.as_ref().and_then(|db| db.create().ok()).map(|c| c.id);
            s.transcript.clear();
            refresh_conversations_locked(&mut s);
            text(s.history, "New conversation. Responses are generated by Gemini.");
            text(s.status, "New chat ready. Gemini configured when an API key is saved.");
            text(s.input, "");
            busy(&mut s, false);
            let _ = unsafe { SetFocus(Some(s.input)) };
        }
    }
}
fn refresh_conversations_locked(s: &mut State) {
    let Some(db) = &s.store else { return };
    let found = if s.search.0.is_null() {
        db.list()
    } else {
        db.search(&read(s.search))
    };
    let Ok(rows) = found else {
        text(s.status, "Could not read conversation history.");
        return;
    };
    s.rows = rows;
    unsafe {
        SendMessageW(s.conversations, LB_RESETCONTENT, Some(WPARAM(0)), Some(LPARAM(0)));
    }
    for c in &s.rows {
        let label = format!(
            "{}{}",
            if s.active.as_deref() == Some(&c.id) {
                "● "
            } else {
                "  "
            },
            c.title
        );
        let wide: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
        unsafe {
            SendMessageW(
                s.conversations,
                LB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(wide.as_ptr() as isize)),
            );
        }
    }
}
fn refresh_conversations() {
    if let Some(u) = UI.get() {
        if let Ok(mut s) = u.lock() {
            refresh_conversations_locked(&mut s)
        }
    }
}
fn open_selected() {
    let Some(u) = UI.get() else { return };
    let Ok(mut s) = u.lock() else { return };
    let index = unsafe { SendMessageW(s.conversations, LB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize };
    let Some(c) = s.rows.get(index).cloned() else { return };
    if s.busy {
        return;
    }
    if let Some(db) = &s.store {
        if let Ok(history) = db.messages(&c.id) {
            s.active = Some(c.id);
            s.messages = history
                .iter()
                .map(|m| ChatMessage {
                    role: m.role.clone(),
                    content: m.content.clone(),
                })
                .collect();
            s.transcript = history
                .iter()
                .map(|m| format!("{}:\r\n{}", if m.role == "user" { "You" } else { "Gemini" }, m.content))
                .collect::<Vec<_>>()
                .join("\r\n\r\n");
            text(s.history, &s.transcript);
            text(s.subtitle, &c.title);
            text(s.rename_text, &c.title);
            text(s.status, "Conversation opened.");
            refresh_conversations_locked(&mut s)
        }
    }
}
fn rename_chat() {
    let Some(u) = UI.get() else { return };
    let Ok(mut s) = u.lock() else { return };
    let Some(id) = s.active.clone() else { return };
    let title = read(s.rename_text).trim().to_string();
    if title.is_empty() {
        text(s.status, "Enter a conversation title first.");
        return;
    }
    if let Some(db) = &s.store {
        if db.rename(&id, &title).is_ok() {
            text(s.status, "Conversation renamed.");
            refresh_conversations_locked(&mut s)
        }
    }
}
fn delete_chat() {
    let Some(u) = UI.get() else { return };
    let Ok(mut s) = u.lock() else { return };
    let Some(id) = s.active.clone() else { return };
    let answer = unsafe {
        MessageBoxW(
            Some(s.hwnd),
            w!("Delete this conversation and its messages?"),
            w!("Confirm deletion"),
            MB_YESNO | MB_ICONWARNING,
        )
    };
    if answer != IDYES {
        return;
    }
    if let Some(db) = &s.store {
        if db.delete(&id).is_ok() {
            s.active = None;
            s.messages.clear();
            s.transcript.clear();
            text(s.history, "Select a conversation or start a new chat.");
            text(s.subtitle, "Gemini conversation workspace");
            refresh_conversations_locked(&mut s);
            text(s.status, "Conversation deleted.")
        }
    }
}
fn settings() {
    if let Some(u) = UI.get() {
        if let Ok(mut s) = u.lock() {
            s.settings_open = !s.settings_open;
            if s.settings_open {
                text(s.model, &s.model_value);
                text(s.key, "");
                text(
                    s.status,
                    "Enter a Gemini model. Leave the masked key blank to keep the saved key.",
                );
            } else {
                text(s.key, "");
                text(s.status, "Settings closed.");
            }
            let focus_chat = !s.settings_open;
            let focus_settings = s.settings_open;
            let settings_target = s.model;
            let h = s.hwnd;
            drop(s);
            layout(h);
            if focus_settings {
                let _ = unsafe { SetFocus(Some(settings_target)) };
            } else if focus_chat {
                if let Ok(s) = u.lock() {
                    focus_input(&s);
                }
            }
        }
    }
}
fn path() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("Primus").join("settings.ini"))
}
fn load_model() -> String {
    path()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|v| v.lines().find_map(|l| l.strip_prefix("model=").map(str::to_owned)))
        .filter(|v| valid_model(v))
        .unwrap_or_else(|| "gemini-2.5-flash".into())
}
fn valid_model(m: &str) -> bool {
    !m.is_empty() && m.len() <= 128 && m.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn save() {
    let Some(u) = UI.get() else { return };
    let Ok(mut s) = u.lock() else { return };
    let model = read(s.model).trim().to_string();
    if !valid_model(&model) {
        text(s.status, "Invalid model name.");
        return;
    }
    let key = read(s.key);
    if !key.is_empty() {
        if let Err(_) = crate::credential::write(&key) {
            text(s.status, "Windows Credential Manager could not save the API key.");
            return;
        }
    }
    let Some(p) = path() else {
        text(s.status, "Could not find user settings folder.");
        return;
    };
    let result = p
        .parent()
        .ok_or("Invalid settings path")
        .and_then(|d| fs::create_dir_all(d).map_err(|_| "Could not create settings folder"))
        .and_then(|_| fs::write(&p, format!("model={model}\n")).map_err(|_| "Could not save model"));
    if result.is_err() {
        text(s.status, "Could not save model settings.");
        return;
    }
    s.model_value = model;
    text(s.key, "");
    s.settings_open = false;
    text(
        s.status,
        if crate::credential::read().ok().flatten().is_some() {
            "Gemini configured. Ready to send."
        } else {
            "Model saved. Add an API key in Settings to chat."
        },
    );
    let h = s.hwnd;
    drop(s);
    layout(h)
}
fn clear_key() {
    crate::credential::delete();
    if let Some(u) = UI.get() {
        if let Ok(s) = u.lock() {
            text(s.status, "Gemini API key removed from Windows Credential Manager.")
        }
    }
}
pub fn run() -> windows::core::Result<()> {
    let (tx, rx) = mpsc::channel();
    let _ = TX.set(tx);
    let _ = RX.set(Mutex::new(rx));
    let mut initial = State::default();
    if let Some(root) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        match Store::open(root.join("Primus").join("conversations.sqlite3")) {
            Ok(db) => {
                if let Ok(list) = db.list() {
                    if let Some(c) = list.into_iter().next() {
                        initial.active = Some(c.id.clone());
                        if let Ok(history) = db.messages(&c.id) {
                            initial.messages = history
                                .iter()
                                .map(|m| ChatMessage {
                                    role: m.role.clone(),
                                    content: m.content.clone(),
                                })
                                .collect();
                            initial.transcript = history
                                .iter()
                                .map(|m| {
                                    format!("{}:\r\n{}", if m.role == "user" { "You" } else { "Gemini" }, m.content)
                                })
                                .collect::<Vec<_>>()
                                .join("\r\n\r\n");
                        }
                    }
                }
                initial.store = Some(db);
            }
            Err(e) => eprintln!("Primus local history unavailable: {e}"),
        }
    }
    unsafe {
        initial.canvas_brush = CreateSolidBrush(COLORREF(0x00F7F5F5));
        initial.surface_brush = CreateSolidBrush(COLORREF(0x00FFFFFF));
    }
    let _ = UI.set(Mutex::new(initial));
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("PrimusNativeShell");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: UI.get().unwrap().lock().unwrap().canvas_brush,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Primus"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1120,
            760,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let bs = WS_TABSTOP.0 | BS_PUSHBUTTON as u32;
        let mut s = UI.get().unwrap().lock().unwrap();
        s.hwnd = hwnd;
        s.font = CreateFontW(
            18,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32 | FF_DONTCARE.0 as u32,
            w!("Segoe UI"),
        );
        s.title = label(hwnd, w!("Primus"))?;
        s.subtitle = label(hwnd, w!("Gemini conversation workspace"))?;
        s.new = control(hwnd, w!("BUTTON"), w!("New Chat"), bs, NEW)?;
        s.settings = control(hwnd, w!("BUTTON"), w!("Settings"), bs, SETTINGS)?;
        s.status = label(hwnd, w!("Gemini is not configured. Add an API key in Settings."))?;
        s.search = control(
            hwnd,
            w!("EDIT"),
            w!("Search conversations"),
            WS_TABSTOP.0 | ES_AUTOHSCROLL as u32,
            SEARCH,
        )?;
        s.conversations = control(
            hwnd,
            w!("LISTBOX"),
            w!(""),
            WS_TABSTOP.0 | WS_VSCROLL.0 | LBS_NOTIFY as u32 | LBS_NOINTEGRALHEIGHT as u32,
            LIST,
        )?;
        s.rename = control(hwnd, w!("BUTTON"), w!("Rename"), bs, RENAME)?;
        s.delete = control(hwnd, w!("BUTTON"), w!("Delete"), bs, DELETE)?;
        s.rename_text = control(
            hwnd,
            w!("EDIT"),
            w!("Conversation title"),
            WS_TABSTOP.0 | ES_AUTOHSCROLL as u32,
            RENAME_TEXT,
        )?;
        s.history = control(
            hwnd,
            w!("EDIT"),
            w!("New conversation. Responses are generated by Gemini."),
            WS_VSCROLL.0 | WS_TABSTOP.0 | ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32 | ES_READONLY as u32,
            HISTORY,
        )?;
        if !s.transcript.is_empty() {
            text(s.history, &s.transcript);
        }
        s.input = control(hwnd, w!("EDIT"), w!(""), WS_TABSTOP.0 | ES_AUTOHSCROLL as u32, INPUT)?;
        s.send = control(hwnd, w!("BUTTON"), w!("Send"), bs | BS_DEFPUSHBUTTON as u32, SEND)?;
        s.stop = control(hwnd, w!("BUTTON"), w!("Stop Generation"), bs, STOP)?;
        s.model = control(hwnd, w!("EDIT"), w!(""), WS_TABSTOP.0 | ES_AUTOHSCROLL as u32, MODEL)?;
        s.model_label = label(hwnd, w!("Gemini model name"))?;
        s.key = control(hwnd, w!("EDIT"), w!(""), WS_TABSTOP.0 | ES_PASSWORD as u32, KEY)?;
        s.key_label = label(hwnd, w!("Gemini API key (masked; blank keeps the saved key)"))?;
        s.save = control(hwnd, w!("BUTTON"), w!("Save settings"), bs, SAVE)?;
        s.cancel = control(hwnd, w!("BUTTON"), w!("Cancel"), bs, CANCEL)?;
        s.clear = control(hwnd, w!("BUTTON"), w!("Remove API key"), bs, CLEAR)?;
        for child in [
            s.title,
            s.subtitle,
            s.new,
            s.settings,
            s.history,
            s.input,
            s.status,
            s.send,
            s.stop,
            s.model_label,
            s.key_label,
            s.model,
            s.key,
            s.save,
            s.cancel,
            s.clear,
            s.search,
            s.conversations,
            s.rename,
            s.delete,
            s.rename_text,
        ] {
            let _ = SendMessageW(child, WM_SETFONT, Some(WPARAM(s.font.0 as usize)), Some(LPARAM(1)));
        }
        if s.active.is_none() {
            s.active = s.store.as_ref().and_then(|db| db.create().ok()).map(|c| c.id);
        }
        refresh_conversations_locked(&mut s);
        drop(s);
        layout(hwnd);
        if let Ok(s) = UI.get().unwrap().lock() {
            focus_input(&s);
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let input = UI.get().unwrap().lock().unwrap().input;
            if msg.hwnd == input && msg.message == WM_KEYDOWN && msg.wParam.0 == 13 {
                send();
                continue;
            }
            if IsDialogMessageW(hwnd, &msg).as_bool() {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}
