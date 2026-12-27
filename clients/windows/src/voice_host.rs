//! The Windows side of voice: builds the engine from the Windows microphone,
//! recognizers and voices, and lets dialogs announce themselves.
use std::sync::Mutex;

use crate::provider;
use crate::voice::{
    Recognizer, SpeechToText, TextToSpeech, VoiceSettings,
    engine::{Engine, Handle, Notice, Parts},
    session::Event,
    wav,
};
use crate::win::{audio::Microphones, speech::WindowsSpeech, tts::WindowsVoice};

static HANDLE: Mutex<Option<Handle>> = Mutex::new(None);

struct GeminiSpeech {
    model: Box<dyn Fn() -> String>,
}

impl SpeechToText for GeminiSpeech {
    fn transcribe(&mut self, samples: &[i16]) -> Result<String, String> {
        let key = crate::credential::read()
            .ok()
            .flatten()
            .ok_or("Add your Gemini API key in Settings, or use Windows recognition.")?;
        provider::transcribe(&(self.model)(), &key, &wav(samples))
    }
}

struct NoVoice;

impl TextToSpeech for NoVoice {
    fn speak(&mut self, _: &str, _: &str, _: f32, _: &std::sync::atomic::AtomicBool) -> Result<(), String> {
        Err("Windows speech could not start.".into())
    }
}

/// Starts the voice threads. The microphone stays closed until the settings
/// ask for the wake phrase or the user presses the button.
pub fn start(
    settings: VoiceSettings,
    model: fn() -> String,
    notify: impl Fn(Notice) + Send + 'static,
) -> std::io::Result<Engine> {
    let engine = Engine::start(
        settings,
        || Box::new(Microphones),
        move || {
            // A failure here shows up as an error from the first recognition.
            let _ = crate::win::init();
            Parts {
                wake: Box::new(WindowsSpeech::default()),
                speech: Box::new(move |which| match which {
                    Recognizer::Gemini => Box::new(GeminiSpeech { model: Box::new(model) }),
                    Recognizer::Windows => Box::new(WindowsSpeech::default()),
                }),
            }
        },
        || match crate::win::init() {
            Ok(()) => Box::new(WindowsVoice),
            Err(_) => Box::new(NoVoice),
        },
        notify,
    )?;
    if let Ok(mut handle) = HANDLE.lock() {
        *handle = Some(engine.handle());
    }
    Ok(engine)
}

/// Sends to the running engine, from any thread.
pub fn send(event: Event) {
    if let Ok(handle) = HANDLE.lock()
        && let Some(handle) = handle.as_ref()
    {
        handle.send(event);
    }
}

/// A dialog that needs a click is about to open.
pub fn confirm(question: &str) {
    send(Event::Confirm(question.into()));
}

pub fn confirmed() {
    send(Event::Confirmed);
}
