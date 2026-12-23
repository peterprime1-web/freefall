//! Primus chat window: a Win32 frame hosting one WebView2 view of the bundled
//! page (`assets/chat.html`). The page only draws and sends JSON requests;
//! `crate::chat` decides, and the Gemini provider bridge generates.
use crate::chat::{Action, Chat, Host, valid_model};
use crate::conversation::Store;
use crate::provider::ImageInput;
use crate::provider::{self, ChatMessage, ChatProvider, Event};
use freefall_client_core::backend::Capture;
use freefall_client_core::privacy::CapturePlan;
use std::{
    cell::RefCell,
    fs,
    path::PathBuf,
    result::Result,
    sync::mpsc::{self, Receiver, Sender},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    Win32::{
        Foundation::{E_POINTER, HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree},
            LibraryLoader::GetModuleHandleW,
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

const PAGE: &str = include_str!("../assets/chat.html");
const WM_PROVIDER: u32 = WM_APP + 1;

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
    controller: ICoreWebView2Controller,
    view: ICoreWebView2,
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
    capture_epoch: Arc<AtomicU64>,
}

// Everything runs on the UI thread; provider threads only use the channel.
thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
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
        let path = settings_path().ok_or("Could not find the user settings folder.")?;
        path.parent()
            .ok_or("Invalid settings path.")
            .and_then(|d| fs::create_dir_all(d).map_err(|_| "Could not create the settings folder."))
            .and_then(|_| fs::write(&path, format!("model={model}\n")).map_err(|_| "Could not save the model."))
            .map_err(Into::into)
    }
}

fn settings_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("Primus").join("settings.ini"))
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
    settings_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|v| v.lines().find_map(|l| l.strip_prefix("model=").map(str::to_owned)))
        .filter(|v| valid_model(v))
        .unwrap_or_else(|| "gemini-2.5-flash".into())
}

fn perform(app: &mut App, hwnd: HWND, actions: Vec<Action>) {
    for action in actions {
        match action {
            Action::Emit(value) => {
                let json = HSTRING::from(value.to_string());
                // SAFETY: the view lives on this thread; json outlives the call.
                let _ = unsafe { app.view.PostWebMessageAsJson(&json) };
            }
            Action::Cancel => {
                provider::cancel();
                app.capture_epoch.fetch_add(1, Ordering::SeqCst);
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

extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_DESTROY => {
            provider::cancel();
            with_app(|app| {
                app.capture_epoch.fetch_add(1, Ordering::SeqCst);
            });
            unsafe { PostQuitMessage(0) };
        }
        WM_SIZE => with_app(|app| resize(h, &app.controller)),
        WM_SETFOCUS => with_app(|app| {
            let _ = unsafe { app.controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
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
        WM_PROVIDER => with_app(|app| {
            while let Ok(reply) = app.rx.try_recv() {
                let actions = match reply {
                    Reply::Delta(g, text) => app.chat.delta(g, &text),
                    Reply::Finished(g, error) => app.chat.finished(g, error, &app.host),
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
                        match result {
                            Ok(image) => {
                                generate_request(
                                    app.tx.clone(),
                                    h,
                                    generation,
                                    model,
                                    key,
                                    turns,
                                    Some(image),
                                    Some((app.capture_epoch.clone(), token)),
                                );
                                continue;
                            }
                            Err(error) => app.chat.finished(
                                generation,
                                Some(format!("Screen capture failed: {error}")),
                                &app.host,
                            ),
                        }
                    }
                };
                perform(app, h, actions);
            }
        }),
        _ => return unsafe { DefWindowProcW(h, m, w, l) },
    }
    LRESULT(0)
}

fn create_webview(hwnd: HWND) -> webview2_com::Result<(ICoreWebView2Controller, ICoreWebView2)> {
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
    Ok((controller, view))
}

fn listen(hwnd: HWND, view: &ICoreWebView2) -> windows::core::Result<()> {
    let window = hwnd.0 as usize;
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
                if message.contains("\"ready\"") {
                    log("page script is running");
                }
                let is_inspection=serde_json::from_str::<serde_json::Value>(&message).ok().is_some_and(|v|v["type"]=="inspect");
                with_app(|app| {
                    if is_inspection {
                        // This native confirmation is the permission boundary. No capture worker
                        // exists until the user approves this exact transmission.
                        let approved=MessageBoxW(Some(HWND(window as *mut _)),w!("Primus will capture the full primary display and send that screenshot to Gemini for this answer. The image is not saved. Continue?"),w!("Approve screen inspection"),MB_YESNO|MB_ICONWARNING)==IDYES;
                        if !approved {
                            let denied=HSTRING::from(serde_json::json!({"type":"permissionDenied"}).to_string());
                            let _=app.view.PostWebMessageAsJson(&denied);
                            return;
                        }
                    }
                    let actions = app.chat.handle(&message, &mut app.host);
                    perform(app, HWND(window as *mut _), actions);
                });
                Ok(())
            })),
            &mut token,
        )
    }
}

fn start() -> Result<(), String> {
    let fail = |e: windows::core::Error| e.to_string();
    let store = local_dir().and_then(|d| Store::open(d.join("conversations.sqlite3")).ok());
    // SAFETY: standard window setup on the UI thread.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().map_err(fail)?;
        let instance = GetModuleHandleW(None).map_err(fail)?;
        let class = w!("PrimusWebShell");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(fail)?,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Primus"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1120,
            760,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(fail)?;
        let (controller, view) = create_webview(hwnd).map_err(|e| {
            format!("Could not start the Microsoft Edge WebView2 Runtime. Install it and try again.\n\n{e:?}")
        })?;
        listen(hwnd, &view).map_err(fail)?;
        resize(hwnd, &controller);
        let mut bounds = RECT::default();
        let _ = GetClientRect(hwnd, &mut bounds);
        log(&format!("webview created, window {}x{}", bounds.right, bounds.bottom));
        let (tx, rx) = mpsc::channel();
        APP.with(|cell| {
            *cell.borrow_mut() = Some(App {
                chat: Chat::new(store, load_model()),
                host: Windows,
                controller: controller.clone(),
                view: view.clone(),
                tx,
                rx,
                capture_epoch: Arc::new(AtomicU64::new(0)),
            })
        });
        view.NavigateToString(&HSTRING::from(PAGE)).map_err(fail)?;
        let _ = ShowWindow(hwnd, SW_SHOW);
        // The view was created while the window was hidden, and may stay
        // undrawn until its visibility and bounds are set again.
        let _ = controller.SetIsVisible(false);
        let _ = controller.SetIsVisible(true);
        resize(hwnd, &controller);
        let _ = controller.NotifyParentWindowPositionChanged();
        log("window shown, view redrawn");
        let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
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
