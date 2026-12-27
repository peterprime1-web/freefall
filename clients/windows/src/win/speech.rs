//! The speech recognizer built into Windows (SAPI), fed one utterance at a
//! time from memory. It runs on this computer.
use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Media::{Audio::WAVEFORMATEX, Speech::*},
        System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree},
        UI::Shell::SHCreateMemStream,
    },
    core::{GUID, HSTRING, Interface, PCWSTR, PWSTR},
};

use crate::voice::{RATE, Sensitivity, SpeechToText, WakeDetector, commands};

const WAVE_FORMAT: GUID = GUID::from_u128(0xc31adbae_527f_4ff5_a230_f62bb61ff70c);
const MISSING: &str = "Windows speech recognition is not available. Add the speech feature for an English language in Settings > Time & language.";
/// Matches any words after the phrase (SAPI's `SPRULETRANS_WILDCARD`).
const ANY_WORDS: SPSTATEHANDLE = SPSTATEHANDLE(usize::MAX as *mut _);

struct Heard {
    text: String,
    /// -1 low, 0 normal, 1 high.
    confidence: i8,
}

enum Grammar<'a> {
    Phrase(&'a str),
    Dictation,
}

fn missing(_: windows::core::Error) -> String {
    MISSING.into()
}

/// Runs the samples through a recognizer and returns what it recognized.
fn recognize(recognizer: &ISpRecognizer, samples: &[i16], grammar: Grammar) -> Result<Vec<Heard>, String> {
    let mut bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    // Silence at the end lets the engine finish its last word.
    bytes.resize(bytes.len() + RATE as usize, 0);
    let format = WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: 1,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // SAFETY: COM calls on the thread that created the recognizer; every
    // string and structure passed outlives its call.
    unsafe {
        let memory = SHCreateMemStream(Some(&bytes)).ok_or(MISSING)?;
        let stream: ISpStream = CoCreateInstance(&SpStream, None, CLSCTX_ALL).map_err(missing)?;
        stream.SetBaseStream(&memory, &WAVE_FORMAT, &format).map_err(missing)?;

        // The input is set while recognition is stopped.
        recognizer.SetRecoState(SPRST_INACTIVE).map_err(missing)?;
        recognizer.SetInput(&stream, true).map_err(missing)?;
        let mut status = SPRECOGNIZERSTATUS::default();
        recognizer.GetStatus(&mut status).map_err(missing)?;
        let language = if status.cLangIDs > 0 { status.aLangID[0] } else { 0x409 };

        let context = recognizer.CreateRecoContext().map_err(missing)?;
        context.SetNotifyWin32Event().map_err(missing)?;
        let bit = |e: SPEVENTENUM| 1u64 << e.0;
        let wanted = bit(SPEI_RECOGNITION) | bit(SPEI_END_SR_STREAM) | bit(SPEI_RESERVED1) | bit(SPEI_RESERVED2);
        context.SetInterest(wanted, wanted).map_err(missing)?;
        let rules = context.CreateGrammar(1).map_err(missing)?;
        match grammar {
            Grammar::Phrase(phrase) => {
                rules.ResetGrammar(language).map_err(missing)?;
                let mut start = SPSTATEHANDLE::default();
                rules
                    .GetRule(
                        &HSTRING::from("wake"),
                        0,
                        (SPRAF_TopLevel.0 | SPRAF_Active.0) as u32,
                        true,
                        &mut start,
                    )
                    .map_err(missing)?;
                let mut after = SPSTATEHANDLE::default();
                rules.CreateNewState(start, &mut after).map_err(missing)?;
                let end = SPSTATEHANDLE::default();
                rules
                    .AddWordTransition(
                        start,
                        after,
                        &HSTRING::from(phrase),
                        &HSTRING::from(" "),
                        SPWT_LEXICAL,
                        1.0,
                        std::ptr::null(),
                    )
                    .map_err(missing)?;
                // The phrase alone, or the phrase and then anything.
                rules
                    .AddWordTransition(
                        after,
                        end,
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SPWT_LEXICAL,
                        1.0,
                        std::ptr::null(),
                    )
                    .map_err(missing)?;
                rules
                    .AddRuleTransition(after, end, ANY_WORDS, 1.0, std::ptr::null())
                    .map_err(missing)?;
                rules.Commit(0).map_err(missing)?;
                rules
                    .SetRuleState(PCWSTR::null(), std::ptr::null_mut(), SPRS_ACTIVE)
                    .map_err(missing)?;
            }
            Grammar::Dictation => {
                rules.LoadDictation(PCWSTR::null(), SPLO_STATIC).map_err(missing)?;
                rules.SetDictationState(SPRS_ACTIVE).map_err(missing)?;
            }
        }

        recognizer.SetRecoState(SPRST_ACTIVE).map_err(missing)?;

        let mut heard = Vec::new();
        let until = Instant::now() + Duration::from_secs(20);
        'listening: while Instant::now() < until {
            let _ = context.WaitForNotifyEvent(200);
            loop {
                let mut event = SPEVENT::default();
                let mut fetched = 0;
                if context.GetEvents(1, &mut event, &mut fetched).is_err() || fetched == 0 {
                    break;
                }
                let id = event._bitfield & 0xFFFF;
                if id == SPEI_END_SR_STREAM.0 {
                    break 'listening;
                }
                if id == SPEI_RECOGNITION.0 && event.lParam.0 != 0 {
                    // The event owns one reference, released when this drops.
                    let result = ISpRecoResult::from_raw(event.lParam.0 as *mut _);
                    heard.extend(read(&result));
                }
            }
        }
        let _ = recognizer.SetRecoState(SPRST_INACTIVE);
        // Lets go of this utterance's memory.
        let _ = recognizer.SetInput(None::<&windows::core::IUnknown>, true);
        Ok(heard)
    }
}

/// SAFETY: `result` must be a live recognition result.
unsafe fn read(result: &ISpRecoResult) -> Option<Heard> {
    // SAFETY: both allocations are read, copied and freed once.
    unsafe {
        let phrase = result.GetPhrase().ok()?;
        let confidence = phrase.as_ref().map_or(-1, |p| p.Base.Rule.Confidence);
        CoTaskMemFree(Some(phrase.cast()));
        let mut text = PWSTR::null();
        result.GetText(u32::MAX, u32::MAX, true, &mut text, None).ok()?;
        let words = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0.cast()));
        Some(Heard {
            text: words,
            confidence,
        })
    }
}

/// The recognizer, created on first use and kept.
#[derive(Default)]
pub struct WindowsSpeech {
    recognizer: Option<ISpRecognizer>,
}

impl WindowsSpeech {
    fn recognize(&mut self, samples: &[i16], grammar: Grammar) -> Result<Vec<Heard>, String> {
        let result = recognize(&self.recognizer()?, samples, grammar);
        if result.is_err() {
            // A recognizer that failed is replaced next time.
            self.recognizer = None;
        }
        result
    }

    fn recognizer(&mut self) -> Result<ISpRecognizer, String> {
        if let Some(r) = &self.recognizer {
            return Ok(r.clone());
        }
        // SAFETY: COM is initialized on this thread.
        let made: ISpRecognizer =
            unsafe { CoCreateInstance(&SpInprocRecognizer, None, CLSCTX_ALL) }.map_err(missing)?;
        self.recognizer = Some(made.clone());
        Ok(made)
    }
}

impl WakeDetector for WindowsSpeech {
    fn detect(&mut self, samples: &[i16], phrase: &str, sensitivity: Sensitivity) -> Result<bool, String> {
        let least = match sensitivity {
            Sensitivity::Low => 1,
            Sensitivity::Medium => 0,
            Sensitivity::High => -1,
        };
        let heard = self.recognize(samples, Grammar::Phrase(phrase))?;
        // The words must start with the phrase, not just sound like anything.
        Ok(heard
            .iter()
            .any(|h| h.confidence >= least && commands::after_wake(&h.text, phrase) != h.text.trim()))
    }
}

impl SpeechToText for WindowsSpeech {
    fn transcribe(&mut self, samples: &[i16]) -> Result<String, String> {
        let heard = self.recognize(samples, Grammar::Dictation)?;
        Ok(heard.iter().map(|h| h.text.as_str()).collect::<Vec<_>>().join(" "))
    }
}
