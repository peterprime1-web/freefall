// The whole pipeline with a scripted microphone, recognizers and voice.
use super::*;
use crate::voice::session::Action;
use crate::voice::vad::tests::sound;
use crate::voice::{BargeIn, Microphone};
use std::collections::VecDeque;
use std::sync::Mutex;

#[derive(Default)]
struct Room {
    /// Sound waiting to be heard.
    audio: VecDeque<i16>,
    open: bool,
    opens: usize,
    unplugged: bool,
    refuse: bool,
    wakes: bool,
    transcripts: VecDeque<Result<String, String>>,
    said: Vec<String>,
    /// Sentences run until stopped.
    long_speech: bool,
    speaking: bool,
    stopped: usize,
}

type Shared = Arc<Mutex<Room>>;

struct Mic(Shared);
impl Microphone for Mic {
    fn read(&mut self) -> Result<Vec<i16>, String> {
        thread::sleep(Duration::from_millis(2));
        let mut room = self.0.lock().unwrap();
        if room.unplugged {
            return Err("device removed".into());
        }
        let n = room.audio.len().min(1600);
        let chunk: Vec<i16> = room.audio.drain(..n).collect();
        // A quiet room when nothing is scripted.
        Ok(if chunk.is_empty() { vec![0; 160] } else { chunk })
    }
}
impl Drop for Mic {
    fn drop(&mut self) {
        self.0.lock().unwrap().open = false;
    }
}

struct Source(Shared);
impl MicrophoneSource for Source {
    fn open(&mut self, _: &str) -> Result<Box<dyn Microphone>, String> {
        let mut room = self.0.lock().unwrap();
        if room.refuse || room.unplugged {
            return Err("access denied".into());
        }
        room.open = true;
        room.opens += 1;
        Ok(Box::new(Mic(self.0.clone())))
    }
}

struct Wake(Shared);
impl WakeDetector for Wake {
    fn detect(&mut self, _: &[i16], _: &str, _: Sensitivity) -> Result<bool, String> {
        Ok(self.0.lock().unwrap().wakes)
    }
}

struct Stt(Shared);
impl SpeechToText for Stt {
    fn transcribe(&mut self, _: &[i16]) -> Result<String, String> {
        let next = self.0.lock().unwrap().transcripts.pop_front();
        next.unwrap_or_else(|| Ok(String::new()))
    }
}

struct Voice(Shared);
impl TextToSpeech for Voice {
    fn speak(&mut self, text: &str, _: &str, _: f32, stop: &AtomicBool) -> Result<(), String> {
        {
            let mut room = self.0.lock().unwrap();
            assert!(!room.speaking, "two sentences at once");
            room.speaking = true;
            room.said.push(text.into());
        }
        let mut ticks = 0;
        while !stop.load(Ordering::SeqCst) && (self.0.lock().unwrap().long_speech || ticks < 5) {
            thread::sleep(Duration::from_millis(2));
            ticks += 1;
        }
        let mut room = self.0.lock().unwrap();
        room.speaking = false;
        room.stopped += usize::from(stop.load(Ordering::SeqCst));
        Ok(())
    }
}

struct Rig {
    room: Shared,
    engine: Engine,
    notices: Receiver<Notice>,
    state: State,
}

fn rig(settings: VoiceSettings) -> Rig {
    let room: Shared = Default::default();
    room.lock().unwrap().wakes = true;
    let (tx, notices) = mpsc::channel();
    let (a, b, c) = (room.clone(), room.clone(), room.clone());
    let engine = Engine::start(
        settings,
        move || Box::new(Source(a)),
        move || Parts {
            wake: Box::new(Wake(b.clone())),
            speech: Box::new(move |_| Box::new(Stt(b.clone()))),
        },
        move || Box::new(Voice(c)),
        move |n| {
            let _ = tx.send(n);
        },
    )
    .unwrap();
    Rig {
        room,
        engine,
        notices,
        state: State::Off,
    }
}

fn awake() -> VoiceSettings {
    VoiceSettings {
        wake: true,
        follow_up: 1,
        ..Default::default()
    }
}

impl Rig {
    /// Waits for a notice that matches, noting states on the way.
    fn until(&mut self, what: &str, mut wanted: impl FnMut(&Notice) -> bool) -> Notice {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let n = self
                .notices
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("waiting for {what}, in {:?}", self.state));
            if let Notice::Status { state, .. } = &n {
                self.state = *state;
            }
            if wanted(&n) {
                return n;
            }
        }
    }
    fn state(&mut self, wanted: State) {
        if self.state != wanted {
            self.until(
                wanted.name(),
                |n| matches!(n, Notice::Status { state, .. } if *state == wanted),
            );
        }
    }
    /// Someone says something: sound, then a pause.
    fn speak(&self, ms: usize) {
        let mut room = self.room.lock().unwrap();
        room.audio.extend(sound(300, 0));
        room.audio.extend(sound(ms, 9000));
        room.audio.extend(sound(1200, 0));
    }
    fn hear(&self, text: &str) {
        self.room.lock().unwrap().transcripts.push_back(Ok(text.into()));
    }
    fn reply(&self, text: &str, finished: bool) {
        self.engine.send(Event::Reply {
            text: text.into(),
            finished,
        });
    }
    fn submitted(&mut self) -> String {
        match self.until("a request", |n| matches!(n, Notice::Submit(_))) {
            Notice::Submit(text) => text,
            _ => unreachable!(),
        }
    }
}

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn wake_request_spoken_reply_follow_up_and_back_to_standby() {
    let mut rig = rig(awake());
    rig.state(State::Standby);
    rig.speak(700);
    rig.state(State::Listening);
    rig.hear("What is the capital of France?");
    rig.speak(900);
    assert_eq!(rig.submitted(), "What is the capital of France?");
    rig.state(State::Thinking);
    rig.reply("Paris is the capital. It is", false);
    rig.reply("Paris is the capital. It is large.", true);
    rig.state(State::FollowUp);
    assert_eq!(rig.room.lock().unwrap().said, ["Paris is the capital.", "It is large."]);
    // A follow-up needs no wake phrase.
    rig.room.lock().unwrap().wakes = false;
    rig.hear("And of Italy?");
    thread::sleep(Duration::from_millis(450));
    rig.speak(900);
    assert_eq!(rig.submitted(), "And of Italy?");
    rig.reply("Rome.", true);
    rig.state(State::FollowUp);
    // Nothing more: the timeout returns to standby.
    rig.state(State::Standby);
}

#[test]
fn one_breath_request_and_a_false_alarm() {
    let mut rig = rig(awake());
    rig.state(State::Standby);
    rig.room.lock().unwrap().wakes = false;
    rig.speak(3000);
    thread::sleep(Duration::from_millis(100));
    assert!(rig.notices.try_iter().all(|n| !matches!(n, Notice::Submit(_))));
    rig.room.lock().unwrap().wakes = true;
    rig.hear("Hey Primus, open my browser.");
    rig.speak(3000);
    assert_eq!(rig.submitted(), "open my browser.");
}

#[test]
fn the_wake_phrase_interrupts_speech_and_stops_the_reply() {
    let mut rig = rig(awake());
    rig.engine.send(Event::Talk);
    rig.state(State::Listening);
    rig.hear("Tell me a story");
    rig.speak(900);
    rig.submitted();
    rig.room.lock().unwrap().long_speech = true;
    rig.reply("Once upon a time. There was", false);
    rig.state(State::Speaking);
    rig.speak(700);
    rig.until("cancel", |n| *n == Notice::CancelReply);
    rig.state(State::Listening);
    eventually("speech stopped", || rig.room.lock().unwrap().stopped == 1);
    // Late pieces of the old reply are not spoken.
    rig.reply("Once upon a time. There was a king.", true);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(rig.room.lock().unwrap().said.len(), 1);
}

#[test]
fn any_speech_interrupts_only_when_chosen() {
    let mut rig = rig(VoiceSettings {
        barge_in: BargeIn::AnySpeech,
        wake: false,
        follow_up: 1,
        ..Default::default()
    });
    rig.engine.send(Event::Talk);
    rig.state(State::Listening);
    rig.hear("Talk");
    rig.speak(900);
    rig.submitted();
    rig.room.lock().unwrap().long_speech = true;
    rig.reply("A long answer. ", false);
    rig.state(State::Speaking);
    rig.speak(700);
    rig.state(State::Listening);
    eventually("speech stopped", || rig.room.lock().unwrap().stopped == 1);
}

#[test]
fn the_microphone_stays_closed_until_wanted_and_closes_at_once() {
    let mut rig = rig(VoiceSettings::default());
    thread::sleep(Duration::from_millis(150));
    assert_eq!(rig.room.lock().unwrap().opens, 0, "off by default");
    rig.engine.send(Event::Talk);
    rig.until("open", |n| matches!(n, Notice::Status { microphone: true, .. }));
    rig.engine.send(Event::End);
    rig.until("closed", |n| {
        matches!(
            n,
            Notice::Status {
                microphone: false,
                state: State::Off
            }
        )
    });
    assert!(!rig.room.lock().unwrap().open);
}

#[test]
fn pausing_and_exit_release_the_microphone() {
    let mut rig = rig(awake());
    rig.state(State::Standby);
    eventually("open", || rig.room.lock().unwrap().open);
    rig.engine.send(Event::Paused(true));
    rig.state(State::Off);
    eventually("closed", || !rig.room.lock().unwrap().open);
    rig.engine.send(Event::Talk);
    thread::sleep(Duration::from_millis(100));
    assert!(!rig.room.lock().unwrap().open, "paused means closed");
    rig.engine.send(Event::Paused(false));
    eventually("open again", || rig.room.lock().unwrap().open);
    let room = rig.room.clone();
    drop(rig.engine);
    assert!(!room.lock().unwrap().open);
}

#[test]
fn a_lost_microphone_is_reported_and_picked_up_again() {
    let mut rig = rig(awake());
    rig.state(State::Standby);
    eventually("open", || rig.room.lock().unwrap().open);
    rig.room.lock().unwrap().unplugged = true;
    rig.until("a message", |n| matches!(n, Notice::Message(m) if m.contains("removed")));
    rig.state(State::MicUnavailable);
    rig.room.lock().unwrap().unplugged = false;
    rig.state(State::Standby);
    assert_eq!(rig.room.lock().unwrap().opens, 2);
}

#[test]
fn a_refused_microphone_is_explained() {
    let mut rig = rig(VoiceSettings::default());
    rig.room.lock().unwrap().refuse = true;
    rig.engine.send(Event::Talk);
    rig.until("a message", |n| matches!(n, Notice::Message(m) if m.contains("denied")));
    rig.state(State::MicUnavailable);
}

#[test]
fn a_recognition_failure_is_reported_and_listening_can_go_on() {
    let mut rig = rig(awake());
    rig.engine.send(Event::Talk);
    rig.state(State::Listening);
    rig.room.lock().unwrap().transcripts.push_back(Err("no network".into()));
    rig.speak(900);
    rig.until(
        "a message",
        |n| matches!(n, Notice::Message(m) if m.contains("no network")),
    );
    rig.state(State::FollowUp);
}

#[test]
fn silence_after_waking_returns_to_standby() {
    let start = Instant::now();
    let mut session = Session::default();
    session.handle(Event::Settings(awake()), start);
    session.handle(Event::Talk, start);
    session.handle(Event::Tick, start + Duration::from_secs(7));
    assert_eq!(session.state(), State::Listening);
    session.handle(Event::Tick, start + Duration::from_secs(9));
    assert_eq!(session.state(), State::Standby);
}

#[test]
fn a_confirmation_is_read_out_and_speech_cannot_answer_it() {
    let mut rig = rig(awake());
    rig.engine.send(Event::Talk);
    rig.state(State::Listening);
    rig.hear("Delete the old file");
    rig.speak(900);
    rig.submitted();
    rig.engine
        .send(Event::Confirm("Please confirm on screen: delete 1 file.".into()));
    rig.state(State::Confirming);
    eventually("microphone closed", || !rig.room.lock().unwrap().open);
    rig.hear("yes");
    rig.speak(900);
    thread::sleep(Duration::from_millis(150));
    assert!(rig.notices.try_iter().all(|n| !matches!(n, Notice::Submit(_))));
    rig.engine.send(Event::Confirmed);
    rig.state(State::Thinking);
    assert_eq!(rig.room.lock().unwrap().said, ["Please confirm on screen: delete 1 file."]);
}

#[test]
fn muting_and_the_wake_phrase_in_a_reply() {
    let mut rig = rig(awake());
    rig.engine.send(Event::Talk);
    rig.state(State::Listening);
    rig.hear("How do I call you?");
    rig.speak(900);
    rig.submitted();
    rig.reply("Say Hey Primus and then ask.", true);
    rig.state(State::FollowUp);
    assert!(!rig.room.lock().unwrap().said[0].to_lowercase().contains("hey primus"));
    rig.engine.send(Event::Settings(VoiceSettings {
        spoken: false,
        ..awake()
    }));
    rig.hear("Again");
    thread::sleep(Duration::from_millis(450));
    rig.speak(900);
    rig.submitted();
    rig.reply("Quiet answer.", true);
    rig.state(State::FollowUp);
    assert_eq!(rig.room.lock().unwrap().said.len(), 1);
}

#[test]
fn saying_close_primus_asks_to_quit_and_stop_ends_the_talk() {
    let mut rig = rig(awake());
    rig.engine.send(Event::Talk);
    rig.hear("stop");
    rig.speak(900);
    rig.state(State::Transcribing);
    rig.state(State::Standby);
    rig.engine.send(Event::Talk);
    rig.hear("Close Primus");
    thread::sleep(Duration::from_millis(100));
    rig.speak(900);
    rig.until("close", |n| *n == Notice::CloseApp);
}

#[test]
fn typing_ends_the_voice_conversation_without_cancelling_anything() {
    let now = Instant::now();
    let mut session = Session::default();
    session.handle(Event::Settings(awake()), now);
    session.handle(Event::Talk, now);
    let [Action::Transcribe { id, .. }] = session.handle(Event::Segment(vec![0; 100]), now)[..] else {
        panic!("not transcribing");
    };
    session.handle(
        Event::Transcribed {
            id,
            result: Ok("hello".into()),
        },
        now,
    );
    assert_eq!(session.state(), State::Thinking);
    assert!(session.handle(Event::Typed, now).is_empty());
    assert_eq!(session.state(), State::Standby);
    let late = Event::Reply {
        text: "Late.".into(),
        finished: true,
    };
    assert!(session.handle(late, now).is_empty());
}

#[test]
fn a_microphone_error_clears_when_nothing_will_retry() {
    let now = Instant::now();
    let mut session = Session::default();
    session.handle(Event::Talk, now);
    session.handle(Event::MicFailed("denied".into()), now);
    session.handle(Event::Tick, now + Duration::from_secs(9));
    assert_eq!(session.state(), State::Off);
}
