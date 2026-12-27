//! The conversation: standby, listening, thinking, speaking, follow-up. Pure:
//! events and the time go in, actions come out.
use super::commands::{self, Heard};
use super::speakable::Speakable;
use super::{BargeIn, RATE, VoiceSettings};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long after the wake phrase a request may start.
const LISTEN: Duration = Duration::from_secs(8);
/// A wake segment this short is only the phrase, so it is not transcribed.
const BARE_PHRASE: usize = RATE as usize * 2;
/// The room is ignored this long after Primus stops talking.
const ECHO: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// The microphone is closed.
    #[default]
    Off,
    /// Listening on this computer for the wake phrase.
    Standby,
    Listening,
    Transcribing,
    Thinking,
    Speaking,
    /// A question is on screen; only a click answers it.
    Confirming,
    FollowUp,
    MicUnavailable,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Off => "off",
            State::Standby => "standby",
            State::Listening => "listening",
            State::Transcribing => "transcribing",
            State::Thinking => "thinking",
            State::Speaking => "speaking",
            State::Confirming => "confirming",
            State::FollowUp => "followup",
            State::MicUnavailable => "unavailable",
        }
    }
}

#[derive(Debug)]
pub enum Event {
    Settings(VoiceSettings),
    /// The button or menu item: listen now, or interrupt and listen.
    Talk,
    /// End the conversation now.
    End,
    /// Stop speaking; a follow-up may still be said.
    Hush,
    /// The user typed or clicked in the window: the voice conversation is over,
    /// and what was typed is left alone.
    Typed,
    /// Activation paused or the session locked: the microphone closes.
    Paused(bool),
    SpeechStarted,
    Segment(Vec<i16>),
    Woke {
        id: u64,
        samples: Vec<i16>,
        result: Result<bool, String>,
    },
    Transcribed {
        id: u64,
        result: Result<String, String>,
    },
    /// The whole reply so far to the last submitted request.
    Reply {
        text: String,
        finished: bool,
    },
    /// A sentence finished playing, was stopped, or failed.
    Spoken(Result<(), String>),
    /// A dialog that needs a click opened or closed.
    Confirm(String),
    Confirmed,
    MicFailed(String),
    MicOpened,
    Tick,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Detect {
        id: u64,
        samples: Vec<i16>,
    },
    Transcribe {
        id: u64,
        samples: Vec<i16>,
    },
    /// Handle this like a typed message.
    Submit(String),
    Say(String),
    StopSpeaking,
    /// Stop the request that is being answered.
    CancelReply,
    CloseApp,
    Notice(String),
}

#[derive(Default)]
pub struct Session {
    pub settings: VoiceSettings,
    state: State,
    paused: bool,
    deadline: Option<Instant>,
    deaf_until: Option<Instant>,
    /// Results from before the last change of mind are ignored.
    id: u64,
    detecting: bool,
    /// A request is submitted and its reply is not finished.
    awaiting: bool,
    /// The conversation goes on after this reply.
    talking: bool,
    speakable: Speakable,
    queue: VecDeque<String>,
    saying: bool,
}

impl Session {
    pub fn state(&self) -> State {
        self.state
    }

    /// Whether the microphone should be open in this state.
    pub fn wants_microphone(&self) -> bool {
        if self.paused {
            return false;
        }
        match self.state {
            State::Off | State::Confirming => false,
            State::Listening | State::FollowUp | State::Transcribing => true,
            // Only to hear an interruption, and only if waiting for one is on.
            State::Thinking | State::Speaking => self.settings.wake || self.settings.barge_in == BargeIn::AnySpeech,
            State::Standby | State::MicUnavailable => self.settings.wake,
        }
    }

    /// The longest utterance worth collecting now: short while Primus talks,
    /// so the wake phrase is still found inside its own echo.
    pub fn utterance_limit(&self) -> usize {
        let seconds = if self.state == State::Speaking { 3 } else { 20 };
        RATE as usize * seconds
    }

    pub fn deaf(&self, now: Instant) -> bool {
        self.deaf_until.is_some_and(|t| now < t)
    }

    fn rest(&mut self) {
        self.state = if self.settings.wake && !self.paused {
            State::Standby
        } else {
            State::Off
        };
        self.deadline = None;
        self.talking = false;
    }

    fn listen(&mut self, now: Instant) {
        self.id += 1;
        self.detecting = false;
        self.state = State::Listening;
        self.talking = true;
        self.deadline = Some(now + LISTEN);
    }

    fn follow_up(&mut self, now: Instant) {
        if self.talking && self.settings.follow_up > 0 && !self.paused {
            self.state = State::FollowUp;
            self.deadline = Some(now + Duration::from_secs(self.settings.follow_up.into()));
        } else {
            self.rest();
        }
    }

    fn hush(&mut self, now: Instant, out: &mut Vec<Action>) {
        if self.saying || !self.queue.is_empty() {
            out.push(Action::StopSpeaking);
            self.deaf_until = Some(now + ECHO);
        }
        self.saying = false;
        self.queue.clear();
    }

    /// Drops the request in progress, if any.
    fn abandon(&mut self, now: Instant, out: &mut Vec<Action>) {
        self.hush(now, out);
        self.id += 1;
        self.detecting = false;
        if std::mem::take(&mut self.awaiting) {
            out.push(Action::CancelReply);
        }
    }

    /// Starts the next sentence, or moves on when there is nothing left.
    fn speak_next(&mut self, now: Instant, out: &mut Vec<Action>) {
        if self.saying {
            return;
        }
        if let Some(next) = self.queue.pop_front() {
            self.saying = true;
            if self.state != State::Confirming {
                self.state = State::Speaking;
            }
            out.push(Action::Say(next));
        } else if self.state == State::Speaking {
            if self.awaiting {
                self.state = State::Thinking;
            } else {
                self.deaf_until = Some(now + ECHO);
                self.follow_up(now);
            }
        }
    }

    pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        match event {
            Event::Settings(settings) => {
                let was_muted = !self.settings.spoken;
                self.settings = settings;
                if !self.settings.spoken && !was_muted {
                    self.hush(now, &mut out);
                    self.speak_next(now, &mut out);
                }
                if matches!(self.state, State::Off | State::Standby | State::MicUnavailable) {
                    self.rest();
                }
            }
            Event::Talk => {
                if !self.paused && self.state != State::Confirming {
                    self.abandon(now, &mut out);
                    self.listen(now);
                    // A deliberate press is heard at once.
                    self.deaf_until = out.contains(&Action::StopSpeaking).then(|| now + ECHO);
                }
            }
            Event::End => {
                self.abandon(now, &mut out);
                self.rest();
            }
            Event::Hush => {
                self.hush(now, &mut out);
                // What has not been said yet stays unsaid.
                self.speakable.mute();
                self.speak_next(now, &mut out);
            }
            Event::Typed => {
                if !matches!(self.state, State::Off | State::Standby | State::MicUnavailable) {
                    self.hush(now, &mut out);
                    self.id += 1;
                    self.detecting = false;
                    self.awaiting = false;
                    self.rest();
                }
            }
            Event::Paused(paused) => {
                if paused != self.paused {
                    self.paused = paused;
                    if paused {
                        self.abandon(now, &mut out);
                    }
                    self.rest();
                }
            }
            Event::SpeechStarted => {
                if self.state == State::Speaking && self.settings.barge_in == BargeIn::AnySpeech {
                    self.abandon(now, &mut out);
                    self.listen(now);
                    self.deaf_until = None;
                } else if matches!(self.state, State::Listening | State::FollowUp) {
                    // Someone is talking: the silence timeout waits.
                    self.deadline = None;
                }
            }
            Event::Segment(samples) => match self.state {
                State::Listening | State::FollowUp => {
                    self.id += 1;
                    self.state = State::Transcribing;
                    self.deadline = Some(now + Duration::from_secs(60));
                    out.push(Action::Transcribe { id: self.id, samples });
                }
                State::Standby | State::Thinking | State::Speaking if self.settings.wake && !self.detecting => {
                    self.detecting = true;
                    out.push(Action::Detect { id: self.id, samples });
                }
                _ => {}
            },
            Event::Woke { id, samples, result } => {
                if id != self.id {
                    return out;
                }
                self.detecting = false;
                match result {
                    Ok(true) => {
                        let interrupting = matches!(self.state, State::Thinking | State::Speaking);
                        if interrupting {
                            self.abandon(now, &mut out);
                        }
                        self.listen(now);
                        // "Hey Primus, open my browser" in one breath.
                        if !interrupting && samples.len() > BARE_PHRASE {
                            self.state = State::Transcribing;
                            self.deadline = Some(now + Duration::from_secs(60));
                            out.push(Action::Transcribe { id: self.id, samples });
                        }
                    }
                    Ok(false) => {}
                    Err(error) => out.push(Action::Notice(format!("Wake word: {error}"))),
                }
            }
            Event::Transcribed { id, result } => {
                if id != self.id || self.state != State::Transcribing {
                    return out;
                }
                match result {
                    Err(error) => {
                        out.push(Action::Notice(format!("I could not make that out: {error}")));
                        self.follow_up(now);
                    }
                    Ok(text) => {
                        let text = commands::after_wake(&text, &self.settings.phrase);
                        if text.is_empty() {
                            // Noise, or only the phrase: keep waiting.
                            self.state = State::Listening;
                            self.deadline = Some(now + LISTEN);
                            return out;
                        }
                        match commands::classify(&text) {
                            Heard::End => self.rest(),
                            Heard::CloseApp => {
                                self.rest();
                                out.push(Action::CloseApp);
                            }
                            Heard::Request(text) => {
                                self.state = State::Thinking;
                                self.deadline = None;
                                self.awaiting = true;
                                self.speakable = Speakable::default();
                                out.push(Action::Submit(text));
                            }
                        }
                    }
                }
            }
            Event::Reply { text, finished } => {
                if !self.awaiting {
                    return out;
                }
                if finished {
                    self.awaiting = false;
                }
                let sentences = self.speakable.feed(&text, finished);
                if self.settings.spoken {
                    let phrase = self.settings.phrase.to_lowercase();
                    // Primus must not wake itself.
                    self.queue.extend(
                        sentences
                            .into_iter()
                            .map(|s| without_phrase(&s, &phrase))
                            .filter(|s| !s.is_empty()),
                    );
                }
                if self.state == State::Confirming {
                    if !finished {
                        return out;
                    }
                    // Finished without the dialog reporting back.
                    self.state = State::Thinking;
                }
                self.speak_next(now, &mut out);
                if finished && !self.saying && self.state == State::Thinking {
                    self.follow_up(now);
                }
            }
            Event::Spoken(result) => {
                self.saying = false;
                if let Err(error) = result {
                    self.queue.clear();
                    out.push(Action::Notice(format!("Could not speak: {error}")));
                }
                if self.state == State::Confirming {
                    return out;
                }
                self.speak_next(now, &mut out);
            }
            Event::Confirm(question) => {
                // Only worth announcing when the user is talking to Primus.
                if self.talking {
                    self.hush(now, &mut out);
                    self.state = State::Confirming;
                    self.deadline = None;
                    if self.settings.spoken {
                        self.saying = true;
                        out.push(Action::Say(question));
                    }
                }
            }
            Event::Confirmed => {
                if self.state == State::Confirming {
                    self.hush(now, &mut out);
                    if self.awaiting {
                        self.state = State::Thinking;
                    } else {
                        self.follow_up(now);
                    }
                }
            }
            Event::MicFailed(error) => {
                if self.state != State::MicUnavailable {
                    out.push(Action::Notice(format!("Microphone unavailable: {error}")));
                    self.hush(now, &mut out);
                    self.id += 1;
                    self.detecting = false;
                    self.talking = false;
                    self.deadline = (!self.settings.wake).then(|| now + LISTEN);
                    self.state = State::MicUnavailable;
                }
            }
            Event::MicOpened => {
                if self.state == State::MicUnavailable {
                    self.rest();
                }
            }
            Event::Tick => {
                if self.deadline.is_some_and(|d| now >= d) {
                    if self.state == State::Transcribing {
                        out.push(Action::Notice("Speech recognition took too long.".into()));
                        self.id += 1;
                    }
                    self.rest();
                }
            }
        }
        out
    }
}

/// The sentence without the wake phrase in it.
fn without_phrase(sentence: &str, phrase: &str) -> String {
    let mut out = sentence.to_string();
    while let Some(at) = out.to_ascii_lowercase().find(phrase) {
        out.replace_range(at..at + phrase.len(), "");
    }
    out.trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '?' && c != '!')
        .to_string()
}
