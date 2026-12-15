//! Recorded voice messages (a CQ, the call sign): recorded from the microphone, kept as
//! WAV files, and sent in place of the microphone.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Messages kept.
pub const SLOTS: usize = 3;
/// Longest message (s).
pub const LONGEST_S: f64 = 30.0;
/// Silence after a message (s): its end is out of the radio's queue before the
/// transmitter goes off.
pub const TAIL_S: f64 = 0.15;
/// Quieter than the loudest part by this counts as silence at the two ends (dB), and
/// this much of it is left (s).
const SILENCE_DB: f32 = 35.0;
const MARGIN_S: f64 = 0.1;

/// What the window and the transmit thread share.
#[derive(Default)]
pub struct Voice {
    /// Being recorded: the microphone as it comes.
    pub recording: Option<Vec<f32>>,
    /// Being sent, and how far it has got.
    pub sending: Option<(Arc<Vec<f32>>, usize)>,
}

impl Voice {
    /// The microphone's audio; stops by itself at the longest length.
    pub fn record(&mut self, chunk: &[f32], rate: f64) {
        if let Some(r) = self.recording.as_mut() {
            let room = ((LONGEST_S * rate) as usize).saturating_sub(r.len());
            r.extend(&chunk[..chunk.len().min(room)]);
        }
    }

    pub fn full(&self, rate: f64) -> bool {
        self.recording.as_ref().is_some_and(|r| r.len() >= (LONGEST_S * rate) as usize)
    }

    pub fn send(&mut self, clip: Arc<Vec<f32>>) {
        self.sending = Some((clip, 0));
    }

    /// The next `n` samples to send, silence after the end; None when done.
    pub fn next(&mut self, n: usize, rate: f64) -> Option<Vec<f32>> {
        let (clip, pos) = self.sending.as_mut()?;
        let out: Vec<f32> = (*pos..*pos + n).map(|i| clip.get(i).copied().unwrap_or(0.0)).collect();
        *pos += n;
        if *pos >= clip.len() + (TAIL_S * rate) as usize {
            self.sending = None;
        }
        Some(out)
    }
}

/// Cuts the silence at both ends; None when there is nothing in it.
pub fn trim(audio: &[f32], rate: f64) -> Option<Vec<f32>> {
    let step = (rate * 0.01) as usize;
    let level = |c: &[f32]| (c.iter().map(|v| v * v).sum::<f32>() / c.len().max(1) as f32).sqrt();
    let levels: Vec<f32> = audio.chunks(step.max(1)).map(level).collect();
    let loudest = levels.iter().copied().fold(0.0, f32::max);
    if loudest < 1e-3 {
        return None;
    }
    let limit = loudest * 10f32.powf(-SILENCE_DB / 20.0);
    let first = levels.iter().position(|l| *l > limit)?;
    let last = levels.iter().rposition(|l| *l > limit)?;
    let margin = (MARGIN_S * rate) as usize;
    let from = (first * step).saturating_sub(margin);
    let to = ((last + 1) * step + margin).min(audio.len());
    Some(audio[from..to].to_vec())
}

/// File of a message (counted from 0).
pub fn path(slot: usize) -> Option<PathBuf> {
    Some(crate::paths::config_dir()?.join(format!("voice-{}.wav", slot + 1)))
}

/// Writes 16-bit mono.
pub fn save(path: &Path, audio: &[f32], rate: f64) -> Result<(), String> {
    let data: Vec<u8> = audio.iter().flat_map(|v| ((v.clamp(-1.0, 1.0) * 32_767.0) as i16).to_le_bytes()).collect();
    let rate = rate as u32;
    let mut out = Vec::with_capacity(data.len() + 44);
    out.extend(b"RIFF");
    out.extend((data.len() as u32 + 36).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(rate.to_le_bytes());
    out.extend((rate * 2).to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(path, out).map_err(|e| format!("{}: {e}", path.display()))
}

/// Reads a 16-bit PCM WAV (the first channel), brought to `rate`.
pub fn load(path: &Path, rate: f64) -> Option<Vec<f32>> {
    parse(&std::fs::read(path).ok()?, rate)
}

fn parse(b: &[u8], rate: f64) -> Option<Vec<f32>> {
    if b.get(..4)? != b"RIFF" || b.get(8..12)? != b"WAVE" {
        return None;
    }
    let u32_at = |i: usize| Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let u16_at = |i: usize| Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?));
    let mut at = 12;
    let mut format = None;
    loop {
        let (name, len) = (b.get(at..at + 4)?, u32_at(at + 4)? as usize);
        let body = at + 8;
        if name == b"fmt " {
            if u16_at(body)? != 1 || u16_at(body + 14)? != 16 {
                return None;
            }
            format = Some((u16_at(body + 2)?.max(1) as usize, u32_at(body + 4)? as f64));
        } else if name == b"data" {
            let (channels, from) = format?;
            let data = &b[body..body.saturating_add(len).min(b.len())];
            let x: Vec<f32> = data.chunks_exact(2 * channels).map(|s| i16::from_le_bytes([s[0], s[1]]) as f32 / 32_768.0).collect();
            let count = ((x.len() as f64 * rate / from.max(1.0)) as usize).min((LONGEST_S * rate) as usize);
            return Some(
                (0..count)
                    .map(|i| {
                        let p = i as f64 * from / rate;
                        let (k, f) = (p as usize, p.fract() as f32);
                        let a = x.get(k).copied().unwrap_or(0.0);
                        a + (x.get(k + 1).copied().unwrap_or(a) - a) * f
                    })
                    .collect(),
            );
        }
        at = body.checked_add(len)?.checked_add(len & 1)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48_000.0;

    fn tone(seconds: f64) -> Vec<f32> {
        (0..(seconds * RATE) as usize).map(|i| 0.5 * (i as f32 * 0.13).sin()).collect()
    }

    #[test]
    fn silence_is_cut() {
        let mut x = vec![0.0001; 48_000];
        x.extend(tone(1.0));
        x.extend(vec![0.0001; 96_000]);
        let y = trim(&x, RATE).unwrap();
        assert!((y.len() as f64 / RATE - 1.2).abs() < 0.03, "{}", y.len());
        assert_eq!(trim(&vec![0.0001; 48_000], RATE), None);
        assert_eq!(trim(&[], RATE), None);
    }

    #[test]
    fn files_read_back() {
        let p = std::env::temp_dir().join(format!("qoall-voice-{}.wav", std::process::id()));
        let x = tone(0.5);
        save(&p, &x, RATE).unwrap();
        let y = load(&p, RATE).unwrap();
        assert!(x.len() == y.len() && x.iter().zip(&y).all(|(a, b)| (a - b).abs() < 1e-3));
        assert_eq!(load(&p, 24_000.0).unwrap().len(), x.len() / 2);
        let bytes = std::fs::read(&p).unwrap();
        // Cut anywhere, it is read as far as it goes or refused.
        for n in 0..60 {
            let _ = parse(&bytes[..n], RATE);
        }
        assert_eq!(parse(b"RIFF\0\0\0\0WAVEdata\xff\xff\xff\xff", RATE), None);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn sent_to_its_end_and_a_little_silence() {
        let mut v = Voice::default();
        assert_eq!(v.next(960, RATE), None);
        v.send(Arc::new(tone(0.1)));
        let mut sent = Vec::new();
        while let Some(x) = v.next(960, RATE) {
            sent.extend(x);
        }
        assert!((sent.len() as f64 / RATE - 0.25).abs() < 0.021);
        assert!(sent[4_800..].iter().all(|v| *v == 0.0));
    }

    #[test]
    fn recording_has_an_end() {
        let mut v = Voice::default();
        v.record(&[0.1; 100], RATE);
        assert!(v.recording.is_none());
        v.recording = Some(Vec::new());
        for _ in 0..40 {
            v.record(&vec![0.1; 48_000], RATE);
        }
        assert!(v.full(RATE));
        assert_eq!(v.recording.unwrap().len(), 30 * 48_000);
    }
}
