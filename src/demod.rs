//! Analog demodulation: from the wideband IQ stream to audio at the sound card's rate.
//!
//! Chain: shift the listening frequency to zero → half-band decimators down to a rate
//! that suits the mode → channel filter → demodulator → audio filter → resampler.
//! Every filter only computes the samples it keeps, so even 20 MS/s fits on one core.

use std::f64::consts::PI;
use std::ops::{Add, Mul};

use num_complex::Complex;

/// Values a filter can work on.
pub trait Sample: Copy + Default + Add<Output = Self> + Mul<f32, Output = Self> {}
impl Sample for f32 {}
impl Sample for Complex<f32> {}

/// Windowed-sinc low-pass filter (Blackman window, unity gain at DC). `cutoff` is in
/// cycles per sample (0..0.5); `taps` is made odd.
pub fn lowpass(cutoff: f64, taps: usize) -> Vec<f32> {
    let n = taps | 1;
    let mid = (n / 2) as f64;
    let mut h: Vec<f64> = (0..n)
        .map(|i| {
            let k = i as f64 - mid;
            let sinc = if k == 0.0 { 2.0 * cutoff } else { (2.0 * PI * cutoff * k).sin() / (PI * k) };
            // Window over n + 2 points without its zero ends, so no tap is wasted.
            let x = 2.0 * PI * (i + 1) as f64 / (n + 1) as f64;
            sinc * (0.42 - 0.5 * x.cos() + 0.08 * (2.0 * x).cos())
        })
        .collect();
    let sum: f64 = h.iter().sum();
    h.iter_mut().for_each(|v| *v /= sum);
    h.into_iter().map(|v| v as f32).collect()
}

/// Number of taps for a Blackman low-pass with the given transition width (Hz).
pub fn taps_for(rate: f64, transition: f64, max: usize) -> usize {
    ((5.5 * rate / transition.max(1.0)) as usize).clamp(15, max) | 1
}

/// FIR filter that keeps one output in `factor`. Zero taps (half-band filters have every
/// other one zero) are skipped.
pub struct FirDecimator<T: Sample> {
    taps: Vec<(usize, f32)>,
    len: usize,
    factor: usize,
    buf: Vec<T>,
    /// Start of the next output's window within `buf`.
    next: usize,
}

impl<T: Sample> FirDecimator<T> {
    pub fn new(taps: &[f32], factor: usize) -> Self {
        let sparse = taps.iter().copied().enumerate().filter(|(_, t)| t.abs() > 1e-9).collect();
        Self { taps: sparse, len: taps.len(), factor: factor.max(1), buf: vec![T::default(); taps.len() - 1], next: 0 }
    }

    pub fn process(&mut self, input: &[T], out: &mut Vec<T>) {
        self.buf.extend_from_slice(input);
        let mut i = self.next;
        while i + self.len <= self.buf.len() {
            let window = &self.buf[i..i + self.len];
            let mut acc = T::default();
            for &(k, t) in &self.taps {
                acc = acc + window[k] * t;
            }
            out.push(acc);
            i += self.factor;
        }
        let drop = i.min(self.buf.len());
        self.buf.drain(..drop);
        self.next = i - drop;
    }
}

/// Decimate-by-2 half-band filter: passes up to ~0.26 of the output rate cleanly.
pub fn halfband<T: Sample>() -> FirDecimator<T> {
    FirDecimator::new(&lowpass(0.25, 23), 2)
}

/// Complex oscillator that shifts a signal by a frequency.
pub struct Mixer {
    phase: Complex<f64>,
    step: Complex<f64>,
    hz: f64,
    rate: f64,
    count: u32,
}

impl Mixer {
    pub fn new(hz: f64, rate: f64) -> Self {
        let mut m = Self { phase: Complex::new(1.0, 0.0), step: Complex::new(1.0, 0.0), hz: f64::NAN, rate, count: 0 };
        m.set(hz);
        m
    }

    /// Changes the shift keeping the phase continuous.
    pub fn set(&mut self, hz: f64) {
        if hz != self.hz {
            self.hz = hz;
            self.step = Complex::from_polar(1.0, 2.0 * PI * hz / self.rate);
        }
    }

    pub fn next(&mut self) -> Complex<f32> {
        let p = self.phase;
        self.phase *= self.step;
        self.count += 1;
        if self.count == 4096 {
            self.count = 0;
            self.phase /= self.phase.norm();
        }
        Complex::new(p.re as f32, p.im as f32)
    }

    pub fn mix(&mut self, samples: &mut [Complex<f32>]) {
        for s in samples {
            *s *= self.next();
        }
    }
}

/// Demodulation modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Usb,
    Lsb,
    Cw,
}

/// Pitch of a CW signal tuned exactly (Hz).
pub const CW_TONE: f64 = 700.0;

/// Lowest audio frequency passed in SSB (Hz).
const SSB_LOW: f64 = 300.0;

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Usb, Mode::Lsb, Mode::Cw];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Usb => "USB",
            Mode::Lsb => "LSB",
            Mode::Cw => "CW",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name().eq_ignore_ascii_case(name.trim()))
    }

    /// Lowest working rate of the channel: the half-band chain stops between this and
    /// twice this, keeping the passband inside the half-bands' clean region.
    fn channel_rate(self) -> f64 {
        16e3
    }

    /// Default filter width (Hz).
    pub fn default_bandwidth(self) -> f64 {
        match self {
            Mode::Usb | Mode::Lsb => 2.4e3,
            Mode::Cw => 500.0,
        }
    }

    pub fn bandwidth_range(self) -> (f64, f64) {
        match self {
            Mode::Usb | Mode::Lsb => (1e3, 3.6e3),
            Mode::Cw => (100.0, 1.5e3),
        }
    }

    /// Mouse wheel step suited to the mode (Hz).
    pub fn default_step(self) -> f64 {
        // Fine enough to correct an SSB voice's pitch by ear (Shift gives 100 Hz).
        10.0
    }

    /// Received band relative to the listening frequency (Hz): (low, high).
    pub fn passband(self, bandwidth: f64) -> (f64, f64) {
        match self {
            Mode::Usb => (SSB_LOW, SSB_LOW + bandwidth),
            Mode::Lsb => (-SSB_LOW - bandwidth, -SSB_LOW),
            _ => (-bandwidth / 2.0, bandwidth / 2.0),
        }
    }
}

/// How fast the automatic gain comes back up after a strong signal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgcSpeed {
    Fast,
    #[default]
    Medium,
    Slow,
}

impl AgcSpeed {
    pub const ALL: [AgcSpeed; 3] = [AgcSpeed::Fast, AgcSpeed::Medium, AgcSpeed::Slow];

    pub fn name(self) -> &'static str {
        match self {
            AgcSpeed::Fast => "fast",
            AgcSpeed::Medium => "medium",
            AgcSpeed::Slow => "slow",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.name() == name)
    }

    /// Time in which the held level halves (s).
    fn half_life(self) -> f64 {
        match self {
            AgcSpeed::Fast => 0.1,
            AgcSpeed::Medium => 0.4,
            AgcSpeed::Slow => 1.5,
        }
    }
}

/// Automatic gain for SSB and CW: fast attack, adjustable decay.
struct Agc {
    peak: f32,
    attack: f32,
    decay: f32,
}

impl Agc {
    fn new(rate: f64) -> Self {
        Self { peak: 1e-3, attack: (1.0 - (-1.0 / (0.002 * rate)).exp()) as f32, decay: Self::decay(rate, AgcSpeed::default()) }
    }

    fn decay(rate: f64, speed: AgcSpeed) -> f32 {
        0.5f64.powf(1.0 / (speed.half_life() * rate)) as f32
    }

    fn apply(&mut self, x: f32) -> f32 {
        let env = x.abs();
        if env > self.peak {
            self.peak += (env - self.peak) * self.attack;
        } else {
            self.peak = (self.peak * self.decay).max(1e-7);
        }
        (x * 0.3 / self.peak).clamp(-1.0, 1.0)
    }
}

/// Linear-interpolating resampler; the ratio may be nudged while running (to follow the
/// sound card's clock).
struct Resampler {
    /// Position of the next output between `prev` (0) and the current input (1).
    pos: f64,
    prev: f32,
}

impl Resampler {
    fn process(&mut self, input: &[f32], step: f64, out: &mut Vec<f32>) {
        for &x in input {
            while self.pos < 1.0 {
                out.push(self.prev + (x - self.prev) * self.pos as f32);
                self.pos += step;
            }
            self.pos -= 1.0;
            self.prev = x;
        }
    }
}

/// Automatic notch: a filter that learns to foresee the sound a few milliseconds ahead.
/// A steady whistle can be foreseen and is taken out; speech changes too quickly.
struct Notch {
    weights: Vec<f32>,
    /// The last samples, newest at `at`, kept twice so a stretch is never broken.
    past: Vec<f32>,
    at: usize,
    delay: usize,
    power: f32,
}

impl Notch {
    /// Length of the filter, and how far ahead it looks (s).
    const LENGTH_S: f64 = 0.010;
    const AHEAD_S: f64 = 0.005;
    /// How fast it learns and forgets.
    const LEARN: f32 = 0.004;
    const KEEP: f32 = 0.99998;

    fn new(rate: f64) -> Self {
        let (n, delay) = ((rate * Self::LENGTH_S) as usize, (rate * Self::AHEAD_S) as usize);
        Self { weights: vec![0.0; n], past: vec![0.0; 2 * (n + delay)], at: 0, delay, power: 0.0 }
    }

    fn apply(&mut self, x: f32) -> f32 {
        let size = self.past.len() / 2;
        self.at = if self.at == 0 { size - 1 } else { self.at - 1 };
        self.past[self.at] = x;
        self.past[self.at + size] = x;
        let n = self.weights.len();
        let seen = &self.past[self.at + self.delay..self.at + self.delay + n];
        let foreseen: f32 = seen.iter().zip(&self.weights).map(|(a, b)| a * b).sum();
        let rest = x - foreseen;
        self.power += (x * x - self.power) * 0.005;
        let step = Self::LEARN * rest / (self.power * n as f32 + 1e-12);
        // A burst after silence must not throw the filter off.
        let step = step.clamp(-1.0 / (x.abs() + 1e-6), 1.0 / (x.abs() + 1e-6));
        for (w, s) in self.weights.iter_mut().zip(seen) {
            *w = *w * Self::KEEP + step * s;
        }
        if !rest.is_finite() {
            self.weights.fill(0.0);
            self.past.fill(0.0);
            self.power = 0.0;
            return 0.0;
        }
        rest
    }
}

/// Settings a chain is built for; any change rebuilds it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChainConfig {
    pub mode: Mode,
    pub bandwidth: f64,
    pub input_rate: f64,
    pub audio_rate: f64,
}

/// One listening channel.
pub struct Chain {
    pub config: ChainConfig,
    mixer: Mixer,
    halfbands: Vec<FirDecimator<Complex<f32>>>,
    /// Shift that centres a one-sided passband (SSB, CW) before the channel filter.
    side_shift: (Mixer, Mixer),
    channel: FirDecimator<Complex<f32>>,
    channel_rate: f64,
    agc: Agc,
    notch: Option<Notch>,
    resampler: Resampler,
    /// Mean channel power of the last call (dBFS).
    pub level_db: f32,
    /// Morse to text (CW only).
    pub cw: Option<crate::cw::CwDecoder>,
    scratch: Vec<Complex<f32>>,
    scratch2: Vec<Complex<f32>>,
}

impl Chain {
    pub fn new(config: ChainConfig) -> Self {
        let ChainConfig { mode, bandwidth, input_rate, .. } = config;
        let mut rate = input_rate;
        let mut halfbands = Vec::new();
        while rate / 2.0 >= mode.channel_rate() {
            halfbands.push(halfband());
            rate /= 2.0;
        }
        let (lo, hi) = mode.passband(bandwidth);
        let center = (lo + hi) / 2.0;
        let half = (hi - lo) / 2.0;
        let back = if mode == Mode::Cw { CW_TONE } else { center };
        let side_shift = (Mixer::new(-center, rate), Mixer::new(back, rate));
        let transition = (half * 0.25).clamp(80.0, 5e3);
        let channel = FirDecimator::new(&lowpass(half / rate, taps_for(rate, transition, 1201)), 1);
        Self {
            config,
            mixer: Mixer::new(0.0, input_rate),
            halfbands,
            side_shift,
            channel,
            channel_rate: rate,
            agc: Agc::new(rate),
            notch: None,
            resampler: Resampler { pos: 0.0, prev: 0.0 },
            level_db: -150.0,
            cw: (mode == Mode::Cw).then(|| crate::cw::CwDecoder::new(rate)),
            scratch: Vec::new(),
            scratch2: Vec::new(),
        }
    }

    /// The same channel with another filter width: the gain, the CW text and the audio's
    /// timing go on.
    pub fn with_bandwidth(self, bandwidth: f64) -> Self {
        let mut new = Self::new(ChainConfig { bandwidth, ..self.config });
        (new.agc, new.notch, new.cw, new.resampler) = (self.agc, self.notch, self.cw, self.resampler);
        new
    }

    pub fn set_agc(&mut self, speed: AgcSpeed) {
        self.agc.decay = Agc::decay(self.channel_rate, speed);
    }

    /// The automatic notch, in the voice modes only (in CW it would take the signal).
    pub fn set_notch(&mut self, on: bool) {
        if on && self.config.mode != Mode::Cw {
            let rate = self.channel_rate;
            self.notch.get_or_insert_with(|| Notch::new(rate));
        } else {
            self.notch = None;
        }
    }

    /// Sample rate of the channel filter and demodulator.
    pub fn channel_rate(&self) -> f64 {
        self.channel_rate
    }

    /// Demodulates `input` (at the configured input rate), listening `offset_hz` from the
    /// centre of the band. Audio is appended to `out`; `speed` slightly above 1 produces
    /// fewer samples (used to keep the sound card's buffer level). With `squelch_db` set,
    /// the output is silent while the channel power is below it.
    pub fn process(&mut self, input: &[Complex<f32>], offset_hz: f64, speed: f64, squelch_db: Option<f32>, out: &mut Vec<f32>) {
        self.mixer.set(-offset_hz);
        let mut a = std::mem::take(&mut self.scratch);
        let mut b = std::mem::take(&mut self.scratch2);
        a.clear();
        a.extend_from_slice(input);
        self.mixer.mix(&mut a);
        for hb in &mut self.halfbands {
            b.clear();
            hb.process(&a, &mut b);
            std::mem::swap(&mut a, &mut b);
        }
        self.side_shift.0.mix(&mut a);
        b.clear();
        self.channel.process(&a, &mut b);
        let channel = &mut b;
        if let Some(cw) = &mut self.cw {
            cw.push(channel);
        }
        let power = channel.iter().map(|z| z.norm_sqr()).sum::<f32>() / channel.len().max(1) as f32;
        self.level_db = 10.0 * (power + 1e-20).log10();

        let mut audio: Vec<f32> = Vec::with_capacity(channel.len());
        let up = &mut self.side_shift.1;
        for &z in channel.iter() {
            let x = (z * up.next()).re;
            let x = self.notch.as_mut().map_or(x, |n| n.apply(x));
            audio.push(self.agc.apply(x));
        }
        self.scratch = a;
        self.scratch2 = b;

        if squelch_db.is_some_and(|s| self.level_db < s) {
            audio.fill(0.0);
        }
        let step = self.channel_rate / self.config.audio_rate * speed;
        self.resampler.process(&audio, step, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f64, rate: f64, n: usize, amp: f32) -> Vec<Complex<f32>> {
        (0..n).map(|i| Complex::from_polar(amp, (2.0 * PI * hz * i as f64 / rate) as f32)).collect()
    }

    /// Power of `freq` in real audio (single-bin DFT), relative to full scale.
    fn bin_power(x: &[f32], freq: f64, rate: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &v) in x.iter().enumerate() {
            let p = 2.0 * PI * freq * i as f64 / rate;
            re += v as f64 * p.cos();
            im += v as f64 * p.sin();
        }
        (re * re + im * im).sqrt() * 2.0 / x.len() as f64
    }

    #[test]
    fn decimator_matches_full_convolution() {
        let taps = lowpass(0.1, 31);
        let input: Vec<f32> = (0..500).map(|i| ((i * 37) % 11) as f32 - 5.0).collect();
        let mut d = FirDecimator::new(&taps, 3);
        let mut out = Vec::new();
        // Uneven pieces must give the same result as one call.
        for piece in input.chunks(7) {
            d.process(piece, &mut out);
        }
        let mut whole = Vec::new();
        FirDecimator::new(&taps, 3).process(&input, &mut whole);
        assert_eq!(out.len(), whole.len());
        assert!(out.iter().zip(&whole).all(|(a, b)| (a - b).abs() < 1e-4));
        // First full window starts after the zero history: output k uses input[3k - 30 ..= 3k].
        let k = 20;
        let direct: f32 = (0..31).map(|j| taps[j] * input[3 * k + j - 30]).sum();
        assert!((whole[k] - direct).abs() < 1e-4);
    }

    #[test]
    fn the_filter_can_be_narrowed_while_listening() {
        let rate = 600e3;
        let audio_rate = 48e3;
        // Two tones, 1 kHz and 2.2 kHz above the dial.
        let n = rate as usize;
        let two: Vec<Complex<f32>> = tone(1e3, rate, n, 0.1).iter().zip(tone(2.2e3, rate, n, 0.1)).map(|(a, b)| a + b).collect();
        let mut chain = Chain::new(ChainConfig { mode: Mode::Usb, bandwidth: 2.4e3, input_rate: rate, audio_rate });
        let mut out = Vec::new();
        chain.process(&two, 0.0, 1.0, None, &mut out);
        let tail = &out[out.len() / 2..];
        let ratio = bin_power(tail, 2.2e3, audio_rate) / bin_power(tail, 1e3, audio_rate);
        assert!((ratio - 1.0).abs() < 0.2, "both pass at 2.4 kHz: {ratio}");
        let mut chain = chain.with_bandwidth(1.2e3);
        let mut out = Vec::new();
        chain.process(&two, 0.0, 1.0, None, &mut out);
        let tail = &out[out.len() / 2..];
        let ratio = bin_power(tail, 2.2e3, audio_rate) / bin_power(tail, 1e3, audio_rate);
        assert!(ratio < 0.01, "the upper one is cut at 1.2 kHz: {ratio}");
    }

    #[test]
    fn agc_speeds() {
        // A strong signal stops: how far the gain is back after 0.3 s.
        let rate = 16e3;
        let back = |speed| {
            let mut agc = Agc::new(rate);
            agc.decay = Agc::decay(rate, speed);
            for _ in 0..1_600 {
                agc.apply(1.0);
            }
            for _ in 0..4_800 {
                agc.apply(0.0);
            }
            -20.0 * agc.peak.log10()
        };
        let (fast, medium, slow) = (back(AgcSpeed::Fast), back(AgcSpeed::Medium), back(AgcSpeed::Slow));
        assert!((fast - 18.0).abs() < 1.0 && (medium - 4.5).abs() < 0.5 && (slow - 1.2).abs() < 0.3, "{fast} {medium} {slow}");
    }

    #[test]
    fn halfband_has_zero_taps() {
        let taps = lowpass(0.25, 23);
        assert_eq!(taps.iter().filter(|t| t.abs() < 1e-9).count(), 10);
    }

    #[test]
    fn usb_rejects_the_other_sideband() {
        // Dial 100 kHz from centre; a tone 1 kHz above it (USB) and one 1.5 kHz below (LSB).
        let (rate, dial, audio_rate) = (2.4e6, 100e3, 48e3);
        let n = 1_200_000;
        let upper = tone(dial + 1e3, rate, n, 0.1);
        let lower = tone(dial - 1.5e3, rate, n, 0.1);
        let input: Vec<Complex<f32>> = upper.iter().zip(&lower).map(|(a, b)| a + b).collect();
        let mut chain = Chain::new(ChainConfig { mode: Mode::Usb, bandwidth: 2.4e3, input_rate: rate, audio_rate });
        let mut out = Vec::new();
        for block in input.chunks(24_000) {
            chain.process(block, dial, 1.0, None, &mut out);
        }
        let tail = &out[out.len() / 2..];
        let wanted = bin_power(tail, 1e3, audio_rate);
        let image = bin_power(tail, 1.5e3, audio_rate);
        assert!(wanted > 30.0 * image, "USB {wanted:.3}, LSB leak {image:.5}");
    }

    #[test]
    fn cw_carrier_gives_the_tone() {
        let (rate, carrier, audio_rate) = (2.4e6, -200e3, 48e3);
        let input = tone(carrier, rate, 1_200_000, 0.05);
        let mut chain = Chain::new(ChainConfig { mode: Mode::Cw, bandwidth: 500.0, input_rate: rate, audio_rate });
        let mut out = Vec::new();
        for block in input.chunks(24_000) {
            chain.process(block, carrier, 1.0, None, &mut out);
        }
        let tail = &out[out.len() / 2..];
        assert!(bin_power(tail, CW_TONE, audio_rate) > 0.2);
    }

    /// Speed check: `cargo test --release --lib chain_speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn chain_speed() {
        let rate = 12e6;
        let input = tone(1e6, rate, 1_200_000, 0.3);
        for mode in Mode::ALL {
            let mut chain = Chain::new(ChainConfig { mode, bandwidth: mode.default_bandwidth(), input_rate: rate, audio_rate: 48e3 });
            let mut out = Vec::new();
            let t = std::time::Instant::now();
            for _ in 0..5 {
                for block in input.chunks(240 * 1024) {
                    chain.process(block, 1e6, 1.0, None, &mut out);
                }
            }
            let secs = t.elapsed().as_secs_f64();
            println!("{}: {:.2}× real time at 12 MS/s", mode.name(), 0.5 / secs);
        }
        let t = std::time::Instant::now();
        let mut m = Mixer::new(1e5, rate);
        let mut x = input.clone();
        m.mix(&mut x);
        println!("mixer: {:.1} ms per 0.1 s", t.elapsed().as_secs_f64() * 1e3);
        let t = std::time::Instant::now();
        let mut hb = halfband::<Complex<f32>>();
        let mut y = Vec::new();
        hb.process(&x, &mut y);
        println!("first half-band: {:.1} ms per 0.1 s", t.elapsed().as_secs_f64() * 1e3);
    }

    #[test]
    fn notch_takes_the_whistle_and_leaves_the_voice() {
        let rate = 12_000.0;
        let n = (rate * 6.0) as usize;
        // Voice-like: a gliding pitch's harmonics in syllables.
        let mut phase = 0.0f64;
        let voice: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / rate;
                phase += 2.0 * PI * (150.0 + 40.0 * (2.0 * PI * 0.9 * t).sin()) / rate;
                let syllable = (0.5 + 0.5 * (2.0 * PI * 3.5 * t).sin()).powi(2);
                ((3..16).map(|k| (k as f64 * phase + (k * k) as f64).sin()).sum::<f64>() * syllable * 0.03) as f32
            })
            .collect();
        let whistle: Vec<f32> = (0..n).map(|i| (0.2 * (2.0 * PI * 1_234.0 * i as f64 / rate).sin()) as f32).collect();
        // The last three seconds, when it has learnt.
        let power = |x: &[f32]| 10.0 * (x[n / 2..].iter().map(|v| v * v).sum::<f32>() / (n / 2) as f32).log10();
        let run = |x: &[f32]| {
            let mut f = Notch::new(rate);
            x.iter().map(|&v| f.apply(v)).collect::<Vec<f32>>()
        };
        let alone = power(&run(&whistle)) - power(&whistle);
        assert!(alone < -30.0, "whistle {alone} dB");
        let kept = power(&run(&voice)) - power(&voice);
        assert!(kept > -4.0, "voice {kept} dB");
        let both: Vec<f32> = voice.iter().zip(&whistle).map(|(a, b)| a + b).collect();
        let out = run(&both);
        // How much of the whistle is left in the mixture: its part in step with it.
        let left: f32 = (n / 2..n).map(|i| out[i] * whistle[i]).sum::<f32>() / (n / 2..n).map(|i| whistle[i] * whistle[i]).sum::<f32>();
        println!("whistle {alone:.1} dB, voice {kept:.1} dB, whistle under the voice {:.1} dB", 20.0 * left.abs().log10());
        assert!(left.abs() < 0.1, "{left}");
    }
}
