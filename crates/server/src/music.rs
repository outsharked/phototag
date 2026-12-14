//! Is a recording music rather than someone talking? Whisper would happily transcribe an album's
//! lyrics, so audio files are checked before they are sent to it.
//!
//! YAMNet (a small sound classifier, see `models/README.md`) scores half-second steps of up to a
//! minute sampled across the recording, on the CPU. [`is_music`] holds when at least half the
//! steps sound like music and under 40% like speech, so a programme with music under the talking
//! is still transcribed. On a home library (127 songs and concert tracks, 125 other recordings) that
//! skipped 119 of the songs and no voicemail, voice note or speech.

use std::f32::consts::PI;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use tract_onnx::prelude::*;

const RATE: usize = 16_000;
/// Sampled from the recording: this many clips, evenly spread, of this many seconds.
const CLIPS: usize = 6;
const CLIP_SECONDS: usize = 10;

// YAMNet's input (tensorflow/models research/audioset/yamnet, features.py and params.py).
const WINDOW: usize = 400;
const HOP: usize = 160;
const FFT: usize = 512;
const BINS: usize = FFT / 2 + 1;
const BANDS: usize = 64;
const PATCH_FRAMES: usize = 96;
const PATCH_HOP: usize = 48;

// Positions in yamnet_class_map.csv.
/// Speech; Child speech; Conversation; Narration, monologue.
const SPEECH: std::ops::Range<usize> = 0..4;
const MUSIC: usize = 132;
/// A step counts as music or speech from this score.
const HEARD: f32 = 0.3;

/// What was heard, as shares of the sampled steps (0 to 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Heard {
    pub music: f32,
    pub speech: f32,
}

impl Heard {
    pub fn is_music(&self) -> bool {
        self.music >= 0.5 && self.speech < 0.4
    }
}

type Model = Arc<TypedRunnableModel>;

fn model() -> Result<&'static Model> {
    static MODEL: OnceLock<Result<Model, String>> = OnceLock::new();
    MODEL
        .get_or_init(|| load().map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow::anyhow!("loading the music model: {e}"))
}

fn load() -> Result<Model> {
    let bytes = include_bytes!("../models/yamnet.fp16.onnx");
    tract_onnx::onnx()
        .model_for_read(&mut &bytes[..])?
        .with_input_fact(0, f32::fact([1, PATCH_FRAMES, BANDS]).into())?
        .into_optimized()?
        .into_runnable()
}

/// Listens to a 16 kHz mono 16-bit WAV. Takes up to a second or two of CPU: call it off the async
/// threads.
pub fn listen(wav: &[u8]) -> Result<Heard> {
    let samples = pcm(wav).context("no sound data in the WAV")?;
    let model = model()?;
    let (mut steps, mut music, mut speech) = (0u32, 0u32, 0u32);
    for clip in clips(samples.len() / 2) {
        let clip: Vec<f32> = samples[clip.start * 2..clip.end * 2]
            .as_chunks()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b) as f32 / 32768.0)
            .collect();
        for patch in patches(&clip) {
            let input = Tensor::from_shape(&[1, PATCH_FRAMES, BANDS], &patch)?;
            let out = model.run(tvec!(input.into()))?;
            let scores = out[0].to_plain_array_view::<f32>()?;
            let scores = scores.as_slice().context("the music model's output")?;
            steps += 1;
            music += (scores[MUSIC] > HEARD) as u32;
            speech += scores[SPEECH].iter().any(|s| *s > HEARD) as u32;
        }
    }
    let share = |n: u32| n as f32 / steps.max(1) as f32;
    Ok(Heard {
        music: share(music),
        speech: share(speech),
    })
}

/// The contents of the WAV's `data` chunk.
fn pcm(wav: &[u8]) -> Option<&[u8]> {
    let mut at = 12; // past "RIFF", the size and "WAVE"
    loop {
        let head = wav.get(at..at + 8)?;
        let size = u32::from_le_bytes(head[4..8].try_into().ok()?) as usize;
        let body = at + 8;
        if &head[..4] == b"data" {
            // A WAV written to a pipe has no real size here.
            return wav.get(body..body.saturating_add(size).min(wav.len()));
        }
        at = body.checked_add(size)?.checked_add(size % 2)?;
    }
}

/// The sample ranges to listen to: all of a short recording, else [`CLIPS`] spread over it.
fn clips(len: usize) -> Vec<std::ops::Range<usize>> {
    let clip = CLIP_SECONDS * RATE;
    if len <= CLIPS * clip {
        return std::iter::once(0..len).collect();
    }
    (0..CLIPS)
        .map(|i| {
            let middle = len * (2 * i + 1) / (2 * CLIPS);
            middle - clip / 2..middle + clip / 2
        })
        .collect()
}

/// YAMNet's log-mel patches: 0.96 s each, every 0.48 s.
fn patches(samples: &[f32]) -> Vec<Vec<f32>> {
    // Padded to one patch at least, then to a whole number of patch steps, as upstream does.
    let first = WINDOW + (PATCH_FRAMES - 1) * HOP;
    let step = PATCH_HOP * HOP;
    let beyond = samples.len().saturating_sub(first).div_ceil(step);
    let mut padded = samples.to_vec();
    padded.resize(first + beyond * step, 0.0);

    let fft = realfft::RealFftPlanner::<f32>::new().plan_fft_forward(FFT);
    let (mut input, mut spectrum) = (fft.make_input_vec(), fft.make_output_vec());
    let hann: Vec<f32> = (0..WINDOW)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / WINDOW as f32).cos())
        .collect();
    let mel = mel_weights();
    let mut frames: Vec<[f32; BANDS]> = Vec::new();
    for frame in padded.windows(WINDOW).step_by(HOP) {
        input.fill(0.0);
        for ((x, s), w) in input.iter_mut().zip(frame).zip(&hann) {
            *x = s * w;
        }
        fft.process(&mut input, &mut spectrum)
            .expect("buffers made by the planner fit");
        let mut bands = [0.0; BANDS];
        for (band, weights) in bands.iter_mut().zip(&mel) {
            let energy: f32 = spectrum
                .iter()
                .zip(weights)
                .map(|(c, w)| c.norm() * w)
                .sum();
            *band = (energy + 0.001).ln();
        }
        frames.push(bands);
    }
    frames
        .windows(PATCH_FRAMES)
        .step_by(PATCH_HOP)
        .map(|p| p.iter().flatten().copied().collect())
        .collect()
}

/// Triangular filters on the HTK mel scale, 125 to 7500 Hz (`tf.signal.linear_to_mel_weight_matrix`).
fn mel_weights() -> Vec<[f32; BINS]> {
    let mel = |hz: f64| 1127.0 * (1.0 + hz / 700.0).ln();
    let (low, high) = (mel(125.0), mel(7500.0));
    let edge = |i: usize| low + (high - low) * i as f64 / (BANDS + 1) as f64;
    (0..BANDS)
        .map(|b| {
            let (l, c, r) = (edge(b), edge(b + 1), edge(b + 2));
            let mut w = [0.0; BINS];
            // Bin 0 (DC) is left out, as upstream does.
            for (bin, w) in w.iter_mut().enumerate().skip(1) {
                let m = mel(bin as f64 * RATE as f64 / FFT as f64);
                *w = ((m - l) / (c - l)).min((r - m) / (r - c)).max(0.0) as f32;
            }
            w
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(samples: &[f32]) -> Vec<u8> {
        let mut v = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        v.extend([0; 16]);
        v.extend(b"LIST\x03\0\0\0abc\0"); // an odd-sized chunk is padded
        v.extend(b"data");
        v.extend(u32::MAX.to_le_bytes()); // as written to a pipe
        for s in samples {
            v.extend(((s * 32767.0) as i16).to_le_bytes());
        }
        v
    }

    /// Plucked strings (Karplus-Strong) playing chords.
    fn strum(seconds: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; seconds * RATE];
        let chords = [[110.0, 164.8, 220.0, 277.2], [146.8, 220.0, 293.7, 370.0]];
        let mut seed = 1u32;
        for (beat, start) in (0..out.len()).step_by(RATE / 2).enumerate() {
            for (i, hz) in chords[beat / 4 % 2].iter().enumerate() {
                let mut string: Vec<f32> = (0..(RATE as f32 / hz) as usize)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        (seed >> 16) as f32 / 32768.0 - 1.0
                    })
                    .collect();
                for (t, o) in out[start..].iter_mut().skip(i * 300).take(RATE).enumerate() {
                    let n = string.len();
                    *o += 0.15 * string[t % n];
                    string[t % n] = 0.498 * (string[t % n] + string[(t + 1) % n]);
                }
            }
        }
        out
    }

    #[test]
    fn plucked_chords_are_music() {
        let heard = listen(&wav(&strum(12))).unwrap();
        assert!(heard.is_music(), "{heard:?}");
    }

    #[test]
    fn a_speech_is_not_music() {
        let heard = listen(include_bytes!("../tests/data/jfk.wav")).unwrap();
        assert!(heard.speech > 0.8 && !heard.is_music(), "{heard:?}");
    }

    #[test]
    fn silence_and_nothing_are_not_music() {
        for n in [0, 100, 5 * RATE] {
            let heard = listen(&wav(&vec![0.0; n])).unwrap();
            assert!(!heard.is_music(), "{n} samples: {heard:?}");
        }
        assert!(listen(b"RIFF\0\0\0\0WAVEfmt ").is_err());
    }

    #[test]
    fn long_recordings_are_sampled_across_their_length() {
        assert_eq!(clips(60 * RATE), vec![(0..60 * RATE)]);
        let c = clips(600 * RATE);
        assert_eq!(c.len(), 6);
        assert_eq!(c[0], 45 * RATE..55 * RATE);
        assert_eq!(c[5], 545 * RATE..555 * RATE);
        let just_over = clips(60 * RATE + 1);
        assert!(just_over[5].end <= 60 * RATE + 1);
    }
}
