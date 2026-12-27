//! Runs a [`Session`] against real or mock parts: one thread owns the
//! microphone and the state, one recognizes, one speaks, so capture never
//! waits for the network or for a sentence to finish.
use super::session::{Action, Event, Session, State};
use super::vad::{self, Endpointer};
use super::{MicrophoneSource, Recognizer, Sensitivity, SpeechToText, TextToSpeech, VoiceSettings, WakeDetector};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Time without any sound data before the microphone counts as gone.
const STALL: Duration = Duration::from_secs(3);
const RETRY: Duration = Duration::from_secs(3);

/// What the window is told.
#[derive(Debug, PartialEq)]
pub enum Notice {
    Status {
        state: State,
        microphone: bool,
    },
    /// The words recognized, to be handled like a typed message.
    Submit(String),
    CancelReply,
    CloseApp,
    Message(String),
}

pub enum Command {
    /// Anything the window knows: buttons, settings, replies, confirmations.
    Event(Event),
    Shutdown,
}

/// Builds the recognizers on their own thread (COM objects stay where made).
pub struct Parts {
    pub wake: Box<dyn WakeDetector>,
    pub speech: Box<dyn FnMut(Recognizer) -> Box<dyn SpeechToText>>,
}

enum Job {
    Detect {
        id: u64,
        samples: Vec<i16>,
        phrase: String,
        sensitivity: Sensitivity,
    },
    Transcribe {
        id: u64,
        samples: Vec<i16>,
        recognizer: Recognizer,
    },
}

struct Sentence {
    text: String,
    voice: String,
    rate: f32,
    stop: Arc<AtomicBool>,
}

enum Input {
    Command(Command),
    /// From the recognizer.
    Worker(Event),
    Spoken(Arc<AtomicBool>, Result<(), String>),
}

#[derive(Clone)]
pub struct Handle {
    tx: Sender<Input>,
}

impl Handle {
    pub fn send(&self, event: Event) {
        let _ = self.tx.send(Input::Command(Command::Event(event)));
    }
}

pub struct Engine {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(
        settings: VoiceSettings,
        microphone: impl FnOnce() -> Box<dyn MicrophoneSource> + Send + 'static,
        recognizers: impl FnOnce() -> Parts + Send + 'static,
        voice: impl FnOnce() -> Box<dyn TextToSpeech> + Send + 'static,
        notify: impl Fn(Notice) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (jobs, job_rx) = mpsc::channel::<Job>();
        let (sentences, sentence_rx) = mpsc::channel::<Sentence>();

        let results = tx.clone();
        thread::Builder::new().name("primus-recognize".into()).spawn(move || {
            let mut parts = recognizers();
            for job in job_rx {
                let event = match job {
                    Job::Detect {
                        id,
                        samples,
                        phrase,
                        sensitivity,
                    } => {
                        let result = parts.wake.detect(&samples, &phrase, sensitivity);
                        Event::Woke { id, samples, result }
                    }
                    Job::Transcribe {
                        id,
                        samples,
                        recognizer,
                    } => Event::Transcribed {
                        id,
                        result: (parts.speech)(recognizer).transcribe(&samples),
                    },
                };
                if results.send(Input::Worker(event)).is_err() {
                    return;
                }
            }
        })?;

        let results = tx.clone();
        thread::Builder::new().name("primus-speak".into()).spawn(move || {
            let mut voice = voice();
            for s in sentence_rx {
                if s.stop.load(Ordering::SeqCst) {
                    continue;
                }
                let result = voice.speak(&s.text, &s.voice, s.rate, &s.stop);
                if results.send(Input::Spoken(s.stop, result)).is_err() {
                    return;
                }
            }
        })?;

        let thread = thread::Builder::new().name("primus-voice".into()).spawn(move || {
            let mut worker = Worker {
                session: Session::default(),
                source: microphone(),
                open: None,
                vad: Endpointer::default(),
                jobs,
                sentences,
                stop: Arc::new(AtomicBool::new(false)),
                notify: Box::new(notify),
                status: None,
                heard: Instant::now(),
                retry: None,
            };
            worker.step(Event::Settings(settings));
            worker.run(&rx);
        })?;
        Ok(Self {
            handle: Handle { tx },
            thread: Some(thread),
        })
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    pub fn send(&self, event: Event) {
        self.handle.send(event);
    }
}

/// Stops speech and closes the microphone before returning.
impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.handle.tx.send(Input::Command(Command::Shutdown));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Worker {
    session: Session,
    source: Box<dyn MicrophoneSource>,
    /// The open device and the name it was opened by.
    open: Option<(Box<dyn super::Microphone>, String)>,
    vad: Endpointer,
    jobs: Sender<Job>,
    sentences: Sender<Sentence>,
    /// Stops the sentence being spoken.
    stop: Arc<AtomicBool>,
    notify: Box<dyn Fn(Notice)>,
    status: Option<(State, bool)>,
    heard: Instant,
    retry: Option<Instant>,
}

impl Worker {
    fn run(&mut self, rx: &Receiver<Input>) {
        loop {
            // With the microphone open, reading it sets the pace.
            let wait = if self.open.is_some() {
                Duration::ZERO
            } else {
                Duration::from_millis(100)
            };
            let mut next = rx.recv_timeout(wait);
            loop {
                match next {
                    Ok(Input::Command(Command::Shutdown)) | Err(RecvTimeoutError::Disconnected) => {
                        self.stop.store(true, Ordering::SeqCst);
                        self.open = None;
                        return;
                    }
                    Ok(Input::Command(Command::Event(e)) | Input::Worker(e)) => self.step(e),
                    Ok(Input::Spoken(token, result)) => {
                        // A stopped sentence has already been accounted for.
                        if Arc::ptr_eq(&token, &self.stop) {
                            self.step(Event::Spoken(result));
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                }
                next = rx.recv_timeout(Duration::ZERO);
            }
            self.microphone();
            self.step(Event::Tick);
        }
    }

    /// Opens or closes the microphone as the state asks, and reads it.
    fn microphone(&mut self) {
        let device = self.session.settings.microphone.clone();
        if !self.session.wants_microphone() {
            if self.open.take().is_some() {
                self.vad.reset();
                self.report();
            }
            return;
        }
        if self.open.as_ref().is_some_and(|(_, name)| *name != device) {
            self.open = None;
        }
        let now = Instant::now();
        if self.open.is_none() {
            if self.retry.is_some_and(|t| now < t) {
                return;
            }
            match self.source.open(&device) {
                Ok(mic) => {
                    self.open = Some((mic, device));
                    self.heard = now;
                    self.retry = None;
                    self.vad.reset();
                    self.step(Event::MicOpened);
                }
                Err(error) => {
                    self.retry = Some(now + RETRY);
                    self.step(Event::MicFailed(error));
                }
            }
            self.report();
            return;
        }
        let Some((mic, _)) = self.open.as_mut() else { return };
        let read = mic.read();
        let samples = match read {
            Ok(samples) if !samples.is_empty() => {
                self.heard = now;
                samples
            }
            Ok(_) if now.duration_since(self.heard) < STALL => return,
            other => {
                self.open = None;
                self.retry = Some(now + RETRY);
                let why = other.err().unwrap_or_else(|| "it stopped sending sound".into());
                self.step(Event::MicFailed(why));
                self.report();
                return;
            }
        };
        if self.session.deaf(now) {
            self.vad.reset();
            return;
        }
        self.vad.limit = self.session.utterance_limit();
        for event in self.vad.push(&samples) {
            match event {
                vad::Event::Start => self.step(Event::SpeechStarted),
                vad::Event::End(utterance) => self.step(Event::Segment(utterance)),
            }
        }
    }

    fn step(&mut self, event: Event) {
        let before = self.session.state();
        for action in self.session.handle(event, Instant::now()) {
            match action {
                Action::Detect { id, samples } => {
                    let _ = self.jobs.send(Job::Detect {
                        id,
                        samples,
                        phrase: self.session.settings.phrase.clone(),
                        sensitivity: self.session.settings.sensitivity,
                    });
                }
                Action::Transcribe { id, samples } => {
                    let _ = self.jobs.send(Job::Transcribe {
                        id,
                        samples,
                        recognizer: self.session.settings.recognizer,
                    });
                }
                Action::Say(text) => {
                    self.stop = Arc::new(AtomicBool::new(false));
                    let _ = self.sentences.send(Sentence {
                        text,
                        voice: self.session.settings.voice.clone(),
                        rate: self.session.settings.rate,
                        stop: self.stop.clone(),
                    });
                }
                Action::StopSpeaking => {
                    self.stop.store(true, Ordering::SeqCst);
                    self.stop = Arc::new(AtomicBool::new(false));
                }
                Action::Submit(text) => (self.notify)(Notice::Submit(text)),
                Action::CancelReply => (self.notify)(Notice::CancelReply),
                Action::CloseApp => (self.notify)(Notice::CloseApp),
                Action::Notice(text) => (self.notify)(Notice::Message(text)),
            }
        }
        // Half a phrase heard in one state does not belong to the next.
        if before != self.session.state() && matches!(self.session.state(), State::Listening | State::FollowUp) {
            self.vad.reset();
        }
        self.report();
    }

    fn report(&mut self) {
        // Close first, so the indicator never says closed while it is open.
        if !self.session.wants_microphone() {
            self.open = None;
        }
        let now = (self.session.state(), self.open.is_some());
        if self.status != Some(now) {
            self.status = Some(now);
            (self.notify)(Notice::Status {
                state: now.0,
                microphone: now.1,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    include!("engine_tests.rs");
}
