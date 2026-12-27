//! The Windows side of background tasks: the same Gemini provider and key as
//! the chat, the Start menu for apps, and new files in Documents\Primus.
use crate::provider::{self, ChatMessage, Event};
use crate::{shell, tasks};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Longest one model call may take.
const TIMEOUT: Duration = Duration::from_secs(180);

pub struct TaskTools;

impl tasks::Tools for TaskTools {
    fn ask(&self, prompt: &str, search: bool, stop: &Arc<AtomicBool>) -> Result<String, String> {
        let key = shell::api_key().ok_or("Add your Gemini API key in Settings, then retry the task.")?;
        let messages = [ChatMessage {
            role: "user".into(),
            content: prompt.into(),
        }];
        // Stops the request when the task is cancelled or takes too long.
        let done = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let watcher = {
            let (done, timed_out, stop) = (done.clone(), timed_out.clone(), stop.clone());
            thread::spawn(move || {
                let started = Instant::now();
                while !done.load(Ordering::SeqCst) {
                    if started.elapsed() > TIMEOUT {
                        timed_out.store(true, Ordering::SeqCst);
                    }
                    // Repeated: the helper may not have started yet.
                    if stop.load(Ordering::SeqCst) || timed_out.load(Ordering::SeqCst) {
                        provider::cancel_task();
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            })
        };
        let (mut text, mut failed, mut complete) = (String::new(), None, false);
        let search = search && shell::web_search();
        let sent =
            if stop.load(Ordering::SeqCst) {
                Err("Cancelled.".into())
            } else {
                provider::GeminiProvider.stream_task(&shell::load_model(), &key, &messages, search, &mut |event| {
                    match event {
                        Event::Delta(d) => text.push_str(&d),
                        Event::Complete => complete = true,
                        Event::Error(e) => failed = Some(e),
                    }
                })
            };
        done.store(true, Ordering::SeqCst);
        let _ = watcher.join();
        if timed_out.load(Ordering::SeqCst) {
            return Err("Gemini took too long to answer.".into());
        }
        sent?;
        match failed {
            Some(e) => Err(e),
            None if !complete => Err("Gemini ended before completing its reply.".into()),
            None => Ok(text),
        }
    }

    fn open_app(&self, name: &str) -> Result<String, String> {
        shell::open_app_for_task(name)
    }

    fn save(&self, name: &str, content: &str) -> Result<String, String> {
        let home = std::env::var_os("USERPROFILE").ok_or("Could not find your Documents folder.")?;
        let dir = PathBuf::from(home).join("Documents").join("Primus");
        let path = tasks::save_new(&dir, name, content).map_err(|e| format!("Could not save {name}: {e}"))?;
        Ok(format!("Saved to {}.", path.display()))
    }
}
