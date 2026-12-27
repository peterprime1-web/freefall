//! Microphone capture and playback with the waveform API: it converts to the
//! format asked for and works with every Windows microphone.
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::*;

use crate::voice::{Microphone, MicrophoneSource, RATE};

/// 50 ms of 16 kHz sound per buffer.
const BUFFER: usize = RATE as usize / 20;
const BUFFERS: usize = 8;

fn format(channels: u16, rate: u32, bits: u16) -> WAVEFORMATEX {
    let block = channels * bits / 8;
    WAVEFORMATEX {
        wFormatTag: 1, // PCM
        nChannels: channels,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}

/// Names of the microphones, in device order.
pub fn devices() -> Vec<String> {
    // SAFETY: a plain query.
    let count = unsafe { waveInGetNumDevs() };
    (0..count)
        .filter_map(|id| {
            let mut caps = WAVEINCAPSW::default();
            // SAFETY: caps is sized and lives for the call.
            let code = unsafe { waveInGetDevCapsW(id as usize, &mut caps, size_of::<WAVEINCAPSW>() as u32) };
            let name = caps.szPname;
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            (code == 0).then(|| String::from_utf16_lossy(&name[..end]))
        })
        .collect()
}

struct Input {
    handle: HWAVEIN,
    /// Boxed: Windows keeps these addresses while recording.
    headers: Box<[WAVEHDR; BUFFERS]>,
    /// Never resized, so the buffers stay where they are.
    data: Vec<[i16; BUFFER]>,
    next: usize,
}

impl Drop for Input {
    fn drop(&mut self) {
        // SAFETY: reset returns every buffer before they are unprepared and freed.
        unsafe {
            waveInReset(self.handle);
            for header in self.headers.iter_mut() {
                waveInUnprepareHeader(self.handle, header, size_of::<WAVEHDR>() as u32);
            }
            waveInClose(self.handle);
        }
    }
}

impl Microphone for Input {
    fn read(&mut self) -> Result<Vec<i16>, String> {
        let until = Instant::now() + Duration::from_millis(100);
        let mut out = Vec::new();
        loop {
            // Buffers come back in the order they were queued.
            while self.headers[self.next].dwFlags & WHDR_DONE != 0 {
                let i = self.next;
                let samples = (self.headers[i].dwBytesRecorded as usize / 2).min(BUFFER);
                out.extend_from_slice(&self.data[i][..samples]);
                self.headers[i].dwFlags &= !WHDR_DONE;
                self.headers[i].dwBytesRecorded = 0;
                // SAFETY: a prepared header that Windows has handed back.
                let code = unsafe { waveInAddBuffer(self.handle, &mut self.headers[i], size_of::<WAVEHDR>() as u32) };
                if code != 0 {
                    return Err("the microphone was disconnected".into());
                }
                self.next = (i + 1) % BUFFERS;
            }
            if !out.is_empty() || Instant::now() >= until {
                return Ok(out);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

pub struct Microphones;

impl MicrophoneSource for Microphones {
    fn open(&mut self, device: &str) -> Result<Box<dyn Microphone>, String> {
        let id = if device.is_empty() {
            WAVE_MAPPER
        } else {
            // A chosen microphone is never swapped for another one.
            devices()
                .iter()
                .position(|name| name == device)
                .ok_or_else(|| format!("{device} is not connected"))? as u32
        };
        let failed = "Windows would not open it. Check Settings > Privacy & security > Microphone.";
        let wanted = format(1, RATE, 16);
        let mut handle = HWAVEIN::default();
        // SAFETY: the format lives for the call; no callback is used.
        let code = unsafe { waveInOpen(Some(&mut handle), id, &wanted, None, None, CALLBACK_NULL) };
        if code != 0 {
            return Err(failed.into());
        }
        let mut input = Input {
            handle,
            headers: Box::default(),
            data: vec![[0i16; BUFFER]; BUFFERS],
            next: 0,
        };
        for i in 0..BUFFERS {
            input.headers[i].lpData = windows::core::PSTR(input.data[i].as_mut_ptr().cast());
            input.headers[i].dwBufferLength = (BUFFER * 2) as u32;
            // SAFETY: header and buffer are heap allocations owned by `input`.
            unsafe {
                if waveInPrepareHeader(handle, &mut input.headers[i], size_of::<WAVEHDR>() as u32) != 0
                    || waveInAddBuffer(handle, &mut input.headers[i], size_of::<WAVEHDR>() as u32) != 0
                {
                    return Err(failed.into());
                }
            }
        }
        // SAFETY: an open device.
        if unsafe { waveInStart(handle) } != 0 {
            return Err(failed.into());
        }
        Ok(Box::new(input))
    }
}

/// Plays PCM on the default speakers until it ends or `stop` is set.
pub fn play(channels: u16, rate: u32, bits: u16, data: &[u8], stop: &AtomicBool) -> Result<(), String> {
    if data.is_empty() || stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    let failed = "Windows could not play the sound. Check the speakers.";
    let wanted = format(channels, rate, bits);
    let mut copy = data.to_vec();
    let mut header = Box::new(WAVEHDR {
        lpData: windows::core::PSTR(copy.as_mut_ptr()),
        dwBufferLength: u32::try_from(copy.len()).map_err(|_| failed)?,
        ..Default::default()
    });
    let size = size_of::<WAVEHDR>() as u32;
    let mut handle = HWAVEOUT::default();
    // SAFETY: the header and data outlive playback: reset and unprepare come
    // before either is dropped.
    unsafe {
        if waveOutOpen(Some(&mut handle), WAVE_MAPPER, &wanted, None, None, CALLBACK_NULL) != 0 {
            return Err(failed.into());
        }
        let started = waveOutPrepareHeader(handle, header.as_mut(), size) == 0
            && waveOutWrite(handle, header.as_mut(), size) == 0;
        // A device that vanishes must not leave this waiting for ever.
        let bytes_per_second = u64::from(wanted.nAvgBytesPerSec.max(1));
        let until = Instant::now() + Duration::from_secs(copy.len() as u64 / bytes_per_second + 5);
        while started
            && std::ptr::addr_of!(header.dwFlags).read_unaligned() & WHDR_DONE == 0
            && !stop.load(Ordering::SeqCst)
            && Instant::now() < until
        {
            thread::sleep(Duration::from_millis(15));
        }
        waveOutReset(handle);
        waveOutUnprepareHeader(handle, header.as_mut(), size);
        waveOutClose(handle);
        if started { Ok(()) } else { Err(failed.into()) }
    }
}
