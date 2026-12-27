//! OS-neutral chat controller behind the Primus window. The page sends JSON
//! requests, the controller answers with JSON events and, when a reply is
//! needed, a generation job for the provider. No Win32 here, so it is tested
//! on any OS.
use crate::conversation::Store;
use serde_json::{Value, json};

/// What the controller needs from the platform: the secret and the settings.
pub trait Host {
    fn api_key(&self) -> Option<String>;
    fn save_key(&mut self, key: &str) -> Result<(), String>;
    fn remove_key(&mut self);
    fn save_model(&mut self, model: &str) -> Result<(), String>;
    /// Whether this message is a request about files in an allowed folder.
    fn wants_files(&self, _text: &str) -> bool {
        false
    }
}

#[derive(Debug, PartialEq)]
pub enum Action {
    /// Send this to the page.
    Emit(Value),
    /// Start a provider request. Its results carry `generation` back.
    Generate {
        generation: u64,
        model: String,
        key: String,
        /// `(role, content)`, oldest first.
        turns: Vec<(String, String)>,
    },
    /// Capture only after the native host has approved the screen prompt.
    InspectScreen {
        generation: u64,
        model: String,
        key: String,
        turns: Vec<(String, String)>,
    },
    /// Inspect the previously foregrounded app, ask Gemini for a typed plan,
    /// then wait for separate native control authorization before acting.
    PlanComputer {
        generation: u64,
        model: String,
        key: String,
        instruction: String,
        target_hwnd: isize,
    },
    /// A request about files in the allowed folders. `turns` answers it as
    /// ordinary chat if it turns out not to be one.
    Files {
        generation: u64,
        model: String,
        key: String,
        instruction: String,
        turns: Vec<(String, String)>,
    },
    /// Stop the running provider request.
    Cancel,
}

pub struct Chat {
    store: Option<Store>,
    active: Option<String>,
    turns: Vec<(String, String)>,
    partial: String,
    busy: bool,
    generation: u64,
    search: String,
    model: String,
}

pub fn valid_model(m: &str) -> bool {
    !m.is_empty() && m.len() <= 128 && m.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn notice(text: impl Into<String>) -> Action {
    Action::Emit(json!({"type":"notice","text":text.into()}))
}

impl Chat {
    /// Opens on the most recently used conversation, if there is one.
    pub fn new(store: Option<Store>, model: String) -> Self {
        let mut chat = Self {
            store,
            active: None,
            turns: vec![],
            partial: String::new(),
            busy: false,
            generation: 0,
            search: String::new(),
            model,
        };
        let latest = chat.store.as_ref().and_then(|s| s.list().ok()?.into_iter().next());
        if let Some(c) = latest {
            chat.open(&c.id);
        }
        chat
    }

    /// Handles one message from the page. Unknown or malformed input is ignored.
    pub fn handle(&mut self, raw: &str, host: &mut dyn Host) -> Vec<Action> {
        let Ok(req) = serde_json::from_str::<Value>(raw) else {
            return vec![];
        };
        let field = |name: &str| req[name].as_str().unwrap_or_default().to_string();
        let mut out = vec![];
        match req["type"].as_str().unwrap_or_default() {
            "ready" => {}
            "send" => return self.send(field("text").trim(), host),
            "inspect" => return self.inspect(field("text").trim(), host),
            "computer" => {
                return self.computer(
                    field("text").trim(),
                    // Empty: Primus finds the app.
                    if field("target").is_empty() {
                        0
                    } else {
                        field("target").parse::<isize>().unwrap_or(-1)
                    },
                    host,
                );
            }
            "inspectDenied" => {
                return vec![notice(
                    "Screen inspection was cancelled. No screenshot was captured or sent.",
                )];
            }
            "stop" => self.stop(&mut out),
            "new" => {
                self.stop(&mut out);
                self.active = None;
                self.turns.clear();
            }
            "open" => {
                self.stop(&mut out);
                self.open(&field("id"));
            }
            "search" => self.search = field("term"),
            "rename" => {
                let title = field("title").trim().to_string();
                if !title.is_empty()
                    && let Some(db) = &self.store
                    && db.rename(&field("id"), &title).is_err()
                {
                    out.push(notice("Could not rename the conversation."));
                }
            }
            "delete" => {
                let id = field("id");
                if self.active.as_deref() == Some(id.as_str()) {
                    self.stop(&mut out);
                }
                match &self.store {
                    Some(db) if db.delete(&id).is_ok() => {
                        if self.active.as_deref() == Some(id.as_str()) {
                            self.active = None;
                            self.turns.clear();
                        }
                    }
                    _ => out.push(notice("Could not delete the conversation.")),
                }
            }
            "settings" => {
                let (model, key) = (field("model").trim().to_string(), field("key").trim().to_string());
                if !valid_model(&model) {
                    return vec![notice(
                        "Invalid model name. Use letters, numbers, dot, underscore or hyphen.",
                    )];
                }
                if !key.is_empty()
                    && let Err(e) = host.save_key(&key)
                {
                    return vec![notice(e)];
                }
                if let Err(e) = host.save_model(&model) {
                    return vec![notice(e)];
                }
                self.model = model;
                out.push(notice("Settings saved."));
            }
            "removeKey" => {
                host.remove_key();
                out.push(notice("API key removed."));
            }
            _ => return vec![],
        }
        out.push(self.state(host));
        out
    }

    /// A request answered on this computer: both sides are kept in history.
    /// Adds a report to the conversation outside any running request.
    pub fn report(&mut self, reply: &str, host: &dyn Host) -> Vec<Action> {
        if let (Some(db), Some(id)) = (&self.store, &self.active) {
            let _ = db.save_message(id, "assistant", reply);
        }
        self.turns.push(("assistant".into(), reply.into()));
        vec![self.state(host)]
    }

    pub fn answered(&mut self, text: &str, reply: &str, host: &dyn Host) -> Vec<Action> {
        if self.active.is_none() {
            self.active = self.store.as_ref().and_then(|db| db.create().ok()).map(|c| c.id);
        }
        for (role, content) in [("user", text), ("assistant", reply)] {
            if let (Some(db), Some(id)) = (&self.store, &self.active) {
                let _ = db.save_message(id, role, content);
            }
            self.turns.push((role.into(), content.into()));
        }
        vec![Action::Emit(json!({"type":"accepted"})), self.state(host)]
    }

    fn send(&mut self, text: &str, host: &mut dyn Host) -> Vec<Action> {
        if self.busy || text.is_empty() {
            return vec![];
        }
        // Checked before saving, so a failed send keeps the text in the box.
        let Some(key) = host.api_key() else {
            return vec![Action::Emit(json!({"type":"needKey"}))];
        };
        if self.active.is_none() {
            self.active = self.store.as_ref().and_then(|db| db.create().ok()).map(|c| c.id);
        }
        if let (Some(db), Some(id)) = (&self.store, &self.active)
            && db.save_message(id, "user", text).is_err()
        {
            return vec![notice("Could not save the message to local history; not sent.")];
        }
        self.turns.push(("user".into(), text.into()));
        self.busy = true;
        self.partial.clear();
        vec![
            Action::Emit(json!({"type":"accepted"})),
            self.state(host),
            if host.wants_files(text) {
                Action::Files {
                    generation: self.generation,
                    model: self.model.clone(),
                    key,
                    instruction: text.into(),
                    turns: self.turns.clone(),
                }
            } else {
                Action::Generate {
                    generation: self.generation,
                    model: self.model.clone(),
                    key,
                    turns: self.turns.clone(),
                }
            },
        ]
    }

    fn inspect(&mut self, text: &str, host: &mut dyn Host) -> Vec<Action> {
        if self.busy {
            return vec![];
        }
        let text = if text.is_empty() { "What's on my screen?" } else { text };
        let Some(key) = host.api_key() else {
            return vec![Action::Emit(json!({"type":"needKey"}))];
        };
        if self.active.is_none() {
            self.active = self.store.as_ref().and_then(|db| db.create().ok()).map(|c| c.id);
        }
        if let (Some(db), Some(id)) = (&self.store, &self.active)
            && db.save_message(id, "user", text).is_err()
        {
            return vec![notice(
                "Could not save the message to local history; screen was not captured.",
            )];
        }
        self.turns.push(("user".into(), text.into()));
        self.busy = true;
        self.partial.clear();
        vec![
            Action::Emit(json!({"type":"accepted"})),
            notice("Screen capture approved. Primus will capture the screen and send it to Gemini for analysis."),
            self.state(host),
            Action::InspectScreen {
                generation: self.generation,
                model: self.model.clone(),
                key,
                turns: self.turns.clone(),
            },
        ]
    }

    fn computer(&mut self, text: &str, target_hwnd: isize, host: &mut dyn Host) -> Vec<Action> {
        if self.busy || text.is_empty() {
            return vec![];
        }
        if target_hwnd < 0 {
            return vec![notice("Choose an open app to control first.")];
        }
        let Some(key) = host.api_key() else {
            return vec![Action::Emit(json!({"type":"needKey"}))];
        };
        if self.active.is_none() {
            self.active = self.store.as_ref().and_then(|db| db.create().ok()).map(|c| c.id);
        }
        if let (Some(db), Some(id)) = (&self.store, &self.active)
            && db.save_message(id, "user", text).is_err()
        {
            return vec![notice(
                "Could not save the computer task to local history; it was not started.",
            )];
        }
        self.turns.push(("user".into(), text.into()));
        self.busy = true;
        self.partial.clear();
        vec![
            Action::Emit(json!({"type":"accepted"})),
            notice(
                "Computer task queued for the selected app. Primus will inspect its accessible controls, then ask before any interaction.",
            ),
            self.state(host),
            Action::PlanComputer {
                generation: self.generation,
                model: self.model.clone(),
                key,
                instruction: text.into(),
                target_hwnd,
            },
        ]
    }

    /// Messages in the open conversation.
    pub fn turn_count(&self) -> usize {
        self.turns.len()
    }

    /// The reply to the request made when there were `mark` messages: what has
    /// arrived while it streams, then the saved answer.
    pub fn reply_after(&self, mark: usize) -> &str {
        match self.turns.last() {
            Some((role, content)) if self.turns.len() > mark && role == "assistant" && !self.busy => content,
            _ => &self.partial,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    /// Part of the current reply has arrived.
    pub fn is_replying(&self) -> bool {
        self.busy && !self.partial.is_empty()
    }

    pub fn delta(&mut self, generation: u64, text: &str) -> Vec<Action> {
        if generation != self.generation || !self.busy {
            return vec![];
        }
        self.partial.push_str(text);
        vec![Action::Emit(json!({"type":"delta","text":text}))]
    }

    /// The provider finished; `error` is set when it failed.
    pub fn finished(&mut self, generation: u64, error: Option<String>, host: &dyn Host) -> Vec<Action> {
        if generation != self.generation || !self.busy {
            return vec![];
        }
        self.busy = false;
        let mut out = vec![];
        match error {
            None => self.keep_partial(),
            Some(e) => {
                self.partial.clear();
                out.push(notice(format!("Gemini error: {e}")));
            }
        }
        out.insert(0, self.state(host));
        out
    }

    fn stop(&mut self, out: &mut Vec<Action>) {
        if self.busy {
            self.busy = false;
            self.generation = self.generation.wrapping_add(1);
            self.keep_partial();
            out.push(Action::Cancel);
        }
    }

    fn keep_partial(&mut self) {
        let answer = std::mem::take(&mut self.partial);
        if answer.is_empty() {
            return;
        }
        if let (Some(db), Some(id)) = (&self.store, &self.active) {
            let _ = db.save_message(id, "assistant", &answer);
        }
        self.turns.push(("assistant".into(), answer));
    }

    fn open(&mut self, id: &str) {
        let Some(db) = &self.store else { return };
        if !db.exists(id).unwrap_or(false) {
            return;
        }
        if let Ok(history) = db.messages(id) {
            self.turns = history.into_iter().map(|m| (m.role, m.content)).collect();
            self.active = Some(id.into());
        }
    }

    fn state(&self, host: &dyn Host) -> Action {
        let found = self.store.as_ref().map(|db| db.search(&self.search));
        let conversations: Vec<Value> = found
            .and_then(Result::ok)
            .unwrap_or_default()
            .into_iter()
            .map(|c| json!({"id":c.id,"title":c.title,"updatedAt":c.updated_at}))
            .collect();
        let messages: Vec<Value> = self
            .turns
            .iter()
            .map(|(role, content)| json!({"role":role,"content":content}))
            .collect();
        Action::Emit(json!({
            "type":"state",
            "conversations":conversations,
            "active":self.active,
            "messages":messages,
            "busy":self.busy,
            "partial":self.partial,
            "model":self.model,
            "hasKey":host.api_key().is_some(),
            "history":self.store.is_some(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake(Option<String>);
    impl Host for Fake {
        fn api_key(&self) -> Option<String> {
            self.0.clone()
        }
        fn save_key(&mut self, key: &str) -> Result<(), String> {
            self.0 = Some(key.into());
            Ok(())
        }
        fn remove_key(&mut self) {
            self.0 = None;
        }
        fn save_model(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }
    fn chat() -> Chat {
        Chat::new(Some(Store::open(":memory:").unwrap()), "gemini-2.5-flash".into())
    }
    fn stored(c: &Chat) -> Vec<String> {
        let db = c.store.as_ref().unwrap();
        db.messages(c.active.as_ref().unwrap())
            .unwrap()
            .into_iter()
            .map(|m| m.content)
            .collect()
    }
    const SEND: &str = r#"{"type":"send","text":" hi "}"#;

    #[test]
    fn send_without_a_key_saves_nothing() {
        let mut c = chat();
        let out = c.handle(SEND, &mut Fake::default());
        assert_eq!(out, vec![Action::Emit(json!({"type":"needKey"}))]);
        assert!(c.store.as_ref().unwrap().list().unwrap().is_empty());
    }

    #[test]
    fn reply_streams_and_is_saved() {
        let (mut c, mut h) = (chat(), Fake(Some("k".into())));
        let out = c.handle(SEND, &mut h);
        assert!(matches!(out.last(), Some(Action::Generate { generation: 0, .. })));
        c.delta(0, "hel");
        c.delta(0, "lo");
        c.finished(0, None, &h);
        assert_eq!(stored(&c), ["hi", "hello"]);
    }

    #[test]
    fn stop_keeps_the_partial_reply_and_ignores_late_events() {
        let (mut c, mut h) = (chat(), Fake(Some("k".into())));
        c.handle(SEND, &mut h);
        c.delta(0, "part");
        let out = c.handle(r#"{"type":"stop"}"#, &mut h);
        assert!(out.contains(&Action::Cancel));
        assert!(c.delta(0, "late").is_empty());
        assert!(c.finished(0, None, &h).is_empty());
        assert_eq!(stored(&c), ["hi", "part"]);
    }

    #[test]
    fn new_chat_adds_no_empty_history_and_bad_input_is_ignored() {
        let (mut c, mut h) = (chat(), Fake::default());
        c.handle(r#"{"type":"new"}"#, &mut h);
        assert!(c.store.as_ref().unwrap().list().unwrap().is_empty());
        assert!(c.handle("not json", &mut h).is_empty());
        assert!(c.handle(r#"{"type":"other"}"#, &mut h).is_empty());
    }

    #[test]
    fn denied_inspection_never_saves_or_generates() {
        let (mut c, mut h) = (chat(), Fake(Some("k".into())));
        let out = c.handle(r#"{"type":"inspectDenied"}"#, &mut h);
        assert!(matches!(&out[0],Action::Emit(v) if v["type"]=="notice"));
        assert!(c.store.as_ref().unwrap().list().unwrap().is_empty());
        assert!(!c.busy);
    }

    #[test]
    fn approved_inspection_is_a_separate_capture_then_inference_action() {
        let (mut c, mut h) = (chat(), Fake(Some("k".into())));
        let out = c.handle(r#"{"type":"inspect","text":"What is on my screen?"}"#, &mut h);
        assert!(
            matches!(out.last(),Some(Action::InspectScreen{generation:0,turns,..}) if turns.last().is_some_and(|t|t.1.contains("screen")))
        );
        assert_eq!(stored(&c), ["What is on my screen?"]);
    }

    #[test]
    fn a_locally_answered_request_needs_no_key_and_is_saved() {
        let (mut c, h) = (chat(), Fake::default());
        let out = c.answered("open notepad", "Opening Notepad.", &h);
        assert!(!out.iter().any(|a| matches!(a, Action::Generate { .. })));
        assert_eq!(stored(&c), ["open notepad", "Opening Notepad."]);
    }

    #[test]
    fn empty_screen_instruction_uses_the_existing_default() {
        let (mut c, mut h) = (chat(), Fake(Some("k".into())));
        let out = c.handle(r#"{"type":"inspect","text":"   "}"#, &mut h);
        assert!(
            matches!(out.last(),Some(Action::InspectScreen{turns,..}) if turns.last().is_some_and(|t|t.1=="What's on my screen?"))
        );
        assert_eq!(stored(&c), ["What's on my screen?"]);
    }

    #[test]
    fn file_requests_go_to_the_file_assistant_only_with_an_allowed_folder() {
        struct Folders(bool);
        impl Host for Folders {
            fn api_key(&self) -> Option<String> {
                Some("k".into())
            }
            fn save_key(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn remove_key(&mut self) {}
            fn save_model(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn wants_files(&self, text: &str) -> bool {
                self.0 && crate::files::plan::file_request(text)
            }
        }
        let send = |folders| {
            let mut chat = Chat::new(None, "m".into());
            chat.handle(r#"{"type":"send","text":"find my notes"}"#, &mut Folders(folders))
        };
        assert!(matches!(send(true).last(), Some(Action::Files { .. })));
        assert!(matches!(send(false).last(), Some(Action::Generate { .. })));
    }

    #[test]
    fn computer_request_saves_instruction_and_emits_a_separate_plan_action() {
        let (mut c, mut h) = (chat(), Fake(Some("k".into())));
        let out = c.handle(
            r#"{"type":"computer","text":"Click the search field","target":"1234"}"#,
            &mut h,
        );
        assert!(
            matches!(out.last(), Some(Action::PlanComputer { instruction, target_hwnd:1234, .. }) if instruction == "Click the search field")
        );
        assert_eq!(stored(&c), ["Click the search field"]);
    }

    #[test]
    fn computer_request_without_a_choice_finds_the_app_and_rejects_a_bad_one() {
        let (mut c, mut h) = (chat(), Fake(Some("k".into())));
        let out = c.handle(r#"{"type":"computer","text":"Click search"}"#, &mut h);
        assert!(matches!(out.last(), Some(Action::PlanComputer { target_hwnd: 0, .. })));
        let (mut c, mut h) = (chat(), Fake(Some("k".into())));
        let out = c.handle(r#"{"type":"computer","text":"x","target":"nonsense"}"#, &mut h);
        assert!(matches!(out.first(), Some(Action::Emit(v)) if v["text"] == "Choose an open app to control first."));
        assert!(c.active.is_none());
        assert!(c.turns.is_empty());
    }
}
