//! Speech with the voices built into Windows. It runs on this computer.
use std::sync::atomic::{AtomicBool, Ordering};

use windows::{Media::SpeechSynthesis::SpeechSynthesizer, Storage::Streams::DataReader, core::HSTRING};

use crate::voice::{TextToSpeech, clamp_rate, parse_wav};

/// Names of the installed voices.
pub fn voices() -> Vec<String> {
    let Ok(all) = SpeechSynthesizer::AllVoices() else {
        return Vec::new();
    };
    all.into_iter()
        .filter_map(|v| v.DisplayName().ok().map(|n| n.to_string()))
        .collect()
}

#[derive(Default)]
pub struct WindowsVoice;

fn synthesize(text: &str, voice: &str, rate: f32) -> windows::core::Result<Vec<u8>> {
    let synthesizer = SpeechSynthesizer::new()?;
    if !voice.is_empty() {
        // A voice that has been removed falls back to the default one.
        for installed in SpeechSynthesizer::AllVoices()? {
            if installed.DisplayName()? == voice {
                synthesizer.SetVoice(&installed)?;
                break;
            }
        }
    }
    synthesizer.Options()?.SetSpeakingRate(f64::from(clamp_rate(rate)))?;
    let stream = synthesizer.SynthesizeTextToStreamAsync(&HSTRING::from(text))?.join()?;
    let size = u32::try_from(stream.Size()?).unwrap_or(0);
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
    reader.LoadAsync(size)?.join()?;
    let mut file = vec![0; size as usize];
    reader.ReadBytes(&mut file)?;
    Ok(file)
}

impl TextToSpeech for WindowsVoice {
    fn speak(&mut self, text: &str, voice: &str, rate: f32, stop: &AtomicBool) -> Result<(), String> {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let file = synthesize(text, voice, rate).map_err(|_| "No Windows voice could read this.".to_string())?;
        let (channels, hz, bits, data) = parse_wav(&file).ok_or("The Windows voice returned no sound.")?;
        super::audio::play(channels, hz, bits, data, stop)
    }
}
