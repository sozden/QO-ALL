//! The station at work: one thread reads the receiver and hands the blocks around
//! (spectrum, listening, beacon lock, FT8, FT4), another turns the microphone into the
//! uplink signal when PTT or VOX asks for it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use num_complex::Complex;

use crate::audio::{self, AudioBuffer, AudioInput, AudioOutput, Playback, Volume};
use crate::bandplan::Refusal;
use crate::beacon::{self, QO100_BEACON_HZ, SharedBeacon};
use crate::demod::Mode;
use crate::dsp::DcBlocker;
use crate::ft8::worker::Ft8;
use crate::iio::{IioRadio, TX_ATTENUATION_MAX};
use crate::listen::{ListenSettings, Listener};
use crate::radio::{RxDevice, TxDevice};
use crate::selfcheck::SelfCheck;
use crate::sim::SimRx;
use crate::source::{self, Block, Frame, View};
use crate::tx::SsbModulator;
use crate::voice::Voice;
use crate::vox::{DelayLine, TxControl, TxState, Vox, VoxSettings};

/// Blocks a consumer may have queued before new ones are dropped for it.
const QUEUE_BLOCKS: usize = 16;
/// Frequency and level of the tune tone.
const TUNE_HZ: f64 = 1_000.0;
/// A full-scale tone: the modulator's limiter brings it to its peak level.
const TUNE_LEVEL: f32 = 1.0;
/// Tune tone made per round (s); the radio's write paces the loop.
const TUNE_CHUNK_S: f64 = 0.02;
/// Silence sent ahead of a transmission (s): the radio's queue then holds this much in
/// reserve, so network jitter does not break up the voice.
const TX_LEAD_S: f64 = 0.05;
/// The transmitter stays on this long after the CW key was last busy, so it does not
/// switch between the elements.
const CW_HANG: Duration = Duration::from_millis(800);
/// In CW the keyer runs by the clock, in steps of about this, not by how fast the radio
/// takes samples: the radio's queue then stays at `TX_LEAD_S` and the gaps of a key worked
/// by hand go out as long as they were.
const CW_STEP: Duration = Duration::from_millis(3);
/// Most keyed audio made in one step after a hold-up (s).
const CW_CATCH_UP_S: f64 = 0.25;
/// Level of the CW sidetone in the speaker, and the most of it kept waiting there (s).
const SIDETONE_LEVEL: f32 = 0.25;
const SIDETONE_QUEUE_S: f64 = 0.08;
/// The receiver stays turned down this long after a transmission: until its end has come
/// back from the satellite and through the speaker's queue.
const DUCK_HANG: Duration = Duration::from_millis(450);
/// How fast the level readings fall back (dB/s).
const METER_FALL: f32 = 25.0;
/// Room kept at the band edges for the transmit signal (Hz).
const TX_EDGE_HZ: f64 = 40e3;

/// Which radio to use.
#[derive(Clone, Debug, PartialEq)]
pub enum DeviceChoice {
    Simulator,
    /// A libiio URI such as "ip:192.168.2.1" or "usb:1.5.5" (ADALM-Pluto, LibreSDR and
    /// other AD936x radios): receive and transmit.
    Iio(String),
    /// An RTL-SDR on USB, by index: receive only.
    RtlSdr(u32),
    /// An RTL-SDR behind an rtl_tcp server, "host[:port]": receive only.
    RtlTcp(String),
    /// A HackRF (by serial number, or the first one): receive only.
    HackRf(Option<String>),
}

impl DeviceChoice {
    /// From the text kept in the settings.
    pub fn parse(text: &str) -> Self {
        let t = text.trim();
        if t.is_empty() || t == "simulator" {
            Self::Simulator
        } else if let Some(i) = t.strip_prefix("rtlsdr:") {
            Self::RtlSdr(i.parse().unwrap_or(0))
        } else if let Some(a) = t.strip_prefix("rtltcp:") {
            Self::RtlTcp(a.to_string())
        } else if t == "hackrf" {
            Self::HackRf(None)
        } else if let Some(sn) = t.strip_prefix("hackrf:") {
            Self::HackRf(Some(sn.to_string()))
        } else {
            Self::Iio(crate::iio::normalize_uri(t))
        }
    }

    /// The text kept in the settings.
    pub fn setting(&self) -> String {
        match self {
            Self::Simulator => "simulator".into(),
            Self::Iio(u) => u.clone(),
            Self::RtlSdr(i) => format!("rtlsdr:{i}"),
            Self::RtlTcp(a) => format!("rtltcp:{a}"),
            Self::HackRf(None) => "hackrf".into(),
            Self::HackRf(Some(sn)) => format!("hackrf:{sn}"),
        }
    }

    /// Whether the radio can transmit at all (full duplex).
    pub fn can_transmit(&self) -> bool {
        matches!(self, Self::Simulator | Self::Iio(_))
    }

    /// Sample rates the radio is used at (receive and transmit).
    pub fn rates(&self) -> &'static [f64] {
        match self {
            // Ethernet (FIR filters in the radio) and USB.
            Self::Simulator | Self::Iio(_) => &[0.6e6, 2.4e6],
            // 1.8 MS/s keeps an rtl_tcp stream under 30 Mbit/s.
            Self::RtlSdr(_) | Self::RtlTcp(_) => &[1.8e6, 2.4e6],
            // A HackRF goes no lower than 2 MS/s.
            Self::HackRf(_) => &[2.4e6],
        }
    }
}

/// Settings that need the station restarted when they change.
#[derive(Clone, Debug, PartialEq)]
pub struct StationConfig {
    pub device: DeviceChoice,
    /// LNB local oscillator, nominal (Hz).
    pub lnb_lo_hz: f64,
    /// Radio frequency at the middle of the received band (Hz). A little below the
    /// transponder, so the receiver's DC spur stays out of it.
    pub rx_center_hz: f64,
    pub sample_rate: f64,
    pub rx_gain: Option<f64>,
    /// Transmit LO (Hz), outside the uplink band, so its leakage and the image of the
    /// signal stay out of the transponder; the signal is moved digitally from there.
    pub tx_lo_hz: f64,
    /// Sound devices (None: the system's default).
    pub microphone: Option<String>,
    pub speaker: Option<String>,
    /// Whether the radio's transmitter is used (off: receive only, whatever the radio).
    pub tx_enabled: bool,
    /// The radio's frequency error (ppm, positive when it tunes high): its tuning is
    /// corrected by it. The beacon lock takes care of what is left.
    pub ppm: f64,
}

impl Default for StationConfig {
    fn default() -> Self {
        Self {
            device: DeviceChoice::Simulator,
            lnb_lo_hz: 9_750e6,
            rx_center_hz: 10_489.445e6,
            sample_rate: 2.4e6,
            rx_gain: Some(40.0),
            tx_lo_hz: 2_399.9e6,
            microphone: None,
            speaker: None,
            tx_enabled: true,
            ppm: 0.0,
        }
    }
}

impl StationConfig {
    /// Sets the sample rate and the frequencies that suit it. At 2.4 MS/s the receiver
    /// sits below the transponder and the transmit LO below the uplink, so their spurs
    /// stay outside. At the low rates (FIR filters in the radio, for Ethernet links) the
    /// band is too narrow for that: both go on the middle beacon, where nobody
    /// transmits; the image of the own signal then lands mirrored around it, some 40 dB
    /// down.
    pub fn with_rate(mut self, rate: f64) -> Self {
        self.sample_rate = rate;
        if rate < crate::iio::FIR_RATE_LIMIT {
            self.rx_center_hz = crate::bandplan::BEACONS_HZ[1];
            self.tx_lo_hz = crate::bandplan::uplink(crate::bandplan::BEACONS_HZ[1]);
        } else {
            let d = Self::default();
            self.rx_center_hz = d.rx_center_hz;
            self.tx_lo_hz = d.tx_lo_hz;
        }
        self
    }

    /// The transmitter's sample rate.
    pub fn tx_rate(&self) -> f64 {
        crate::iio::tx_rate_for(self.sample_rate)
    }

    /// Receiver frequency the radio is tuned to (IF).
    pub fn center_if(&self) -> f64 {
        self.rx_center_hz - self.lnb_lo_hz
    }
}

pub enum Command {
    Gain(Option<f64>),
}

pub enum Event {
    /// The radio is open; `tx` tells whether it can transmit.
    Opened { model: String, tx: Result<(), String>, warning: Option<String> },
    Frame(Frame),
    /// Samples per second arriving from the radio.
    Rate(f64),
    Error(String),
}

/// What the window sets for the transmitter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TxSettings {
    pub mode: Mode,
    /// Uplink frequency of the suppressed carrier, corrections included (Hz).
    pub uplink_hz: f64,
    /// Transmit attenuation (dB, 0 = the radio's full power).
    pub attenuation_db: f64,
    pub mic_gain_db: f32,
    pub compress: bool,
    pub vox: VoxSettings,
    /// Transmitting enabled by the operator.
    pub armed: bool,
    pub ptt: bool,
    /// Sends a steady 1 kHz tone instead of the microphone (setting the power, finding
    /// one's own signal on the waterfall).
    pub tune: bool,
    /// Audio pitch of the tune tone (Hz above the modulator's carrier): where the
    /// signal of the mode goes (1 kHz up in SSB, the FT tones' place, the CW carrier).
    pub tune_hz: f64,
    /// FT8/FT4: the transmitter sends the scheduled digital jobs, not the microphone.
    pub digital: bool,
    /// CW: the keyer keys the transmitter.
    pub cw: bool,
    /// Level of the digital and CW audio (0..1): the output power through the sound
    /// level, as WSJT-X's "Pwr" does.
    pub drive: f32,
    /// Band plan check of the signal's place.
    pub band: Result<(), Refusal>,
    pub time_out: Duration,
    /// Factor on the received audio while transmitting (1: as it is, 0: silent).
    pub duck: f32,
}

impl Default for TxSettings {
    fn default() -> Self {
        Self {
            mode: Mode::Usb,
            uplink_hz: 2_400.225e6,
            attenuation_db: 20.0,
            mic_gain_db: 0.0,
            compress: false,
            vox: VoxSettings::default(),
            armed: false,
            ptt: false,
            tune: false,
            tune_hz: TUNE_HZ,
            digital: false,
            cw: false,
            drive: 1.0,
            band: Ok(()),
            time_out: crate::vox::DEFAULT_TIME_OUT,
            duck: 1.0,
        }
    }
}

/// What the transmitter reports back.
#[derive(Clone, Debug)]
pub struct TxStatus {
    pub state: TxState,
    /// Microphone level (dBFS) and VOX keying.
    pub mic_db: f32,
    pub vox_keyed: bool,
    /// Microphone peaks after the microphone gain (dBFS), falling back slowly.
    pub mic_peak_db: f32,
    /// Gain reduction of the limiter and of the compressor while transmitting (dB).
    pub alc_db: f32,
    pub comp_db: f32,
    /// Time left before the time-out timer stops the transmission.
    pub remaining: Option<Duration>,
    /// Samples per second handed to the radio while transmitting (should be its rate).
    pub sent_rate: f64,
    /// The last digital job that started going out, and the last one dropped for being
    /// too late.
    pub digital_started: Option<u64>,
    pub digital_missed: Option<u64>,
    pub error: Option<String>,
}

impl Default for TxStatus {
    fn default() -> Self {
        Self { state: TxState::Receive, mic_db: -150.0, vox_keyed: false, mic_peak_db: -150.0, alc_db: 0.0, comp_db: 0.0, remaining: None, sent_rate: 0.0, digital_started: None, digital_missed: None, error: None }
    }
}

/// An FT8/FT4 transmission waiting for its time.
#[derive(Clone, Debug)]
pub struct DigitalJob {
    pub id: u64,
    /// When the audio has to start (Unix seconds, UTC).
    pub start_utc: f64,
    /// Starting later than this after `start_utc` is no use: the job is dropped (s).
    pub max_late_s: f64,
    /// Started up to this late, the whole message goes out; later, its beginning is
    /// left out to keep the slot's timing (s).
    pub whole_within_s: f64,
    /// Audio at the microphone's rate.
    pub audio: Arc<Vec<f32>>,
}

/// The window's hand-over of digital transmissions.
#[derive(Debug, Default)]
pub struct DigitalState {
    pub job: Option<DigitalJob>,
    /// Stops a transmission at once (Halt).
    pub halt: bool,
}

fn now_utc() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// The running station. Dropping it stops the threads and closes the radio.
pub struct Engine {
    pub config: StationConfig,
    commands: Sender<Command>,
    pub events: Receiver<Event>,
    /// Part of the received band the spectrum shows (relative to the tuned centre).
    pub view: Arc<Mutex<View>>,
    /// The band of the overview line that comes with every frame.
    pub over: Arc<Mutex<View>>,
    pub listener: Listener,
    pub volume: Volume,
    pub beacon: SharedBeacon,
    pub ft8: Ft8,
    pub ft4: Ft8,
    /// Finds the own signal on the downlink (automatic uplink correction).
    pub selfcheck: SelfCheck,
    /// FT8/FT4 transmissions to send, and the rate their audio is made at.
    pub digital: Arc<Mutex<DigitalState>>,
    /// CW keyer (text, straight key, paddles).
    pub keyer: Arc<Mutex<crate::keyer::Keyer>>,
    /// Recorded messages: what is being recorded or sent.
    pub voice: Arc<Mutex<Voice>>,
    pub mic_rate: f64,
    pub tx: Arc<Mutex<TxSettings>>,
    pub tx_status: Arc<Mutex<TxStatus>>,
    /// Name of the open microphone and speaker, or why they could not be opened.
    pub microphone: Result<String, String>,
    pub speaker: Result<String, String>,
    stop: Arc<AtomicBool>,
    /// What the speaker plays from and the microphone goes to, kept so the devices can
    /// be changed while the station runs.
    playback: Playback,
    mic_sink: SyncSender<Vec<f32>>,
    audio_out: Option<AudioOutput>,
    mic: Option<AudioInput>,
}

impl Engine {
    /// Opens the radio (on its own thread) and the sound devices, and starts everything.
    /// `notify` is called when there is something new to show.
    pub fn start(config: StationConfig, listen: ListenSettings, tx: TxSettings, volume: f32, notify: impl Fn() + Send + Sync + 'static) -> Self {
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(notify);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));

        // Speaker.
        let playback = Playback::new(volume);
        let (audio_out, speaker) = match audio::open(config.speaker.as_deref(), playback.clone()) {
            Ok(out) => {
                let name = out.name.clone();
                (Some(out), Ok(name))
            }
            Err(e) => (None, Err(e)),
        };
        // Devices at other rates are resampled to this one.
        let listener = Listener::new(ListenSettings { audio_rate: audio::RATE, ..listen });

        // Consumers of the received blocks.
        let mut consumers = Vec::new();
        let mut channel = || {
            let (tx, rx) = mpsc::sync_channel::<Block>(QUEUE_BLOCKS);
            consumers.push(tx);
            rx
        };
        listener.spawn(channel(), playback.received.clone());
        let beacon = beacon::spawn(channel(), QO100_BEACON_HZ, config.lnb_lo_hz, 0.0);
        let ft8 = Ft8::new(&crate::ft8::FT8);
        ft8.spawn(channel());
        let ft4 = Ft8::new(&crate::ft8::FT4);
        ft4.spawn(channel());
        let selfcheck = SelfCheck::default();
        selfcheck.spawn(channel());
        let spectrum_rx = channel();
        let view = Arc::new(Mutex::new(View::full(config.sample_rate)));
        let over = Arc::new(Mutex::new(View::full(config.sample_rate)));
        {
            let over = over.clone();
            let (view, events, notify) = (view.clone(), ev_tx.clone(), notify.clone());
            thread::Builder::new()
                .name("spectrum".into())
                .spawn(move || {
                    source::spectrum_worker(spectrum_rx, view, over, |f| {
                        let ok = events.send(Event::Frame(f)).is_ok();
                        notify();
                        ok
                    })
                })
                .expect("spectrum thread");
        }

        // Microphone and transmitter.
        let (mic_tx, mic_rx) = mpsc::sync_channel::<Vec<f32>>(64);
        let (mic, microphone) = match audio::open_input(config.microphone.as_deref(), mic_tx.clone()) {
            Ok(input) => {
                let name = input.name.clone();
                (Some(input), Ok(name))
            }
            Err(e) => (None, Err(e)),
        };
        let mic_rate = audio::RATE;
        let digital = Arc::new(Mutex::new(DigitalState::default()));
        let keyer = Arc::new(Mutex::new(crate::keyer::Keyer::new(mic_rate, 20.0)));
        let voice: Arc<Mutex<Voice>> = Arc::default();
        let tx_settings = Arc::new(Mutex::new(tx));
        let tx_status = Arc::new(Mutex::new(TxStatus::default()));
        let (handoff_tx, handoff_rx) = mpsc::sync_channel::<Box<dyn TxDevice>>(1);
        {
            let link = TxLink {
                settings: tx_settings.clone(),
                status: tx_status.clone(),
                devices: handoff_rx,
                // Kept even without a microphone: one may be chosen later.
                mic: Some(mic_rx),
                mic_rate,
                listener: listener.clone(),
                selfcheck: selfcheck.clone(),
                digital: digital.clone(),
                keyer: keyer.clone(),
                voice: voice.clone(),
                sidetone: playback.sidetone.clone(),
                duck: playback.duck.clone(),
                stop: stop.clone(),
                tx_lo_hz: config.tx_lo_hz,
                rate: config.tx_rate(),
                notify: notify.clone(),
            };
            thread::Builder::new().name("transmit".into()).spawn(move || transmit(link)).expect("transmit thread");
        }

        // Receiver.
        {
            let config = config.clone();
            let notify = notify.clone();
            thread::Builder::new()
                .name("receive".into())
                .spawn(move || {
                    if let Err(e) = receive(&config, &cmd_rx, &ev_tx, consumers, handoff_tx, notify.clone()) {
                        let _ = ev_tx.send(Event::Error(e));
                        notify();
                    }
                })
                .expect("receive thread");
        }

        Self {
            config,
            commands: cmd_tx,
            events: ev_rx,
            view,
            over,
            listener,
            volume: playback.volume.clone(),
            beacon,
            ft8,
            ft4,
            selfcheck,
            digital,
            keyer,
            voice,
            mic_rate,
            tx: tx_settings,
            tx_status,
            microphone,
            speaker,
            stop,
            playback,
            mic_sink: mic_tx,
            audio_out,
            mic,
        }
    }

    /// Plays on another speaker (None: the system's default) without stopping anything.
    pub fn set_speaker(&mut self, id: Option<String>) {
        self.audio_out = None;
        match audio::open(id.as_deref(), self.playback.clone()) {
            Ok(out) => {
                self.speaker = Ok(out.name.clone());
                self.audio_out = Some(out);
            }
            Err(e) => self.speaker = Err(e),
        }
        self.config.speaker = id;
    }

    /// Records from another microphone (None: the system's default).
    pub fn set_microphone(&mut self, id: Option<String>) {
        self.mic = None;
        match audio::open_input(id.as_deref(), self.mic_sink.clone()) {
            Ok(input) => {
                self.microphone = Ok(input.name.clone());
                self.mic = Some(input);
            }
            Err(e) => self.microphone = Err(e),
        }
        self.config.microphone = id;
    }

    /// The parts a serial PTT and key work with.
    pub fn serial_station(&self) -> crate::serialio::Station {
        crate::serialio::Station { tx: self.tx.clone(), status: self.tx_status.clone(), keyer: self.keyer.clone() }
    }

    pub fn set_gain(&self, gain: Option<f64>) {
        let _ = self.commands.send(Command::Gain(gain));
    }

    /// Converter correction measured on the beacon now (Hz), if locked.
    pub fn correction(&self) -> Option<f64> {
        self.beacon.lock().unwrap().correction_at(Instant::now())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Samples read per block: about 20 ms, so changes take effect quickly.
fn block_len(rate: f64) -> usize {
    ((rate / 50.0) as usize / 1024).max(16) * 1024
}

fn open(config: &StationConfig) -> Result<Box<dyn RxDevice>, String> {
    let mut radio: Box<dyn RxDevice> = match &config.device {
        DeviceChoice::Simulator => Box::new(SimRx::new(config.lnb_lo_hz)),
        DeviceChoice::Iio(uri) => Box::new(IioRadio::open(uri)?),
        DeviceChoice::RtlSdr(i) => Box::new(crate::rtlsdr::RtlUsb::open(*i)?),
        DeviceChoice::RtlTcp(a) => Box::new(crate::rtlsdr::RtlTcp::open(a)?),
        DeviceChoice::HackRf(sn) => Box::new(crate::hackrf::HackRf::open(sn.as_deref())?),
    };
    radio.set_sample_rate(config.sample_rate)?;
    // A radio that tunes `ppm` high is asked for that much less.
    radio.set_frequency(config.center_if() / (1.0 + config.ppm * 1e-6))?;
    radio.set_gain(config.rx_gain)?;
    Ok(radio)
}

fn receive(
    config: &StationConfig,
    commands: &Receiver<Command>,
    events: &Sender<Event>,
    mut consumers: Vec<SyncSender<Block>>,
    handoff: SyncSender<Box<dyn TxDevice>>,
    notify: Arc<dyn Fn() + Send + Sync>,
) -> Result<(), String> {
    let mut radio = open(config)?;
    let tx = if config.tx_enabled { radio.transmitter() } else { Err("TX is off in the settings (receive only)".to_string()) };
    let _ = events.send(Event::Opened { model: radio.model(), tx: tx.as_ref().map(|_| ()).map_err(|e| e.clone()), warning: radio.warning() });
    notify();
    if let Ok(t) = tx {
        let _ = handoff.send(t);
    }
    drop(handoff);

    let center = config.center_if();
    let rate = config.sample_rate;
    let mut dc = DcBlocker::new(1e-5);
    let mut window = (Instant::now(), 0u64);
    loop {
        loop {
            match commands.try_recv() {
                Ok(Command::Gain(g)) => radio.set_gain(g)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        let mut samples = vec![Complex::default(); block_len(rate)];
        let mut filled = 0;
        while filled < samples.len() {
            filled += radio.read(&mut samples[filled..])?;
        }
        dc.process(&mut samples);
        window.1 += samples.len() as u64;
        let block = Block { samples: Arc::new(samples), center_hz: center, sample_rate: rate };
        consumers.retain(|c| !matches!(c.try_send(block.clone()), Err(TrySendError::Disconnected(_))));
        let elapsed = window.0.elapsed();
        if elapsed >= Duration::from_secs(1) {
            if events.send(Event::Rate(window.1 as f64 / elapsed.as_secs_f64())).is_err() {
                return Ok(());
            }
            notify();
            window = (Instant::now(), 0);
        }
    }
}

/// What the transmit thread works with.
struct TxLink {
    settings: Arc<Mutex<TxSettings>>,
    status: Arc<Mutex<TxStatus>>,
    devices: Receiver<Box<dyn TxDevice>>,
    mic: Option<Receiver<Vec<f32>>>,
    mic_rate: f64,
    listener: Listener,
    selfcheck: SelfCheck,
    digital: Arc<Mutex<DigitalState>>,
    keyer: Arc<Mutex<crate::keyer::Keyer>>,
    voice: Arc<Mutex<Voice>>,
    /// The speaker's queue for the CW sidetone, and the factor on the received audio.
    sidetone: AudioBuffer,
    duck: Volume,
    stop: Arc<AtomicBool>,
    tx_lo_hz: f64,
    rate: f64,
    notify: Arc<dyn Fn() + Send + Sync>,
}

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

fn gain_to_db(gain: f32) -> f32 {
    20.0 * (gain + 1e-7).log10()
}

fn transmit(link: TxLink) {
    let mut device: Option<Box<dyn TxDevice>> = None;
    let mut vox = Vox::new(VoxSettings::default(), link.mic_rate);
    let mut delay = DelayLine::new(0);
    let mut control = TxControl::default();
    let mut modulator: Option<SsbModulator> = None;
    let mut pending: VecDeque<f32> = VecDeque::new();
    let mut delayed = Vec::new();
    let mut iq = Vec::new();
    // Transmitting now, and the attenuation set on the radio.
    let mut on = false;
    let mut attenuation = f64::NAN;
    let mut last_state = TxState::Receive;
    let mut error: Option<String> = None;
    let mut tune_phase = 0.0f64;
    // The digital job going out: its id, audio and how far it has been sent.
    let mut feed: Option<(u64, Arc<Vec<f32>>, usize)> = None;
    let mut digital_started = None;
    let mut digital_missed = None;
    // The last time the CW key was busy (the transmitter stays on a little after).
    let mut cw_last: Option<Instant> = None;
    let mut cw_audio = Vec::new();
    // While sending CW: when its clock started and the samples made since.
    let mut cw_clock: Option<(Instant, usize)> = None;
    // When the transmitter was last on.
    let mut last_on: Option<Instant> = None;
    // VOX is not to take the replay of the last transmission for the operator.
    let mut vox_blocked = false;
    // Level readings (microphone peaks, limiter, compressor) and when they last fell.
    let mut meters = (-150.0f32, 0.0f32, 0.0f32);
    let mut metered = Instant::now();
    // Samples sent in the current second, and the rate of the last one.
    let mut sent = (Instant::now(), 0usize);
    let mut sent_rate = 0.0;
    let fail = |device: &mut Option<Box<dyn TxDevice>>, error: &mut Option<String>, e: String| {
        *error = Some(e);
        *device = None;
    };
    while !link.stop.load(Ordering::Relaxed) {
        if let Ok(mut d) = link.devices.try_recv() {
            d.set_sample_rate(link.rate);
            let setup = d
                .set_frequency(link.tx_lo_hz)
                .and_then(|_| d.set_bandwidth(link.rate))
                .and_then(|_| d.set_attenuation(TX_ATTENUATION_MAX))
                .and_then(|_| d.set_powered(false));
            match setup {
                Ok(()) => device = Some(d),
                Err(e) => error = Some(e),
            }
        }
        // While the tune tone goes out, the radio's write paces the loop: no waiting for
        // the microphone, or the radio would be fed slower than real time.
        // A digital job going out is paced the same way; one about to start is waited
        // for in short steps, so it starts on time.
        let now = *link.settings.lock().unwrap();
        let tuning = on && now.tune;
        let soon = link.digital.lock().unwrap().job.as_ref().is_some_and(|j| j.start_utc - now_utc() < 0.05);
        let voice_going = on && link.voice.lock().unwrap().sending.is_some();
        let wait = if tuning || voice_going || (on && feed.is_some()) {
            Duration::ZERO
        } else if soon {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(20)
        };
        let cw_ready = now.cw && !now.digital && !now.tune && now.armed;
        let chunk = match &link.mic {
            // CW: short steps, whenever the microphone delivers.
            Some(rx) if cw_ready => {
                thread::sleep(CW_STEP);
                match rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            Some(rx) => match rx.recv_timeout(wait) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
            None => {
                thread::sleep(if cw_ready { CW_STEP } else { wait });
                None
            }
        };
        let fall = METER_FALL * metered.elapsed().as_secs_f32();
        metered = Instant::now();
        meters = ((meters.0 - fall).max(-150.0), (meters.1 - fall).max(0.0), (meters.2 - fall).max(0.0));
        let s = *link.settings.lock().unwrap();
        vox.settings = s.vox;
        control.time_out = s.time_out;
        // The pre-roll only serves VOX; with PTT it would just delay the voice.
        let preroll = if s.vox.enabled { s.vox.preroll_ms } else { 0 };
        delay.set_length((preroll as f64 / 1e3 * link.mic_rate) as usize);
        if let Some(chunk) = &chunk {
            // What is turned down does not reach the microphone either.
            let speaker_db = link.listener.speaker_db() + if on { gain_to_db(s.duck) } else { 0.0 };
            vox.process(chunk, speaker_db);
            link.voice.lock().unwrap().record(chunk, link.mic_rate);
            let peak = chunk.iter().fold(0f32, |m, v| m.max(v.abs()));
            meters.0 = meters.0.max(gain_to_db(peak) + s.mic_gain_db);
            delayed.clear();
            delay.process(chunk, &mut delayed);
            pending.extend(&delayed);
        }
        // CW: the tone sits TONE_HZ above the modulator's carrier, which goes that much
        // below the dial, so the CW carrier lands on the dial.
        let offset = s.uplink_hz - link.tx_lo_hz - if s.cw && !s.digital { crate::keyer::TONE_HZ } else { 0.0 };
        let band = if offset.abs() > link.rate / 2.0 - TX_EDGE_HZ { Err(Refusal::OutsideTransponder) } else { s.band };
        // FT8/FT4: the scheduled audio instead of the microphone (the tune tone goes
        // before it).
        let mut digital_on = false;
        if s.digital && !s.tune {
            pending.clear();
            let mut d = link.digital.lock().unwrap();
            if std::mem::take(&mut d.halt) {
                feed = None;
                d.job = None;
            }
            if feed.is_none()
                && let Some(job) = d.job.as_ref()
                && now_utc() >= job.start_utc
            {
                let job = d.job.take().expect("job");
                let late = now_utc() - job.start_utc;
                if late > job.max_late_s {
                    digital_missed = Some(job.id);
                } else {
                    digital_started = Some(job.id);
                    // Started well into the slot (as WSJT-X does when Tx is enabled late):
                    // the part of the message that should have gone already is left out,
                    // so the rest stays on the slot's timing.
                    let skip = if late > job.whole_within_s { ((late * link.mic_rate) as usize).min(job.audio.len()) } else { 0 };
                    feed = Some((job.id, job.audio, skip));
                }
            }
            drop(d);
            if let Some((_, audio, pos)) = feed.as_mut() {
                let n = ((link.mic_rate * TUNE_CHUNK_S) as usize).min(audio.len() - *pos);
                pending.extend(&audio[*pos..*pos + n]);
                *pos += n;
                digital_on = true;
                if *pos >= audio.len() {
                    feed = None;
                }
            }
        } else {
            feed = None;
        }
        // CW: the keyer's tone instead of the microphone, and the silence between the
        // elements too.
        let mut cw_on = false;
        if s.cw && !s.digital && !s.tune {
            pending.clear();
            let mut k = link.keyer.lock().unwrap();
            if k.busy() {
                cw_last = Some(Instant::now());
            }
            cw_on = cw_last.is_some_and(|t| t.elapsed() < CW_HANG);
            if cw_on {
                let (started, made) = cw_clock.get_or_insert((Instant::now(), 0));
                let due = (started.elapsed().as_secs_f64() * link.mic_rate) as usize;
                let n = (due - *made).min((link.mic_rate * CW_CATCH_UP_S) as usize);
                *made = due;
                cw_audio.clear();
                k.render(n, 1.0, &mut cw_audio);
                pending.extend(cw_audio.iter().map(|v| v * s.drive));
                // The same audio in the speaker, whatever the drive.
                cw_audio.iter_mut().for_each(|v| *v *= SIDETONE_LEVEL);
                link.sidetone.push(&cw_audio);
                if link.sidetone.len() > (link.mic_rate * SIDETONE_QUEUE_S) as usize {
                    link.sidetone.trim_to((link.mic_rate * SIDETONE_QUEUE_S / 4.0) as usize);
                }
            }
        }
        if !cw_on {
            cw_clock = None;
        }
        // A recorded message instead of the microphone, until it ends or the operator
        // speaks (PTT).
        let mut voice_on = false;
        let recording = {
            let mut v = link.voice.lock().unwrap();
            if s.digital || s.cw || s.tune || s.ptt || !s.armed {
                v.sending = None;
            } else if let Some(audio) = v.next((link.mic_rate * TUNE_CHUNK_S) as usize, link.mic_rate) {
                pending.clear();
                pending.extend(audio);
                voice_on = true;
            }
            v.recording.is_some()
        };
        vox_blocked = recording || link.listener.echo().0 || (vox_blocked && vox.keyed());
        // The tune tone keys the transmitter in every mode.
        let keyed = if s.tune {
            true
        } else if s.digital {
            digital_on
        } else if s.cw {
            cw_on
        } else {
            s.ptt || voice_on || (vox.keyed() && !vox_blocked)
        };
        let state = control.update(Instant::now(), keyed, s.armed, device.is_some(), band);
        if voice_on && state != TxState::Transmit {
            link.voice.lock().unwrap().sending = None;
        }
        if s.tune {
            // The tone replaces the microphone.
            pending.clear();
            let n = (link.mic_rate * TUNE_CHUNK_S) as usize;
            let step = 2.0 * std::f64::consts::PI * s.tune_hz / link.mic_rate;
            // In CW the drive sets the level here (digital audio gets it in the modulator).
            let level = TUNE_LEVEL * if s.cw && !s.digital { s.drive } else { 1.0 };
            pending.extend((0..n).map(|_| {
                tune_phase = (tune_phase + step) % (2.0 * std::f64::consts::PI);
                level * tune_phase.sin() as f32
            }));
        }

        if state == TxState::Transmit
            && let Some(d) = device.as_mut()
        {
            if modulator.as_ref().is_none_or(|m| m.mode() != s.mode) {
                modulator = Some(SsbModulator::new(s.mode, link.mic_rate, link.rate));
            }
            let m = modulator.as_mut().expect("modulator");
            // Digital audio goes out as made: no microphone gain, no compressor.
            // Digital audio goes out as made, scaled by the drive (the CW keyer applies it
            // itself); no microphone gain, no compressor.
            m.mic_gain = if s.digital {
                s.drive
            } else if s.cw {
                1.0
            } else {
                db_to_gain(s.mic_gain_db)
            };
            m.compress = s.compress && !s.digital && !s.cw;
            m.set_offset(offset);
            let mut result = Ok(());
            if attenuation != s.attenuation_db {
                attenuation = s.attenuation_db;
                result = d.set_attenuation(attenuation);
            }
            if !on && result.is_ok() {
                result = d.set_powered(true).and_then(|_| d.write(&vec![Complex::default(); (link.rate * TX_LEAD_S) as usize]));
                on = true;
                error = None;
                // Switching on took a moment: the CW clock starts now, behind the lead.
                if cw_on {
                    cw_clock = Some((Instant::now(), 0));
                }
            }
            if result.is_ok() && !pending.is_empty() {
                let audio: Vec<f32> = pending.drain(..).collect();
                iq.clear();
                m.process(&audio, 1.0, &mut iq);
                meters.1 = meters.1.max(m.alc_db);
                meters.2 = meters.2.max(m.comp_db);
                link.selfcheck.push_tx(&m.baseband, link.mic_rate);
                result = d.write(&iq);
                sent.1 += iq.len();
            }
            let elapsed = sent.0.elapsed().as_secs_f64();
            if elapsed >= 1.0 {
                sent_rate = sent.1 as f64 / elapsed;
                sent = (Instant::now(), 0);
            }
            if let Err(e) = result {
                fail(&mut device, &mut error, e);
                on = false;
            }
        } else {
            if on {
                if let Some(d) = device.as_mut() {
                    let result = d.set_powered(false).and_then(|_| d.set_attenuation(TX_ATTENUATION_MAX));
                    d.stop();
                    if let Err(e) = result {
                        fail(&mut device, &mut error, e);
                    }
                }
                on = false;
                attenuation = f64::NAN;
                sent = (Instant::now(), 0);
                sent_rate = 0.0;
                delay.clear();
                modulator = None;
            }
            pending.clear();
        }

        // The receiver's sound while transmitting, and the recording of what comes back.
        link.listener.set_on_air(on);
        if on {
            last_on = Some(Instant::now());
        }
        let turned_down = last_on.is_some_and(|t| t.elapsed() < DUCK_HANG) && !link.listener.echo().0;
        link.duck.set(if turned_down { s.duck } else { 1.0 });

        let mut st = link.status.lock().unwrap();
        *st = TxStatus {
            state,
            mic_db: vox.level_db,
            vox_keyed: vox.keyed(),
            mic_peak_db: meters.0,
            alc_db: if on { meters.1 } else { 0.0 },
            comp_db: if on { meters.2 } else { 0.0 },
            remaining: control.remaining(Instant::now()),
            sent_rate,
            digital_started,
            digital_missed,
            error: error.clone(),
        };
        drop(st);
        if state != last_state || chunk.is_some() {
            last_state = state;
            (link.notify)();
        }
    }
    // Leaving: make sure nothing goes on transmitting.
    if let Some(d) = device.as_mut() {
        let _ = d.set_powered(false);
        let _ = d.set_attenuation(TX_ATTENUATION_MAX);
        d.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_about_20_ms() {
        assert_eq!(block_len(2.4e6), 46 * 1024);
        assert_eq!(block_len(250e3), 16 * 1024);
    }

    #[test]
    fn low_rate_fits_the_transponder() {
        use crate::bandplan::{RESERVED_HZ, UPLINK_HIGH_HZ, UPLINK_LOW_HZ, downlink};
        let c = StationConfig::default().with_rate(0.6e6);
        // The transponder within ±0.45 of the rate around the centre.
        assert!(10_490.01e6 - c.rx_center_hz < 0.45 * c.sample_rate);
        assert!(c.rx_center_hz - 10_489.49e6 < 0.45 * c.sample_rate);
        // DC and the transmit LO's leakage fall where nobody transmits.
        let (a, b) = RESERVED_HZ[1];
        assert!((a..b).contains(&c.rx_center_hz) && (a..b).contains(&downlink(c.tx_lo_hz)));
        // From the middle-beacon LO the transmitter reaches the whole uplink.
        assert_eq!(c.tx_rate(), 0.6e6);
        let reach = c.tx_rate() / 2.0 - TX_EDGE_HZ;
        assert!(UPLINK_HIGH_HZ - c.tx_lo_hz < reach && c.tx_lo_hz - UPLINK_LOW_HZ < reach);
        assert_eq!(c.with_rate(2.4e6), StationConfig::default());
    }

    #[test]
    fn default_band_fits_the_transponder() {
        let c = StationConfig::default();
        let lo = c.rx_center_hz - c.sample_rate / 2.0;
        let hi = c.rx_center_hz + c.sample_rate / 2.0;
        assert!(lo < 10_489.49e6 && hi > 10_490.01e6);
        // DC spur outside the transponder.
        assert!(c.rx_center_hz < crate::bandplan::DOWNLINK_LOW_HZ - 20e3);
        // The whole uplink is reachable from the transmit LO, which is outside it.
        let reach = c.sample_rate / 2.0 - TX_EDGE_HZ;
        assert!(c.tx_lo_hz < crate::bandplan::UPLINK_LOW_HZ);
        assert!(crate::bandplan::UPLINK_HIGH_HZ - c.tx_lo_hz < reach);
    }

    /// A transmitter that plays what it is given in real time, as a radio does: a queue
    /// `QUEUE_S` long, silence when it runs dry. Keeps the envelope per millisecond.
    struct Player {
        rate: f64,
        started: Instant,
        /// When the queued samples run out (s after `started`).
        end: f64,
        envelope: Arc<Mutex<Vec<f32>>>,
    }

    const QUEUE_S: f64 = 0.11;

    impl TxDevice for Player {
        fn set_frequency(&mut self, _: f64) -> Result<(), String> {
            Ok(())
        }
        fn set_attenuation(&mut self, _: f64) -> Result<(), String> {
            Ok(())
        }
        fn set_bandwidth(&mut self, _: f64) -> Result<(), String> {
            Ok(())
        }
        fn set_powered(&mut self, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn write(&mut self, samples: &[Complex<f32>]) -> Result<(), String> {
            let now = self.started.elapsed().as_secs_f64();
            self.end = self.end.max(now);
            {
                let mut e = self.envelope.lock().unwrap();
                for z in samples {
                    let ms = (self.end * 1e3) as usize;
                    if e.len() <= ms {
                        e.resize(ms + 1, 0.0);
                    }
                    e[ms] = e[ms].max(z.norm());
                    self.end += 1.0 / self.rate;
                }
            }
            if self.end - now > QUEUE_S {
                thread::sleep(Duration::from_secs_f64(self.end - now - QUEUE_S));
            }
            Ok(())
        }
        fn stop(&mut self) {}
    }

    /// Stretches of key-down and key-up (ms), from the first element to the last.
    fn elements(envelope: &[f32]) -> Vec<(bool, usize)> {
        let mut out: Vec<(bool, usize)> = Vec::new();
        for &v in envelope {
            let on = v > 0.2;
            match out.last_mut() {
                Some(l) if l.0 == on => l.1 += 1,
                None if !on => {}
                _ => out.push((on, 1)),
            }
        }
        if out.last().is_some_and(|l| !l.0) {
            out.pop();
        }
        out
    }

    /// A straight key worked by hand: the gaps go out as long as they were, although the
    /// radio has a queue of its own. In real time, so it is run alone:
    /// `cargo test --release --lib hand_keying -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn hand_keying_keeps_its_gaps() {
        let rate = 0.6e6;
        let envelope = Arc::new(Mutex::new(Vec::new()));
        let (dev_tx, devices) = mpsc::sync_channel::<Box<dyn TxDevice>>(1);
        dev_tx.send(Box::new(Player { rate, started: Instant::now(), end: 0.0, envelope: envelope.clone() })).unwrap();
        let keyer = Arc::new(Mutex::new(crate::keyer::Keyer::new(audio::RATE, 20.0)));
        let stop = Arc::new(AtomicBool::new(false));
        let settings = TxSettings { armed: true, cw: true, ..Default::default() };
        let link = TxLink {
            settings: Arc::new(Mutex::new(settings)),
            status: Arc::default(),
            devices,
            mic: None,
            mic_rate: audio::RATE,
            listener: Listener::new(ListenSettings { dial_hz: 0.0, mode: Mode::Cw, bandwidth_hz: 500.0, agc: Default::default(), notch: false, audio_rate: audio::RATE, volume: 0.0 }),
            selfcheck: SelfCheck::default(),
            digital: Arc::default(),
            keyer: keyer.clone(),
            voice: Arc::default(),
            sidetone: AudioBuffer::default(),
            duck: Volume::new(1.0),
            stop: stop.clone(),
            tx_lo_hz: 2_400.2e6,
            rate,
            notify: Arc::new(|| {}),
        };
        let t = thread::spawn(move || transmit(link));
        thread::sleep(Duration::from_millis(100));
        // Worked 80 ms down, 80 ms up; a busy computer makes it longer, so it is timed.
        let mut hand = Vec::new();
        for i in 0..12 {
            keyer.lock().unwrap().straight = i % 2 == 0;
            let since = Instant::now();
            thread::sleep(Duration::from_millis(80));
            hand.push(since.elapsed().as_millis() as i64);
        }
        thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        let e = elements(&envelope.lock().unwrap());
        println!("by hand {hand:?}\non the air {e:?}");
        assert_eq!(e.len(), 11, "six elements and the gaps between: {e:?}");
        // The first element may lose a little while the transmitter switches on.
        assert!(e[1..].iter().zip(&hand[1..]).all(|(&(_, ms), h)| (ms as i64 - h).abs() <= 25), "{e:?} for {hand:?}");
    }

    /// The whole station on the simulator, without sound devices: transmits with PTT
    /// and checks that the uplink signal comes back on the spectrum.
    /// `cargo test --release --lib station_on_simulator -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn station_on_simulator() {
        // QOALL_RATE=1.2e6 tries the low-rate set-up.
        let rate = std::env::var("QOALL_RATE").ok().and_then(|v| v.parse().ok()).unwrap_or(2.4e6);
        let config = StationConfig { microphone: Some("none".into()), speaker: Some("none".into()), ..Default::default() }.with_rate(rate);
        let listen = ListenSettings { dial_hz: 0.0, mode: Mode::Usb, bandwidth_hz: 2.4e3, agc: Default::default(), notch: false, audio_rate: 48e3, volume: 1.0 };
        let engine = Engine::start(config, listen, TxSettings::default(), 0.5, || {});
        let started = Instant::now();
        let mut frames = 0;
        while started.elapsed() < Duration::from_secs(8) {
            match engine.events.recv_timeout(Duration::from_secs(2)) {
                Ok(Event::Opened { model, tx, .. }) => println!("opened {model}, tx {tx:?}"),
                Ok(Event::Frame(_)) => frames += 1,
                Ok(Event::Rate(r)) => println!("rate {r:.0}"),
                Ok(Event::Error(e)) => panic!("{e}"),
                Err(e) => panic!("{e}"),
            }
        }
        println!("{frames} frames, beacon {:?}", *engine.beacon.lock().unwrap());
        assert!(frames > 100);
        let correction = engine.correction().expect("beacon lock");
        assert!((correction - 3_000.0).abs() < 100.0, "beacon correction {correction}");

        // Tune tone on 10489.700 (USB): it must come back at 10489.701.
        let dial = 10_489.700e6;
        let lo = engine.config.lnb_lo_hz;
        {
            let mut tx = engine.tx.lock().unwrap();
            tx.uplink_hz = crate::bandplan::uplink(dial);
            tx.armed = true;
            tx.tune = true;
        }
        engine.selfcheck.set_expected(Some(dial - lo - correction));
        engine.selfcheck.set_beacon(Some(crate::bandplan::BEACONS_HZ[1] - lo - correction));
        let tone_if = dial + TUNE_HZ + crate::sim::TX_ERROR_HZ - lo - correction;
        *engine.view.lock().unwrap() = View { offset_hz: tone_if - engine.config.center_if(), span_hz: 12e3 };
        let started = Instant::now();
        let mut last = None;
        while started.elapsed() < Duration::from_secs(3) {
            if let Ok(Event::Frame(f)) = engine.events.recv_timeout(Duration::from_secs(2)) {
                last = Some(f);
            }
        }
        println!("tx status {:?}", engine.tx_status.lock().unwrap());
        assert!(engine.tx_status.lock().unwrap().sent_rate > 0.95 * engine.config.tx_rate(), "the radio is fed in real time");
        let f = last.expect("frame");
        let peak = f.db.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap();
        let at = f.lo_hz + (peak.0 as f64 + 0.5) / f.db.len() as f64 * (f.hi_hz - f.lo_hz);
        let mut sorted = f.db.clone();
        sorted.sort_by(f32::total_cmp);
        let median = sorted[sorted.len() / 2];
        println!("peak {:.1} dB over the median at {:+.0} Hz from the expected place", peak.1 - median, at - tone_if);
        assert!(peak.1 - median > 20.0 && (at - tone_if).abs() < 60.0);
        assert_eq!(engine.tx_status.lock().unwrap().state, TxState::Transmit);

        // The strength over the middle beacon, and again with 10 dB less.
        let strength = || {
            let started = Instant::now();
            loop {
                if let Some(p) = engine.selfcheck.power() {
                    return p.over_beacon_db;
                }
                assert!(started.elapsed() < Duration::from_secs(8), "no strength reading");
                let _ = engine.events.recv_timeout(Duration::from_millis(200));
            }
        };
        let first = strength();
        engine.tx.lock().unwrap().attenuation_db += 10.0;
        engine.selfcheck.power_changed();
        let second = strength();
        println!("over the beacon: {first:.1} dB, then {second:.1} dB");
        assert!((first - second - 10.0).abs() < 1.0);

        // End of the transmission: the self check measures the transmitter's error.
        engine.tx.lock().unwrap().tune = false;
        let started = Instant::now();
        while engine.selfcheck.latest().is_none() && started.elapsed() < Duration::from_secs(5) {
            let _ = engine.events.recv_timeout(Duration::from_millis(200));
        }
        let m = engine.selfcheck.latest().expect("a self-check measurement");
        println!("self check {m:?}");
        assert!((m.estimate.offset_hz - crate::sim::TX_ERROR_HZ).abs() < 10.0);
    }

    /// An FT8 transmission scheduled at the next slot comes back from the simulated
    /// satellite and decodes: `cargo test --release --lib digital_on_simulator -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn digital_on_simulator() {
        use crate::ft8::{FT8, encode};
        let config = StationConfig { microphone: Some("none".into()), speaker: Some("none".into()), ..Default::default() }.with_rate(0.6e6);
        let listen = ListenSettings { dial_hz: 0.0, mode: Mode::Usb, bandwidth_hz: 2.4e3, agc: Default::default(), notch: false, audio_rate: 48e3, volume: 1.0 };
        let engine = Engine::start(config, listen, TxSettings::default(), 0.5, || {});
        // Wait for the beacon lock, then put FT8 on its dial.
        let started = Instant::now();
        while engine.correction().is_none() && started.elapsed() < Duration::from_secs(10) {
            let _ = engine.events.recv_timeout(Duration::from_millis(200));
        }
        let dial = 10_489.540e6;
        let lo = engine.config.lnb_lo_hz;
        let correction = engine.correction().expect("beacon lock");
        engine.ft8.set_dial(Some(dial - lo - correction));
        {
            let mut tx = engine.tx.lock().unwrap();
            tx.uplink_hz = crate::bandplan::uplink(dial);
            tx.armed = true;
            tx.digital = true;
        }
        let text = "CQ TA4SO KM46";
        let audio = encode::waveform(&FT8, &encode::tones(&FT8, text).unwrap(), 1_500.0, engine.mic_rate, 0.9);
        let slot = (now_utc() / 15.0).floor() + 1.0;
        engine.digital.lock().unwrap().job = Some(DigitalJob { id: 7, start_utc: slot * 15.0 + 0.5, max_late_s: 1.0, whole_within_s: 1.0, audio: Arc::new(audio) });
        println!("transmitting in slot {slot}, {:.1} s from now", slot * 15.0 + 0.5 - now_utc());
        let deadline = Instant::now() + Duration::from_secs(40);
        let mut found = None;
        while Instant::now() < deadline && found.is_none() {
            let _ = engine.events.recv_timeout(Duration::from_millis(200));
            found = engine.ft8.messages().into_iter().find(|m| m.text == text);
        }
        let st = engine.tx_status.lock().unwrap().clone();
        println!("status {st:?}");
        let m = found.expect("own FT8 transmission decoded");
        println!("decoded {m:?}");
        assert_eq!(st.digital_started, Some(7));
        assert_eq!(m.slot as f64, slot * 15.0);
        // The simulated transmitter is off by TX_ERROR_HZ. FT8 resolves 6.25 Hz, and the
        // simulated LNB drifts on between the beacon reading and the slot: two steps.
        assert!((m.audio_hz - (1_500.0 + crate::sim::TX_ERROR_HZ)).abs() < 15.0, "{}", m.audio_hz);
    }

    /// CW from the keyer comes down on the dial (plus the simulated transmitter error):
    /// `cargo test --release --lib cw_on_simulator -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn cw_on_simulator() {
        let config = StationConfig { microphone: Some("none".into()), speaker: Some("none".into()), ..Default::default() }.with_rate(0.6e6);
        let listen = ListenSettings { dial_hz: 0.0, mode: Mode::Cw, bandwidth_hz: 500.0, agc: Default::default(), notch: false, audio_rate: 48e3, volume: 0.0 };
        let engine = Engine::start(config, listen, TxSettings::default(), 0.0, || {});
        let started = Instant::now();
        while engine.correction().is_none() && started.elapsed() < Duration::from_secs(10) {
            let _ = engine.events.recv_timeout(Duration::from_millis(200));
        }
        let correction = engine.correction().expect("beacon lock");
        let dial = 10_489.620e6;
        let lo = engine.config.lnb_lo_hz;
        {
            let mut tx = engine.tx.lock().unwrap();
            tx.uplink_hz = crate::bandplan::uplink(dial);
            tx.armed = true;
            tx.cw = true;
        }
        engine.keyer.lock().unwrap().send("VVV VVV VVV");
        let expected = dial + crate::sim::TX_ERROR_HZ - lo - correction;
        *engine.view.lock().unwrap() = View { offset_hz: expected - engine.config.center_if(), span_hz: 6e3 };
        let started = Instant::now();
        let mut best: Option<(f32, f64)> = None;
        while started.elapsed() < Duration::from_secs(4) {
            if let Ok(Event::Frame(f)) = engine.events.recv_timeout(Duration::from_secs(1)) {
                let (i, &v) = f.db.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap();
                let at = f.lo_hz + (i as f64 + 0.5) / f.db.len() as f64 * (f.hi_hz - f.lo_hz);
                let mut sorted = f.db.clone();
                sorted.sort_by(f32::total_cmp);
                let over = v - sorted[sorted.len() / 2];
                if best.is_none_or(|b| over > b.0) {
                    best = Some((over, at));
                }
            }
        }
        let st = engine.tx_status.lock().unwrap().clone();
        let (over, at) = best.expect("frames");
        println!("CW peak {over:.1} dB at {:+.0} Hz from the dial; status {st:?}", at - expected);
        assert!(over > 20.0 && (at - expected).abs() < 30.0);
    }
}
