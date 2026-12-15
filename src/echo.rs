//! The last transmission as it came back from the satellite: recorded from the receiver
//! while transmitting, to be listened to afterwards.

use std::collections::VecDeque;

/// Longest recording kept (s): the end of the transmission.
pub const LENGTH_S: f64 = 10.0;
/// Recorded on after the transmitter went off (s): the signal is still on its way
/// through the queues, up and down.
const TAIL_S: f64 = 0.6;
/// A pause shorter than this (VOX between sentences, CW) does not start a new recording.
const PAUSE_S: f64 = 2.0;

pub struct Echo {
    rate: f64,
    audio: VecDeque<f32>,
    /// Samples since the transmitter was last on.
    since: usize,
    /// Another recording played in its place (a voice message).
    clip: Option<Vec<f32>>,
    /// Place in the recording being played.
    playing: Option<usize>,
}

impl Echo {
    pub fn new(rate: f64) -> Self {
        Self { rate, audio: VecDeque::new(), since: usize::MAX / 2, clip: None, playing: None }
    }

    /// Takes the received audio about to be heard; while the recording plays, replaces it.
    pub fn process(&mut self, on_air: bool, audio: &mut [f32]) {
        if on_air {
            self.playing = None;
            if self.since > (PAUSE_S * self.rate) as usize {
                self.audio.clear();
            }
            self.since = 0;
        } else {
            self.since = self.since.saturating_add(audio.len()).min(usize::MAX / 2);
        }
        if self.since <= (TAIL_S * self.rate) as usize {
            self.audio.extend(audio.iter());
            let excess = self.audio.len().saturating_sub((LENGTH_S * self.rate) as usize);
            self.audio.drain(..excess);
        }
        if let Some(pos) = self.playing.as_mut() {
            for v in audio.iter_mut() {
                *v = self.clip.as_ref().map_or_else(|| self.audio.get(*pos), |c| c.get(*pos)).copied().unwrap_or(0.0);
                *pos += 1;
            }
            if *pos >= self.clip.as_ref().map_or(self.audio.len(), Vec::len) {
                self.playing = None;
            }
        }
    }

    /// Plays something else.
    pub fn play(&mut self, clip: Vec<f32>) {
        self.playing = (!clip.is_empty()).then_some(0);
        self.clip = Some(clip);
    }

    /// Starts playing the recording, or stops it.
    pub fn toggle(&mut self) {
        self.clip = None;
        self.playing = if self.playing.is_some() || self.audio.is_empty() { None } else { Some(0) };
    }

    pub fn playing(&self) -> bool {
        self.playing.is_some()
    }

    /// Length of the recording (s).
    pub fn seconds(&self) -> f64 {
        self.audio.len() as f64 / self.rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 1_000.0;

    fn run(e: &mut Echo, on_air: bool, value: f32, seconds: f64) -> Vec<f32> {
        let mut heard = Vec::new();
        for _ in 0..(seconds * 100.0).round() as usize {
            let mut block = [value; 10];
            e.process(on_air, &mut block);
            heard.extend(block);
        }
        heard
    }

    #[test]
    fn plays_the_transmission_and_its_tail() {
        let mut e = Echo::new(RATE);
        run(&mut e, false, 9.0, 5.0);
        assert_eq!(e.seconds(), 0.0, "nothing is recorded while only receiving");
        e.toggle();
        assert!(!e.playing());
        run(&mut e, true, 0.1, 3.0);
        run(&mut e, false, 0.2, 5.0);
        assert!((e.seconds() - 3.6).abs() < 0.02, "{}", e.seconds());
        e.toggle();
        let heard = run(&mut e, false, 9.0, 4.0);
        assert!(heard[..2_990].iter().all(|&v| v == 0.1));
        assert!(heard[3_010..3_590].iter().all(|&v| v == 0.2));
        assert!(!e.playing() && heard[3_700..].iter().all(|&v| v == 9.0), "then the receiver again");
    }

    #[test]
    fn short_pauses_go_on_and_long_ones_start_over() {
        let mut e = Echo::new(RATE);
        run(&mut e, true, 0.1, 2.0);
        run(&mut e, false, 0.0, 1.0);
        run(&mut e, true, 0.1, 2.0);
        assert!((e.seconds() - 4.6).abs() < 0.02, "{}", e.seconds());
        run(&mut e, false, 0.0, 3.0);
        run(&mut e, true, 0.1, 1.0);
        assert!((e.seconds() - 1.0).abs() < 0.02, "{}", e.seconds());
        // Only the end of a long one is kept.
        run(&mut e, true, 0.1, 20.0);
        assert!((e.seconds() - LENGTH_S).abs() < 0.02);
    }

    #[test]
    fn transmitting_stops_the_playback() {
        let mut e = Echo::new(RATE);
        run(&mut e, true, 0.1, 3.0);
        run(&mut e, false, 0.0, 1.0);
        e.toggle();
        assert!(e.playing());
        run(&mut e, true, 0.3, 0.1);
        assert!(!e.playing());
    }
}
