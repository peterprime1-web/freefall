//! Hands-free voice: wake phrase, speech to text, conversation and speech.
//! Everything here is OS-neutral and tested on any OS. The microphone, the
//! recognizers and the voices are behind the traits below; `crate::win`
//! provides the Windows ones. Nothing here knows about Gemini: what was said
//! is submitted like a typed message.
pub mod commands;
pub mod engine;
pub mod session;
pub mod speakable;
pub mod vad;

/// 16 kHz, mono, 16-bit: what every part of the pipeline uses.
pub const RATE: u32 = 16_000;

/// An open microphone. Dropping it releases the device.
pub trait Microphone {
    /// The next samples, waiting at most about 100 ms; empty if none yet.
    fn read(&mut self) -> Result<Vec<i16>, String>;
}

/// Opens the named microphone; an empty name means the Windows default.
pub trait MicrophoneSource {
    fn open(&mut self, device: &str) -> Result<Box<dyn Microphone>, String>;
}

/// Looks for the wake phrase in one stretch of sound. Runs on this computer.
pub trait WakeDetector {
    fn detect(&mut self, samples: &[i16], phrase: &str, sensitivity: Sensitivity) -> Result<bool, String>;
}

pub trait SpeechToText {
    /// The words in one utterance, or an empty string when there are none.
    fn transcribe(&mut self, samples: &[i16]) -> Result<String, String>;
}

pub trait TextToSpeech {
    /// Speaks and returns when done, or soon after `stop` becomes true.
    fn speak(&mut self, text: &str, voice: &str, rate: f32, stop: &std::sync::atomic::AtomicBool)
    -> Result<(), String>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sensitivity {
    Low,
    #[default]
    Medium,
    High,
}

/// Who turns speech into text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Recognizer {
    /// The recorded utterance is sent to Gemini.
    #[default]
    Gemini,
    /// Windows' own recognizer: stays on this computer, less accurate.
    Windows,
}

/// What stops Primus while it is speaking, besides buttons and keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BargeIn {
    #[default]
    WakePhrase,
    /// Any speech. Needs headphones, or Primus hears itself.
    AnySpeech,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VoiceSettings {
    /// Off until the user turns it on: the microphone stays closed.
    pub wake: bool,
    pub phrase: String,
    pub sensitivity: Sensitivity,
    pub microphone: String,
    pub voice: String,
    /// 1.0 is normal speed.
    pub rate: f32,
    /// Replies are read aloud.
    pub spoken: bool,
    /// How long a follow-up may start without the wake phrase. 0 turns it off.
    pub follow_up: u16,
    pub recognizer: Recognizer,
    pub barge_in: BargeIn,
}

pub const DEFAULT_PHRASE: &str = "Hey Primus";

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            wake: false,
            phrase: DEFAULT_PHRASE.into(),
            sensitivity: Sensitivity::Medium,
            microphone: String::new(),
            voice: String::new(),
            rate: 1.0,
            spoken: true,
            follow_up: 8,
            recognizer: Recognizer::Gemini,
            barge_in: BargeIn::WakePhrase,
        }
    }
}

/// Two to four plain words: one word wakes far too easily.
pub fn valid_phrase(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let plain = words.iter().all(|w| w.chars().all(|c| c.is_alphabetic() || c == '\''));
    let joined = words.join(" ");
    ((2..=4).contains(&words.len()) && plain && joined.len() <= 40).then_some(joined)
}

/// A name that is safe on one line of the settings file.
fn one_line(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(120).collect()
}

impl VoiceSettings {
    /// Reads one `name=value` line of the settings file.
    pub fn read(&mut self, name: &str, value: &str) {
        match name {
            "voice_wake" => self.wake = value == "on",
            "voice_phrase" => self.phrase = valid_phrase(value).unwrap_or_else(|| DEFAULT_PHRASE.into()),
            "voice_sensitivity" => {
                self.sensitivity = match value {
                    "low" => Sensitivity::Low,
                    "high" => Sensitivity::High,
                    _ => Sensitivity::Medium,
                }
            }
            "voice_microphone" => self.microphone = one_line(value),
            "voice_name" => self.voice = one_line(value),
            "voice_rate" => self.rate = value.parse().map_or(1.0, clamp_rate),
            "voice_spoken" => self.spoken = value != "off",
            "voice_follow_up" => self.follow_up = value.parse().unwrap_or(8).min(120),
            "voice_recognizer" => {
                self.recognizer = if value == "windows" {
                    Recognizer::Windows
                } else {
                    Recognizer::Gemini
                }
            }
            "voice_barge_in" => {
                self.barge_in = if value == "speech" {
                    BargeIn::AnySpeech
                } else {
                    BargeIn::WakePhrase
                }
            }
            _ => {}
        }
    }

    pub fn serialize(&self) -> String {
        format!(
            "voice_wake={}\nvoice_phrase={}\nvoice_sensitivity={}\nvoice_microphone={}\nvoice_name={}\n\
             voice_rate={}\nvoice_spoken={}\nvoice_follow_up={}\nvoice_recognizer={}\nvoice_barge_in={}\n",
            if self.wake { "on" } else { "off" },
            self.phrase,
            self.sensitivity_name(),
            one_line(&self.microphone),
            one_line(&self.voice),
            self.rate,
            if self.spoken { "on" } else { "off" },
            self.follow_up,
            self.recognizer_name(),
            self.barge_in_name(),
        )
    }

    pub fn sensitivity_name(&self) -> &'static str {
        match self.sensitivity {
            Sensitivity::Low => "low",
            Sensitivity::Medium => "medium",
            Sensitivity::High => "high",
        }
    }

    pub fn recognizer_name(&self) -> &'static str {
        match self.recognizer {
            Recognizer::Gemini => "gemini",
            Recognizer::Windows => "windows",
        }
    }

    pub fn barge_in_name(&self) -> &'static str {
        match self.barge_in {
            BargeIn::WakePhrase => "phrase",
            BargeIn::AnySpeech => "speech",
        }
    }
}

pub fn clamp_rate(rate: f32) -> f32 {
    if rate.is_finite() { rate.clamp(0.5, 2.0) } else { 1.0 }
}

/// A WAV file holding the samples, for providers that take audio files.
pub fn wav(samples: &[i16]) -> Vec<u8> {
    let data = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// The format and samples inside a WAV file, as a synthesizer returns one:
/// `(channels, rate, bits, data)`.
pub fn parse_wav(file: &[u8]) -> Option<(u16, u32, u16, &[u8])> {
    let word = |at: usize| Some(u16::from_le_bytes(file.get(at..at + 2)?.try_into().ok()?));
    let long = |at: usize| Some(u32::from_le_bytes(file.get(at..at + 4)?.try_into().ok()?));
    if file.get(0..4)? != b"RIFF" || file.get(8..12)? != b"WAVE" {
        return None;
    }
    let (mut at, mut format) = (12, None);
    loop {
        let id = file.get(at..at + 4)?;
        let size = long(at + 4)? as usize;
        if id == b"fmt " {
            format = Some((word(at + 10)?, long(at + 12)?, word(at + 22)?));
        } else if id == b"data" {
            let (channels, rate, bits) = format?;
            let end = (at + 8).saturating_add(size).min(file.len());
            return Some((channels, rate, bits, &file[at + 8..end]));
        }
        at = at.checked_add(8 + size + (size & 1))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_the_microphone_is_off_by_default() {
        assert!(!VoiceSettings::default().wake);
        let set = VoiceSettings {
            wake: true,
            phrase: "Okay Primus".into(),
            sensitivity: Sensitivity::High,
            microphone: "USB Mic (2)".into(),
            voice: "Microsoft Zira".into(),
            rate: 1.25,
            spoken: false,
            follow_up: 0,
            recognizer: Recognizer::Windows,
            barge_in: BargeIn::AnySpeech,
        };
        let mut read = VoiceSettings::default();
        for (name, value) in set.serialize().lines().filter_map(|l| l.split_once('=')) {
            read.read(name, value);
        }
        assert_eq!(read, set);
    }

    #[test]
    fn a_wake_phrase_needs_two_plain_words() {
        assert_eq!(valid_phrase("  hey   primus "), Some("hey primus".into()));
        for bad in ["primus", "hey primus 2", "a b c d e", ""] {
            assert_eq!(valid_phrase(bad), None, "{bad}");
        }
        assert_eq!(clamp_rate(f32::NAN), 1.0);
    }

    #[test]
    fn wav_header_describes_the_samples() {
        let file = wav(&[1, -1, 2]);
        assert_eq!(&file[0..4], b"RIFF");
        assert_eq!(&file[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(file[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(file[40..44].try_into().unwrap()), 6);
        assert_eq!(file.len(), 50);
        let (channels, rate, bits, data) = parse_wav(&file).unwrap();
        assert_eq!((channels, rate, bits, data.len()), (1, 16_000, 16, 6));
        assert!(parse_wav(&file[..30]).is_none());
        assert!(parse_wav(b"not a wav at all").is_none());
    }
}
