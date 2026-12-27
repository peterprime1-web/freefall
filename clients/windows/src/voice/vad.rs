//! Finds utterances in the microphone stream by loudness, with a noise floor
//! that follows the room. Cheap enough to run all the time, so the wake
//! detector only ever sees short stretches that sound like something.
use super::RATE;

/// 30 ms.
const FRAME: usize = RATE as usize * 30 / 1000;
const MARGIN_DB: f32 = 12.0;
const MIN_DB: f32 = -45.0;
const START_FRAMES: usize = 3;
/// Sound kept from before the start, so first consonants are not lost.
const PRE_FRAMES: usize = 10;
/// Silence that ends an utterance: longer than a pause inside a sentence.
const END_FRAMES: usize = 27;
/// A steady sound this long, well under the voice, also ends it.
const STEADY_FRAMES: usize = 50;

#[derive(Debug, PartialEq)]
pub enum Event {
    /// Someone started making a sound.
    Start,
    /// The whole utterance.
    End(Vec<i16>),
}

pub struct Endpointer {
    pending: Vec<i16>,
    before: std::collections::VecDeque<Vec<i16>>,
    utterance: Vec<i16>,
    noise_db: f32,
    voiced: usize,
    silent: usize,
    peak: f32,
    steady: (usize, f32, f32),
    active: bool,
    /// Longest utterance, in samples.
    pub limit: usize,
}

impl Default for Endpointer {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            before: Default::default(),
            utterance: Vec::new(),
            noise_db: -60.0,
            voiced: 0,
            silent: 0,
            peak: -120.0,
            steady: (0, 0.0, 0.0),
            active: false,
            limit: RATE as usize * 20,
        }
    }
}

fn level(frame: &[i16]) -> f32 {
    let sum: f64 = frame.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = (sum / frame.len().max(1) as f64).sqrt() / 32768.0;
    if rms <= 0.0 { -120.0 } else { 20.0 * rms.log10() as f32 }
}

impl Endpointer {
    pub fn active(&self) -> bool {
        self.active
    }

    /// Drops any half-heard utterance; the noise floor is kept.
    pub fn reset(&mut self) {
        self.pending.clear();
        self.before.clear();
        self.utterance.clear();
        self.voiced = 0;
        self.silent = 0;
        self.peak = -120.0;
        self.steady.0 = 0;
        self.active = false;
    }

    pub fn push(&mut self, samples: &[i16]) -> Vec<Event> {
        let mut events = Vec::new();
        self.pending.extend_from_slice(samples);
        while self.pending.len() >= FRAME {
            let frame: Vec<i16> = self.pending.drain(..FRAME).collect();
            self.frame(frame, &mut events);
        }
        events
    }

    fn frame(&mut self, frame: Vec<i16>, events: &mut Vec<Event>) {
        let db = level(&frame);
        let loud = db > (self.noise_db + MARGIN_DB).max(MIN_DB);
        if !self.active {
            // Quiet frames set the floor: quickly down, slowly up.
            if !loud {
                let speed = if db < self.noise_db { 0.3 } else { 0.05 };
                self.noise_db += (db.max(-90.0) - self.noise_db) * speed;
            }
            self.before.push_back(frame);
            if self.before.len() > PRE_FRAMES {
                self.before.pop_front();
            }
            self.voiced = if loud { self.voiced + 1 } else { 0 };
            if self.voiced >= START_FRAMES {
                self.active = true;
                self.utterance = self.before.drain(..).flatten().collect();
                self.silent = 0;
                self.peak = db;
                self.steady.0 = 0;
                events.push(Event::Start);
            }
            return;
        }
        self.utterance.extend_from_slice(&frame);
        self.peak = self.peak.max(db);
        self.silent = if loud { 0 } else { self.silent + 1 };
        let (count, low, high) = self.steady;
        let (low, high) = (low.min(db), high.max(db));
        self.steady = if count > 0 && high - low <= 6.0 && db < self.peak - 10.0 {
            (count + 1, low, high)
        } else {
            (usize::from(db < self.peak - 10.0), db, db)
        };
        let noise = self.steady.0 >= STEADY_FRAMES;
        if self.silent >= END_FRAMES || noise || self.utterance.len() >= self.limit {
            if noise {
                self.noise_db = db;
            }
            let done = std::mem::take(&mut self.utterance);
            self.reset_keeping_pending();
            events.push(Event::End(done));
        }
    }

    fn reset_keeping_pending(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        self.reset();
        self.pending = pending;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `ms` of a tone at `amplitude` (0 is silence).
    pub fn sound(ms: usize, amplitude: i16) -> Vec<i16> {
        (0..RATE as usize * ms / 1000)
            .map(|i| if (i / 40) % 2 == 0 { amplitude } else { -amplitude })
            .collect()
    }

    fn ends(events: &[Event]) -> Vec<usize> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::End(u) => Some(u.len()),
                Event::Start => None,
            })
            .collect()
    }

    #[test]
    fn silence_and_clicks_are_not_utterances() {
        let mut vad = Endpointer::default();
        let mut heard = vad.push(&sound(3000, 20));
        heard.extend(vad.push(&sound(30, 12_000)));
        heard.extend(vad.push(&sound(2000, 20)));
        assert!(heard.is_empty(), "{heard:?}");
    }

    #[test]
    fn speech_ends_after_a_pause_but_not_between_words() {
        let mut vad = Endpointer::default();
        vad.push(&sound(1000, 20));
        let mut heard = vad.push(&sound(600, 8000));
        heard.extend(vad.push(&sound(400, 20)));
        heard.extend(vad.push(&sound(600, 8000)));
        assert_eq!(heard, vec![Event::Start]);
        let done = vad.push(&sound(1200, 20));
        let [length] = ends(&done)[..] else { panic!("{done:?}") };
        assert!(length >= RATE as usize * 16 / 10, "{length}");
    }

    #[test]
    fn a_fan_that_starts_up_does_not_hold_it_open() {
        let mut vad = Endpointer::default();
        vad.push(&sound(1000, 20));
        let mut heard = vad.push(&sound(800, 12_000));
        heard.extend(vad.push(&sound(3000, 1000)));
        assert_eq!(ends(&heard).len(), 1, "{heard:?}");
    }

    #[test]
    fn endless_talk_is_cut_at_the_limit() {
        let mut vad = Endpointer {
            limit: RATE as usize,
            ..Default::default()
        };
        let heard = vad.push(&sound(2500, 9000));
        assert!(ends(&heard).len() >= 2);
    }
}
