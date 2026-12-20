//! The QO-ALL window: the receiver's controls at the left, the transmitter's at the right,
//! and between them the two frequency displays, the transponder's spectrum and waterfall,
//! the decoders and the log.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Align2, Color32, ColorImage, CornerRadius, FontId, Rect, RichText, Sense, Stroke, TextureHandle, TextureOptions, pos2, vec2};

use qo_all::bandplan::{self, Refusal};
use qo_all::beacon::BeaconStatus;
use qo_all::demod::{AgcSpeed, Mode};
use qo_all::engine::{DeviceChoice, Engine, Event, StationConfig, TxSettings};
use qo_all::iio;
use qo_all::rigctl::{self, RigCommand, RigState, Rigctl};
use qo_all::{adif, geo, voice, wsjtx};
use qo_all::listen::ListenSettings;
use qo_all::source::{FRAME_POINTS, Frame, OVERVIEW_POINTS, View};
use qo_all::ft8::{FT4, FT8, Protocol};
use qo_all::tune;
use qo_all::vox::{Blocked, TxState, VoxSettings};

use qo_all::serialio::{KeyInput, PttLine, SerialConfig, SerialIo};

use crate::ftpanel::{self, FtPanel};
use crate::logpanel::{LogPanel, Station};
use crate::settings::Settings;
use crate::ui::{self, palette::*};

/// The transponder as shown when not zoomed in (Hz).
const FULL_VIEW: (f64, f64) = (10_489.490e6, 10_490.010e6);
/// Zoom spans (Hz); None shows the whole transponder.
const ZOOMS: [Option<f64>; 3] = [None, Some(60e3), Some(12e3)];
const WATERFALL_ROWS: usize = 300;
/// Levels from the noise to the brightest colour of the waterfall (dB): less of them shows
/// weak signals stronger.
const WF_SPAN: f32 = 45.0;
const WF_SPANS: (f32, f32) = (15.0, 70.0);
/// Where its colours begin over the noise floor (dB).
const WF_BASE: f32 = -7.0;
const WF_BASES: (f32, f32) = (-24.0, 10.0);
/// Lines of the band strip, and the time each stands for (s).
const STRIP_ROWS: usize = 36;
const STRIP_ROW_S: f32 = 0.5;
/// Width of the columns at the window's sides, and of the scales left of the spectrum.
const COLUMN: f32 = 240.0;
const GUTTER: f32 = 36.0;
/// How fast the peak trace falls (dB/s).
const PEAK_FALL: f32 = 2.5;
/// FT8 and FT4 dial on QO-100 (downlink, Hz).
const FT_DIAL_HZ: f64 = 10_489.540e6;
/// Sample rate for radios on Ethernet: a Pluto there takes only about 5 MB/s, and the
/// transmitter needs it at the receiver's rate. 0.6 MS/s still covers the transponder
/// (±250 kHz around the middle beacon).
const LOW_RATE: f64 = 0.6e6;
/// Modes offered: SSB on QO-100 is USB only.
const MODES: [Mode; 2] = [Mode::Usb, Mode::Cw];
/// Stronger than the middle beacon by more than this (dB) is told.
const OVER_BEACON_DB: f32 = 1.0;
/// Largest transmit attenuation offered on the slider (dB).
const MAX_ATTENUATION: f64 = 60.0;

#[derive(Clone, Copy, PartialEq)]
enum Lang {
    En,
    Tr,
}

/// The receiver's sound while transmitting.
#[derive(Clone, Copy, PartialEq)]
enum OnTx {
    Full,
    Low,
    Mute,
}

impl OnTx {
    const ALL: [OnTx; 3] = [OnTx::Full, OnTx::Low, OnTx::Mute];

    fn name(self) -> &'static str {
        match self {
            OnTx::Full => "full",
            OnTx::Low => "low",
            OnTx::Mute => "mute",
        }
    }

    /// Factor on the received audio (low: 15 dB down).
    fn gain(self) -> f32 {
        match self {
            OnTx::Full => 1.0,
            OnTx::Low => 0.178,
            OnTx::Mute => 0.0,
        }
    }
}

/// Receive filter widths offered (Hz).
const SSB_WIDTHS: [f64; 6] = [1_500.0, 1_800.0, 2_100.0, 2_400.0, 2_700.0, 3_000.0];
const CW_WIDTHS: [f64; 6] = [100.0, 200.0, 300.0, 500.0, 800.0, 1_200.0];

#[derive(Clone, Copy, PartialEq)]
enum DecoderTab {
    Ft8,
    Ft4,
    Cw,
}

/// The kinds of radio offered in the settings.
#[derive(Clone, Copy, PartialEq)]
enum RadioKind {
    Simulator,
    Iio,
    RtlUsb,
    RtlTcp,
    HackRf,
}

impl RadioKind {
    fn of(d: &DeviceChoice) -> Self {
        match d {
            DeviceChoice::Simulator => Self::Simulator,
            DeviceChoice::Iio(_) => Self::Iio,
            DeviceChoice::RtlSdr(_) => Self::RtlUsb,
            DeviceChoice::RtlTcp(_) => Self::RtlTcp,
            DeviceChoice::HackRf(_) => Self::HackRf,
        }
    }
}

/// The allowed sample rate nearest to `rate`.
fn fit_rate(device: &DeviceChoice, rate: f64) -> f64 {
    device.rates().iter().copied().min_by(|a, b| (a - rate).abs().total_cmp(&(b - rate).abs())).unwrap_or(rate)
}

/// The filter width offered nearest to `width`.
fn fit_width(widths: &[f64], width: f64) -> f64 {
    widths.iter().copied().min_by(|a, b| (a - width).abs().total_cmp(&(b - width).abs())).unwrap_or(width)
}

/// Colour of a level `db` over the noise floor: the colours begin at `base` and end `span`
/// dB higher.
fn waterfall_color(db: f32, base: f32, span: f32) -> Color32 {
    if db.is_nan() { ui::colormap(0.0) } else { ui::colormap((db - base) / span) }
}

pub struct App {
    settings: Settings,
    lang: Lang,
    config: StationConfig,
    engine: Option<Engine>,
    /// What the radio said when it opened, or why it did not.
    model: Option<String>,
    tx_capable: Option<Result<(), String>>,
    warning: Option<String>,
    /// Shown after the sample rate was changed for the radio on its own.
    rate_notice: Option<String>,
    /// Added to the estimated dBm (dB), from a calibration against a known level.
    dbm_cal: f32,
    /// The receive level, smoothed (dBm).
    meter_dbm: f32,
    /// The S-meter's needle: signal over the noise floor, smoothed (dB).
    snr: f32,
    /// The level fed in for a calibration (dBm).
    cal_known_dbm: f32,
    error: Option<String>,
    rate: f64,
    /// Last known converter correction (Hz), kept for the next start.
    correction: f64,

    /// Dial frequencies on the downlink (Hz); the transmitter uses `tx_dial` only when
    /// not linked to the receiver.
    rx_dial: f64,
    tx_dial: f64,
    linked: bool,
    mode: Mode,
    auto_lock: bool,
    /// Added to the uplink frequency to make up for the radio's own error (Hz).
    tx_correction: f64,
    /// Receive and transmit offsets from the dials (Hz), for small differences between
    /// the two: each applies only while switched on.
    rit_on: bool,
    rit: f64,
    xit_on: bool,
    xit: f64,
    /// Whether the self check's measurements correct the uplink by themselves, the last
    /// measurement, and the one already applied.
    auto_uplink: bool,
    last_measurement: Option<qo_all::selfcheck::Measurement>,
    applied_measurement: u64,

    armed: bool,
    ptt_latched: bool,
    tune: bool,
    /// Digital and CW audio level (0..1).
    drive: f32,
    /// CW: words per minute and the text box.
    cw_wpm: f64,
    cw_text: String,
    /// The country file path being edited in the settings.
    edit_cty: String,
    attenuation: f64,
    mic_gain_db: f32,
    compress: bool,
    vox: VoxSettings,
    time_out_s: u32,
    volume: f32,
    /// Speaker off without losing the volume set.
    muted: bool,
    /// Receive filter widths (Hz), AGC, and the receiver's sound while transmitting.
    ssb_width: f64,
    cw_width: f64,
    agc: AgcSpeed,
    /// Automatic notch (SSB).
    notch: bool,
    on_tx: OnTx,
    /// What the last strength reading was taken with: attenuation, drive, gain, mode.
    power_set: (f64, f32, f32, bool, Mode, bool),
    /// Recorded voice messages, and the one being recorded.
    clips: [Option<std::sync::Arc<Vec<f32>>>; voice::SLOTS],
    recording: Option<usize>,
    /// Other programs: rigctld and WSJT-X's UDP messages (port, when on), why one could
    /// not start, and what they asked for (keying, the mode's name they use).
    rig_port: u16,
    rig_on: bool,
    rig: Option<Rigctl>,
    udp_port: u16,
    udp_on: bool,
    udp: Option<wsjtx::Link>,
    link_errors: [Option<String>; 2],
    rig_ptt: bool,
    rig_packet: bool,
    /// Slots of FT8 and FT4 already sent to the other programs.
    udp_slots: [Option<u64>; 2],

    zoom: usize,
    /// Centre of the zoomed view (downlink, Hz).
    zoom_center: f64,
    /// Smoothed spectrum line, its band (downlink, Hz) and noise floor.
    line: Vec<f32>,
    line_band: (f64, f64),
    floor: f32,
    /// Peak trace over the line, when it was last moved, and whether it is shown.
    peaks: Vec<f32>,
    peaks_at: std::time::Instant,
    peak_hold: bool,
    /// The waterfall's levels over the noise floor (NaN: nothing yet), its span and the
    /// picture made of them.
    waterfall_db: Vec<f32>,
    wf_span: f32,
    wf_base: f32,
    waterfall: ColorImage,
    waterfall_tex: Option<TextureHandle>,
    /// Time from one spectrum line to the next (s), smoothed.
    frame_s: f32,
    /// The strip with the whole transponder: its picture, its band (downlink, Hz), its
    /// noise floor, and the line being gathered (the strongest of half a second).
    strip: ColorImage,
    strip_tex: Option<TextureHandle>,
    strip_band: (f64, f64),
    strip_floor: f32,
    strip_line: Vec<f32>,
    strip_at: std::time::Instant,
    /// The VOX adjustments are shown.
    vox_open: bool,

    tab: DecoderTab,
    ft4_on: bool,
    show_settings: bool,
    /// Settings being edited before they are applied.
    edit_kind: RadioKind,
    edit_uri: String,
    edit_rtl_index: u32,
    edit_rtl_tcp: String,
    edit_hackrf: String,
    edit_tx_enabled: bool,
    /// The antenna/SWR warning is open, waiting for an answer.
    tx_warning: bool,
    edit_ppm: f64,
    rtl_found: Vec<(u32, String)>,
    hackrf_found: Vec<String>,
    /// PTT out and the CW key in on serial ports, and their settings being edited.
    serial: SerialIo,
    edit_serial: SerialConfig,
    ports: Vec<(String, String)>,
    edit_lnb_mhz: f64,
    edit_gain: f64,
    edit_auto_gain: bool,
    edit_rate: f64,
    usb_found: Vec<(String, String)>,
    mics: Vec<qo_all::audio::OutputDevice>,
    /// FT8 or FT4 (the receiver then works in USB on the FT dial), and the SSB dial to
    /// go back to.
    digital: Option<&'static Protocol>,
    ssb_dial: f64,
    ft: FtPanel,
    /// The log window, always at the bottom.
    log: LogPanel,
    edit_call: String,
    edit_grid: String,
    edit_log: String,
    speakers: Vec<qo_all::audio::OutputDevice>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext) -> Self {
        let s = Settings::load();
        // Dark ("night" in the settings file) or light ("paper") theme.
        ui::palette::set_light(s.text("theme").as_deref() == Some("paper"));
        ui::set_up(&cc.egui_ctx);
        let lang = match s.text("lang").as_deref() {
            Some("en") => Lang::En,
            Some("tr") => Lang::Tr,
            _ => {
                if sys_locale::get_locale().is_some_and(|l| l.starts_with("tr")) {
                    Lang::Tr
                } else {
                    Lang::En
                }
            }
        };
        let device = DeviceChoice::parse(&s.text("device").unwrap_or_default());
        let defaults = StationConfig::default();
        // Ethernet links carry too little for 2.4 MS/s both ways: the low rate there.
        let rate = s.get("sample_rate").unwrap_or(if matches!(device, DeviceChoice::Iio(ref u) if u.starts_with("ip:")) { LOW_RATE } else { 2.4e6 });
        // An earlier rate the radio is no longer used at (1.2 MS/s was too much for an
        // Ethernet link) becomes the nearest one offered now.
        let rate = fit_rate(&device, rate);
        let config = StationConfig {
            device,
            lnb_lo_hz: s.get("lnb_lo_hz").unwrap_or(defaults.lnb_lo_hz),
            rx_gain: if s.get("rx_auto_gain").unwrap_or(false) { None } else { Some(s.get("rx_gain").unwrap_or(40.0)) },
            microphone: s.text("microphone"),
            speaker: s.text("speaker"),
            tx_enabled: s.get("tx_enabled").unwrap_or(true),
            ppm: s.get("ppm").unwrap_or(0.0),
            ..defaults
        }
        .with_rate(rate);
        let serial_config = SerialConfig {
            ptt_port: s.text("ptt_port").unwrap_or_default(),
            ptt_line: PttLine::from_name(&s.text("ptt_line").unwrap_or_default()),
            key_port: s.text("key_port").unwrap_or_default(),
            key_input: KeyInput::from_name(&s.text("key_input").unwrap_or_default()),
        };
        // LSB is not used on QO-100: a saved LSB becomes USB.
        let mode = s.text("mode").and_then(|m| Mode::from_name(&m)).filter(|m| MODES.contains(m)).unwrap_or(Mode::Usb);
        let tx_defaults = TxSettings::default();
        let vox = VoxSettings {
            enabled: s.get("vox").unwrap_or(false),
            threshold_db: s.get("vox_threshold_db").unwrap_or(-32.0),
            hang_ms: s.get("vox_hang_ms").unwrap_or(600),
            preroll_ms: s.get("vox_preroll_ms").unwrap_or(150),
            anti_vox_db: s.get("anti_vox_db"),
        };
        let rx_dial = s.get("rx_dial_hz").unwrap_or(10_489.725e6);
        let mut app = Self {
            lang,
            correction: s.get("correction_hz").unwrap_or(0.0),
            rx_dial,
            tx_dial: s.get("tx_dial_hz").unwrap_or(rx_dial),
            linked: s.get("linked").unwrap_or(true),
            mode,
            auto_lock: s.get("auto_lock").unwrap_or(true),
            tx_correction: s.get("tx_correction_hz").unwrap_or(0.0),
            rit_on: s.get("rit_on").unwrap_or(false),
            rit: s.get("rit_hz").unwrap_or(0.0),
            xit_on: s.get("xit_on").unwrap_or(false),
            xit: s.get("xit_hz").unwrap_or(0.0),
            auto_uplink: s.get("auto_uplink").unwrap_or(true),
            last_measurement: None,
            applied_measurement: 0,
            armed: false,
            ptt_latched: false,
            tune: false,
            drive: s.get("drive").unwrap_or(1.0),
            cw_wpm: s.get("cw_wpm").unwrap_or(20.0),
            cw_text: String::new(),
            edit_cty: s.text("cty_path").unwrap_or_default(),
            attenuation: s.get("tx_attenuation_db").unwrap_or(tx_defaults.attenuation_db),
            mic_gain_db: s.get("mic_gain_db").unwrap_or(0.0),
            compress: s.get("compress").unwrap_or(false),
            vox,
            time_out_s: s.get("time_out_s").unwrap_or(180),
            volume: s.get("volume").unwrap_or(0.4),
            muted: s.get("muted").unwrap_or(false),
            ssb_width: fit_width(&SSB_WIDTHS, s.get("ssb_width_hz").unwrap_or(Mode::Usb.default_bandwidth())),
            cw_width: fit_width(&CW_WIDTHS, s.get("cw_width_hz").unwrap_or(Mode::Cw.default_bandwidth())),
            agc: s.text("agc").and_then(|a| AgcSpeed::from_name(&a)).unwrap_or_default(),
            notch: s.get("notch").unwrap_or(false),
            power_set: (f64::NAN, 0.0, 0.0, false, mode, false),
            clips: std::array::from_fn(|i| voice::path(i).and_then(|p| voice::load(&p, qo_all::audio::RATE)).map(std::sync::Arc::new)),
            recording: None,
            rig_port: s.get("rigctld_port").unwrap_or(rigctl::PORT),
            rig_on: s.get("rigctld").unwrap_or(false),
            rig: None,
            udp_port: s.get("wsjtx_port").unwrap_or(wsjtx::PORT),
            udp_on: s.get("wsjtx_udp").unwrap_or(false),
            udp: None,
            link_errors: [None, None],
            rig_ptt: false,
            rig_packet: false,
            udp_slots: [None, None],
            on_tx: s.text("rx_on_tx").and_then(|t| OnTx::ALL.into_iter().find(|o| o.name() == t)).unwrap_or(OnTx::Full),
            zoom: s.get("zoom").unwrap_or(0).min(ZOOMS.len() - 1),
            zoom_center: rx_dial,
            line: Vec::new(),
            line_band: FULL_VIEW,
            floor: -100.0,
            peaks: Vec::new(),
            peaks_at: std::time::Instant::now(),
            peak_hold: s.get("peak_hold").unwrap_or(false),
            waterfall_db: vec![f32::NAN; FRAME_POINTS * WATERFALL_ROWS],
            wf_span: s.get::<f32>("waterfall_span_db").unwrap_or(WF_SPAN).clamp(WF_SPANS.0, WF_SPANS.1),
            waterfall: ColorImage::new([FRAME_POINTS, WATERFALL_ROWS], vec![ui::colormap(0.0); FRAME_POINTS * WATERFALL_ROWS]),
            waterfall_tex: None,
            wf_base: s.get::<f32>("waterfall_bright_from_db").unwrap_or(WF_BASE).clamp(WF_BASES.0, WF_BASES.1),
            frame_s: 0.04,
            strip: ColorImage::new([OVERVIEW_POINTS, STRIP_ROWS], vec![ui::colormap(0.0); OVERVIEW_POINTS * STRIP_ROWS]),
            strip_tex: None,
            strip_band: FULL_VIEW,
            strip_floor: f32::NAN,
            strip_line: Vec::new(),
            strip_at: std::time::Instant::now(),
            vox_open: s.get("vox_open").unwrap_or(false),
            tab: match s.text("decoder_tab").as_deref() {
                Some("FT4") => DecoderTab::Ft4,
                Some("CW") => DecoderTab::Cw,
                _ => DecoderTab::Ft8,
            },
            ft4_on: s.get("ft4").unwrap_or(false),
            show_settings: false,
            edit_kind: RadioKind::of(&config.device),
            edit_uri: match &config.device {
                DeviceChoice::Iio(u) => u.clone(),
                _ => s.text("last_uri").unwrap_or_else(|| "ip:192.168.2.1".into()),
            },
            edit_rtl_index: match config.device {
                DeviceChoice::RtlSdr(i) => i,
                _ => 0,
            },
            edit_rtl_tcp: match &config.device {
                DeviceChoice::RtlTcp(a) => a.clone(),
                _ => s.text("last_rtl_tcp").unwrap_or_default(),
            },
            edit_hackrf: match &config.device {
                DeviceChoice::HackRf(Some(sn)) => sn.clone(),
                _ => String::new(),
            },
            edit_tx_enabled: config.tx_enabled,
            tx_warning: false,
            edit_ppm: config.ppm,
            rtl_found: Vec::new(),
            hackrf_found: Vec::new(),
            serial: SerialIo::start(serial_config.clone()),
            edit_serial: serial_config,
            ports: Vec::new(),
            edit_lnb_mhz: config.lnb_lo_hz / 1e6,
            edit_gain: config.rx_gain.unwrap_or(40.0),
            edit_auto_gain: config.rx_gain.is_none(),
            edit_rate: config.sample_rate,
            usb_found: Vec::new(),
            mics: qo_all::audio::input_devices(),
            // The last mode, FT8/FT4 included.
            digital: match s.text("digital").as_deref() {
                Some("FT8") => Some(&FT8),
                Some("FT4") => Some(&FT4),
                _ => None,
            },
            ssb_dial: s.get("ssb_dial_hz").unwrap_or(rx_dial),
            log: LogPanel::new(s.text("adif_path").map(std::path::PathBuf::from).unwrap_or_else(ftpanel::default_log)),
            ft: FtPanel::new(&s),
            edit_call: s.text("my_call").unwrap_or_default(),
            edit_grid: s.text("my_grid").unwrap_or_default(),
            edit_log: s.text("adif_path").unwrap_or_else(|| ftpanel::default_log().display().to_string()),
            speakers: qo_all::audio::output_devices(),
            config,
            engine: None,
            model: None,
            tx_capable: None,
            warning: None,
            rate_notice: None,
            dbm_cal: s.get("dbm_cal_db").unwrap_or(0.0),
            meter_dbm: -160.0,
            snr: 0.0,
            cal_known_dbm: -80.0,
            error: None,
            rate: 0.0,
            settings: s,
        };
        app.log.folded = app.settings.get("log_folded").unwrap_or(false);
        // Starting in FT8/FT4: the receiver on the FT dial.
        if app.digital.is_some() && (app.rx_dial - FT_DIAL_HZ).abs() > 3e3 {
            app.rx_dial = FT_DIAL_HZ;
            app.zoom_center = FT_DIAL_HZ;
            app.linked = true;
        }
        app.start(&cc.egui_ctx);
        app.open_links(&cc.egui_ctx);
        app
    }

    fn t(&self, en: &'static str, tr: &'static str) -> &'static str {
        if self.lang == Lang::Tr { tr } else { en }
    }

    fn start(&mut self, ctx: &egui::Context) {
        self.serial.attach(None);
        self.engine = None;
        self.model = None;
        self.tx_capable = None;
        self.warning = None;
        self.error = None;
        self.rate = 0.0;
        self.armed = false;
        self.ptt_latched = false;
        self.tune = false;
        self.rig_ptt = false;
        self.recording = None;
        self.udp_slots = [None, None];
        self.power_set.0 = f64::NAN;
        // The new station's measurements count from one again.
        self.applied_measurement = 0;
        // Nothing of the previous radio stays on screen (a failed connection must not
        // look like a working one).
        self.line.clear();
        self.clear_waterfall();
        self.strip.pixels.fill(ui::colormap(0.0));
        self.strip_line.clear();
        self.strip_floor = f32::NAN;
        self.strip_tex = None;
        let listen = ListenSettings { dial_hz: 0.0, mode: self.mode, bandwidth_hz: self.rx_width(), agc: self.agc, notch: false, audio_rate: 48e3, volume: self.volume };
        let ctx = ctx.clone();
        let engine = Engine::start(self.config.clone(), listen, TxSettings::default(), self.volume, move || ctx.request_repaint());
        self.serial.attach(Some(engine.serial_station()));
        self.engine = Some(engine);
        self.sync();
    }

    fn clear_waterfall(&mut self) {
        self.waterfall_db.fill(f32::NAN);
        self.peaks.clear();
        self.paint_waterfall();
    }

    /// The whole waterfall in the colours and the contrast of now.
    fn paint_waterfall(&mut self) {
        for (px, &v) in self.waterfall.pixels.iter_mut().zip(&self.waterfall_db) {
            *px = waterfall_color(v, self.wf_base, self.wf_span);
        }
        if let Some(tex) = &mut self.waterfall_tex {
            tex.set(self.waterfall.clone(), TextureOptions::LINEAR);
        }
    }

    /// Switches between the dark and the light theme.
    fn set_theme(&mut self, ctx: &egui::Context, paper: bool) {
        ui::palette::set_light(paper);
        ui::apply_theme(ctx);
        self.paint_waterfall();
        self.settings.set("theme", if paper { "paper" } else { "night" });
        self.save();
    }

    /// Width of the receive filter (Hz). In FT8/FT4 the whole segment is listened to.
    fn rx_width(&self) -> f64 {
        match self.mode {
            _ if self.digital.is_some() => self.mode.default_bandwidth(),
            Mode::Cw => self.cw_width,
            _ => self.ssb_width,
        }
    }

    /// The volume the speaker plays at.
    fn speaker_volume(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }

    /// A level in dBFS as dBm at the radio's antenna input (after the LNB): the radio's
    /// full scale at 0 dB gain, less the receive gain, plus the calibration. Estimated
    /// (automatic gain counts as 40 dB) until calibrated.
    fn dbm(&self, dbfs: f32) -> f32 {
        let full_scale = match self.config.device {
            DeviceChoice::Iio(_) => -5.0,
            DeviceChoice::RtlSdr(_) | DeviceChoice::RtlTcp(_) => -10.0,
            DeviceChoice::HackRf(_) => -5.0,
            DeviceChoice::Simulator => 0.0,
        };
        dbfs + full_scale - self.config.rx_gain.unwrap_or(40.0) as f32 + self.dbm_cal
    }

    /// Signal to noise in the receiver's passband, as on the spectrum: its strongest
    /// point over the noise floor (dB). Needs no calibration.
    fn snr_db(&self) -> Option<f32> {
        let n = self.line.len();
        if n < 2 {
            return None;
        }
        let (lo, hi) = self.line_band;
        let (pa, pb) = self.mode.passband(self.rx_width());
        let listen = self.rx_listen();
        let index = |hz: f64| (((hz - lo) / (hi - lo)) * n as f64).floor();
        let (a, b) = (index(listen + pa), index(listen + pb));
        if b < 0.0 || a >= n as f64 {
            return None;
        }
        let (a, b) = (a.max(0.0) as usize, (b.max(a) as usize).min(n - 1));
        let peak = self.line[a..=b].iter().copied().fold(f32::MIN, f32::max);
        Some((peak - self.floor).max(0.0))
    }

    fn correction_now(&self) -> f64 {
        self.engine.as_ref().and_then(|e| e.correction()).unwrap_or(self.correction)
    }

    fn tx_downlink(&self) -> f64 {
        if self.linked { self.rx_dial } else { self.tx_dial }
    }

    /// Where the receiver listens: the dial plus the RIT.
    fn rx_listen(&self) -> f64 {
        self.rx_dial + if self.rit_on { self.rit } else { 0.0 }
    }

    /// Where the transmitted signal comes down: the transmit dial plus the XIT.
    fn tx_signal(&self) -> f64 {
        self.tx_downlink() + if self.xit_on { self.xit } else { 0.0 }
    }

    fn uplink(&self) -> f64 {
        bandplan::uplink(self.tx_signal()) + self.tx_correction
    }

    /// Band plan check of the transmitted signal (in FT8/FT4 only its tones).
    fn tx_band(&self) -> Result<(), Refusal> {
        let d = self.tx_signal();
        match self.digital {
            Some(p) => bandplan::check(d + self.ft.audio_hz, d + self.ft.audio_hz + FtPanel::signal_width(p)),
            // CW: the carrier on the dial and its keying sidebands.
            None if self.mode == Mode::Cw => bandplan::check(d - 100.0, d + 100.0),
            None => bandplan::check(d + qo_all::tx::AUDIO_LOW, d + qo_all::tx::AUDIO_HIGH),
        }
    }

    /// Switches between the voice modes and FT8/FT4.
    fn set_digital(&mut self, d: Option<&'static Protocol>) {
        if d.is_some() && self.digital.is_none() {
            self.ssb_dial = self.rx_dial;
            self.tune_rx(FT_DIAL_HZ);
            self.linked = true;
            self.mode = Mode::Usb;
        }
        if d.is_none() && self.digital.is_some() {
            self.ft.halt(self.engine.as_ref());
            self.tune_rx(self.ssb_dial);
        }
        if d.is_some() && !std::ptr::eq(d.unwrap(), self.digital.unwrap_or(d.unwrap())) {
            // FT8 ↔ FT4: what was scheduled belongs to the other one.
            self.ft.halt(self.engine.as_ref());
        }
        self.digital = d;
        self.ptt_latched = false;
        self.tune = false;
    }

    fn view_band(&self) -> (f64, f64) {
        match ZOOMS[self.zoom] {
            None => FULL_VIEW,
            Some(span) => (self.zoom_center - span / 2.0, self.zoom_center + span / 2.0),
        }
    }

    /// Hands the window's settings to the engine.
    fn sync(&mut self) {
        let Some(e) = &self.engine else { return };
        let c = self.correction_now();
        let to_if = |rf: f64| rf - self.config.lnb_lo_hz - c;
        e.listener.update(|l| {
            l.dial_hz = to_if(self.rx_listen());
            l.mode = self.mode;
            l.bandwidth_hz = self.rx_width();
            l.agc = self.agc;
            l.notch = self.notch && self.digital.is_none() && self.mode != Mode::Cw;
            l.volume = self.speaker_volume();
        });
        e.volume.set(self.speaker_volume());
        {
            let mut tx = e.tx.lock().unwrap();
            tx.mode = Mode::Usb;
            tx.uplink_hz = self.uplink();
            tx.attenuation_db = self.attenuation;
            tx.mic_gain_db = self.mic_gain_db;
            tx.compress = self.compress;
            tx.duck = self.on_tx.gain();
            tx.vox = self.vox;
            // CW transmission comes in a later version.
            tx.armed = self.armed;
            tx.cw = self.mode == Mode::Cw && self.digital.is_none();
            tx.drive = self.drive;
            tx.tune = self.tune && tx.armed;
            // The tune tone goes where the mode's signal goes: 1 kHz above the dial in SSB,
            // the middle of the FT tones, the CW carrier (the modulator sits below it).
            tx.tune_hz = match self.digital {
                Some(p) => self.ft.audio_hz + FtPanel::signal_width(p) / 2.0,
                None if self.mode == Mode::Cw => qo_all::keyer::TONE_HZ,
                None => 1_000.0,
            };
            tx.band = self.tx_band();
            tx.digital = self.digital.is_some();
            tx.time_out = Duration::from_secs(self.time_out_s as u64);
        }
        // In FT8/FT4 the decoders follow the dial; otherwise FT8 runs on its usual one.
        let ft_dial = if self.digital.is_some() { self.rx_dial } else { FT_DIAL_HZ };
        e.ft8.set_dial(Some(to_if(ft_dial)));
        e.ft8.set_my_call(&self.ft.seq.my_call);
        e.ft4.set_my_call(&self.ft.seq.my_call);
        // The own signal's carrier should come down on the transmit dial (plus XIT).
        // In CW the modulator's carrier sits the tone's pitch below the dial.
        let carrier = self.tx_signal() - if self.mode == Mode::Cw && self.digital.is_none() { qo_all::keyer::TONE_HZ } else { 0.0 };
        e.selfcheck.set_expected(Some(to_if(carrier)));
        e.selfcheck.set_beacon(e.correction().map(|_| to_if(bandplan::BEACONS_HZ[1])));
        // Another power, or another mode: its strength is not what was measured.
        let power = (self.attenuation, self.drive, self.mic_gain_db, self.compress, self.mode, self.digital.is_some());
        if power != self.power_set {
            self.power_set = power;
            e.selfcheck.power_changed();
        }
        e.keyer.lock().unwrap().wpm = self.cw_wpm;
        let ft4 = self.ft4_on || self.digital.is_some_and(|p| std::ptr::eq(p, &FT4));
        e.ft4.set_dial(ft4.then(|| to_if(ft_dial)));
        let (lo, hi) = self.view_band();
        let view = View { offset_hz: to_if((lo + hi) / 2.0) - self.config.center_if(), span_hz: hi - lo };
        *e.view.lock().unwrap() = view;
        let (lo, hi) = FULL_VIEW;
        *e.over.lock().unwrap() = View { offset_hz: to_if((lo + hi) / 2.0) - self.config.center_if(), span_hz: hi - lo };
    }

    fn set_ptt(&mut self, on: bool) {
        if let Some(e) = &self.engine {
            e.tx.lock().unwrap().ptt = on;
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(e) = &self.engine else { return };
        let mut faster = false;
        let events: Vec<Event> = e.events.try_iter().collect();
        // A new measurement of the own signal: it came down this much off, so the uplink
        // moves the other way. Small ones (within the measuring accuracy) are left.
        if let Some(m) = e.selfcheck.latest()
            && m.id != self.applied_measurement
        {
            self.applied_measurement = m.id;
            self.last_measurement = Some(m);
            if self.auto_uplink && m.estimate.offset_hz.abs() >= 3.0 {
                self.tx_correction = (self.tx_correction - m.estimate.offset_hz).round();
            }
        }
        if let Some(c) = e.correction() {
            self.correction = c;
        }
        for ev in events {
            match ev {
                Event::Opened { model, tx, warning } => {
                    faster = needs_full_rate(&self.config, &model);
                    self.model = Some(model);
                    self.tx_capable = Some(tx);
                    self.warning = warning;
                }
                Event::Frame(f) => self.push_frame(f),
                Event::Rate(r) => self.rate = r,
                Event::Error(e) => self.error = Some(e),
            }
        }
        if faster {
            // A gigabit AD936x board (LibreSDR) drops the connection a few seconds into
            // the low rate's FIR set-up; 2.4 MS/s works there.
            self.config = self.config.clone().with_rate(2.4e6);
            self.edit_rate = 2.4e6;
            self.save();
            self.start(ctx);
            self.rate_notice = Some(self.t("Not a Pluto: switched to 2.4 MS/s", "Pluto değil: 2,4 MS/s'ye geçildi").into());
        }
    }

    fn push_frame(&mut self, f: Frame) {
        let shift = self.config.lnb_lo_hz + self.correction;
        self.push_strip(f.over.0 + shift, f.over.1 + shift, &f.over.2);
        let band = (f.lo_hz + shift, f.hi_hz + shift);
        let n = f.db.len();
        if n == 0 {
            return;
        }
        if self.line.len() == n && (band.0 - self.line_band.0).abs() < (band.1 - band.0) * 0.01 {
            for (s, &v) in self.line.iter_mut().zip(&f.db) {
                *s += (v - *s) * 0.45;
            }
        } else {
            self.line = f.db.clone();
            self.peaks.clear();
        }
        self.line_band = band;
        let fall = PEAK_FALL * self.peaks_at.elapsed().as_secs_f32();
        self.frame_s += (self.peaks_at.elapsed().as_secs_f32().min(1.0) - self.frame_s) * 0.02;
        self.peaks_at = std::time::Instant::now();
        if self.peaks.len() != n {
            self.peaks = self.line.clone();
        }
        for (p, &v) in self.peaks.iter_mut().zip(&self.line) {
            *p = (*p - fall).max(v);
        }
        let mut sorted = f.db.clone();
        sorted.sort_by(f32::total_cmp);
        let floor = sorted[n / 5];
        self.floor += (floor - self.floor) * 0.1;

        // Waterfall: scroll down one row and write the new row at the top.
        let w = FRAME_POINTS;
        self.waterfall.pixels.copy_within(0..w * (WATERFALL_ROWS - 1), w);
        self.waterfall_db.copy_within(0..w * (WATERFALL_ROWS - 1), w);
        for x in 0..w {
            let v = f.db[(x * n / w).min(n - 1)] - self.floor;
            self.waterfall_db[x] = v;
            self.waterfall.pixels[x] = waterfall_color(v, self.wf_base, self.wf_span);
        }
        if let Some(tex) = &mut self.waterfall_tex {
            tex.set(self.waterfall.clone(), TextureOptions::LINEAR);
        }
    }

    /// A line of the whole transponder for the band strip.
    fn push_strip(&mut self, lo: f64, hi: f64, db: &[f32]) {
        if db.is_empty() {
            return;
        }
        self.strip_band = (lo, hi);
        if self.strip_line.len() != db.len() {
            self.strip_line = db.to_vec();
        }
        self.strip_line.iter_mut().zip(db).for_each(|(s, &v)| *s = s.max(v));
        if self.strip_at.elapsed().as_secs_f32() < STRIP_ROW_S {
            return;
        }
        self.strip_at = std::time::Instant::now();
        let line = std::mem::take(&mut self.strip_line);
        let mut sorted = line.clone();
        sorted.sort_by(f32::total_cmp);
        let floor = sorted[sorted.len() / 3];
        self.strip_floor = if self.strip_floor.is_nan() { floor } else { self.strip_floor + (floor - self.strip_floor) * 0.2 };
        let w = OVERVIEW_POINTS;
        self.strip.pixels.copy_within(0..w * (STRIP_ROWS - 1), w);
        for x in 0..w {
            let v = line[(x * line.len() / w).min(line.len() - 1)] - self.strip_floor;
            self.strip.pixels[x] = waterfall_color(v, self.wf_base, self.wf_span);
        }
        if let Some(tex) = &mut self.strip_tex {
            tex.set(self.strip.clone(), TextureOptions::LINEAR);
        }
    }

    fn save(&mut self) {
        let s = &mut self.settings;
        s.set("lang", if self.lang == Lang::Tr { "tr" } else { "en" });
        s.set("device", self.config.device.setting());
        s.set("last_uri", &self.edit_uri);
        s.set("last_rtl_tcp", &self.edit_rtl_tcp);
        s.set("tx_enabled", self.config.tx_enabled);
        s.set("ppm", self.config.ppm);
        s.set("dbm_cal_db", self.dbm_cal);
        s.set("ptt_port", &self.serial.config.ptt_port);
        s.set("ptt_line", self.serial.config.ptt_line.name());
        s.set("key_port", &self.serial.config.key_port);
        s.set("key_input", self.serial.config.key_input.name());
        s.set("lnb_lo_hz", self.config.lnb_lo_hz);
        s.set("sample_rate", self.config.sample_rate);
        s.set("rx_auto_gain", self.config.rx_gain.is_none());
        s.set("rx_gain", self.config.rx_gain.unwrap_or(self.edit_gain));
        s.set_opt("microphone", self.config.microphone.as_ref());
        s.set_opt("speaker", self.config.speaker.as_ref());
        s.set("correction_hz", self.correction.round());
        s.set("rx_dial_hz", self.rx_dial);
        s.set("tx_dial_hz", self.tx_dial);
        s.set("linked", self.linked);
        s.set("mode", self.mode.name());
        s.set("auto_lock", self.auto_lock);
        s.set("tx_correction_hz", self.tx_correction);
        s.set("rit_on", self.rit_on);
        s.set("rit_hz", self.rit);
        s.set("xit_on", self.xit_on);
        s.set("xit_hz", self.xit);
        s.set("auto_uplink", self.auto_uplink);
        s.set("tx_attenuation_db", self.attenuation);
        s.set("mic_gain_db", self.mic_gain_db);
        s.set("compress", self.compress);
        s.set("vox", self.vox.enabled);
        s.set("vox_threshold_db", self.vox.threshold_db);
        s.set("vox_hang_ms", self.vox.hang_ms);
        s.set("vox_preroll_ms", self.vox.preroll_ms);
        s.set_opt("anti_vox_db", self.vox.anti_vox_db);
        s.set("time_out_s", self.time_out_s);
        s.set("volume", self.volume);
        s.set("drive", self.drive);
        s.set("cw_wpm", self.cw_wpm);
        s.set("muted", self.muted);
        s.set("ssb_width_hz", self.ssb_width);
        s.set("cw_width_hz", self.cw_width);
        s.set("agc", self.agc.name());
        s.set("notch", self.notch);
        s.set("rigctld", self.rig_on);
        s.set("rigctld_port", self.rig_port);
        s.set("wsjtx_udp", self.udp_on);
        s.set("wsjtx_port", self.udp_port);
        s.set("rx_on_tx", self.on_tx.name());
        s.set("zoom", self.zoom);
        s.set("peak_hold", self.peak_hold);
        s.set("waterfall_span_db", self.wf_span);
        s.set("waterfall_bright_from_db", self.wf_base);
        s.set("vox_open", self.vox_open);
        s.set("log_folded", self.log.folded);
        s.set("ft4", self.ft4_on);
        s.set("decoder_tab", match self.tab {
            DecoderTab::Ft8 => "FT8",
            DecoderTab::Ft4 => "FT4",
            DecoderTab::Cw => "CW",
        });
        self.ft.save(s);
        s.set("digital", self.digital.map_or("", |p| p.name));
        s.set("ssb_dial_hz", self.ssb_dial);
        s.save();
    }

    /// Moves the receiver (and a linked transmitter) to `hz`.
    fn tune_rx(&mut self, hz: f64) {
        self.rx_dial = (hz / 10.0).round() * 10.0;
        if let Some(span) = ZOOMS[self.zoom] {
            if (self.rx_dial - self.zoom_center).abs() > span * 0.4 {
                self.zoom_center = self.rx_dial;
                self.clear_waterfall();
            }
        }
    }

    // ---- Other programs -----------------------------------------------------------

    /// Starts or ends the connections for other programs as they are set.
    fn open_links(&mut self, ctx: &egui::Context) {
        // The old ones first: they may hold the same port.
        if !self.rig_on || self.rig.as_ref().is_some_and(|r| r.port != self.rig_port) {
            self.rig = None;
            self.rig_ptt = false;
        }
        if !self.udp_on || self.udp.as_ref().is_some_and(|u| u.port != self.udp_port) {
            self.udp = None;
        }
        self.link_errors = [None, None];
        if self.rig_on && self.rig.is_none() {
            let ctx = ctx.clone();
            match Rigctl::start(self.rig_port, move || ctx.request_repaint()) {
                Ok(r) => self.rig = Some(r),
                Err(e) => self.link_errors[0] = Some(e),
            }
        }
        if self.udp_on && self.udp.is_none() {
            match wsjtx::Link::open(self.udp_port) {
                Ok(u) => self.udp = Some(u),
                Err(e) => self.link_errors[1] = Some(e),
            }
        }
    }

    /// Does what other programs asked for, and tells them how the station is.
    fn serve_links(&mut self) {
        let transmitting = self.engine.as_ref().is_some_and(|e| e.tx_status.lock().unwrap().state == TxState::Transmit);
        let voice = self.digital.is_none() && self.mode != Mode::Cw;
        if !self.armed || !voice {
            self.rig_ptt = false;
        }
        for c in self.rig.as_ref().map(Rigctl::take).unwrap_or_default() {
            match c {
                RigCommand::Rx(hz) => self.tune_rx(hz),
                RigCommand::Tx(hz) => {
                    self.linked = false;
                    self.tx_dial = (hz / 10.0).round() * 10.0;
                }
                RigCommand::Split(on) => {
                    if on && self.linked {
                        self.tx_dial = self.rx_dial;
                    }
                    self.linked = !on;
                }
                RigCommand::Mode(name, width) => {
                    self.rig_packet = name == "PKTUSB";
                    let mode = if name == "CW" { Mode::Cw } else { Mode::Usb };
                    // "PKTUSB" is what FT8 and FT4 here are told as: they stay.
                    if !(self.rig_packet && self.digital.is_some()) {
                        if self.digital.is_some() {
                            let dial = self.rx_dial;
                            self.set_digital(None);
                            self.tune_rx(dial);
                        }
                        self.mode = mode;
                        match width {
                            Some(w) if mode == Mode::Cw => self.cw_width = fit_width(&CW_WIDTHS, w),
                            Some(w) => self.ssb_width = fit_width(&SSB_WIDTHS, w),
                            None => {}
                        }
                    }
                }
                RigCommand::Ptt(on) => self.rig_ptt = on && self.armed && voice,
            }
        }
        if let Some(r) = &self.rig {
            r.publish(RigState {
                rx_hz: self.rx_dial,
                tx_hz: self.tx_downlink(),
                split: !self.linked,
                mode: match self.mode {
                    Mode::Cw if self.digital.is_none() => "CW",
                    _ if self.digital.is_some() || self.rig_packet => "PKTUSB",
                    _ => "USB",
                },
                width_hz: self.rx_width(),
                ptt: transmitting || self.rig_ptt,
                can_key: self.armed && voice && matches!(self.tx_capable, Some(Ok(()))),
                over_s9_db: self.snr - 54.0,
            });
        }

        // WSJT-X's messages.
        let logged: Vec<adif::Record> =
            self.ft.logged.drain(..).filter_map(|c| adif::Log::parse(&adif::record(&c)).records.pop()).chain(self.log.added.drain(..)).collect();
        let (Some(mut udp), Some(e)) = (self.udp.take(), self.engine.as_ref()) else { return };
        for r in &logged {
            udp.logged(r);
        }
        for (i, worker) in [&e.ft8, &e.ft4].into_iter().enumerate() {
            if let Some(slot) = worker.status().last_slot
                && self.udp_slots[i] != Some(slot)
            {
                self.udp_slots[i] = Some(slot);
                worker.messages().iter().filter(|m| m.slot == slot).for_each(|m| udp.decode(m));
            }
        }
        let p = self.digital.unwrap_or(&FT8);
        let dx = self.ft.seq.dx.clone();
        let on = self.digital.is_some() && self.ft.enabled && self.armed;
        udp.status(wsjtx::Status {
            dial_hz: if self.digital.is_some() { self.rx_dial } else { FT_DIAL_HZ },
            mode: p.name,
            dx_call: dx.as_ref().map(|d| d.call.clone()).unwrap_or_default(),
            dx_grid: dx.as_ref().and_then(|d| d.grid.clone()).unwrap_or_default(),
            report: dx.as_ref().and_then(|d| d.sent).map(qo_all::ft8::qso::format_report).unwrap_or_default(),
            tx_enabled: on,
            transmitting: transmitting && self.digital.is_some(),
            tx_audio_hz: self.ft.audio_hz.round() as u32,
            my_call: self.ft.seq.my_call.clone(),
            my_grid: self.ft.seq.my_grid.clone(),
            slot_s: p.slot_s.round() as u32,
            tx_message: if on { self.ft.seq.message(self.ft.seq.next) } else { String::new() },
        });
        for r in udp.requests() {
            match r {
                wsjtx::Request::HaltTx => self.ft.halt(self.engine.as_ref()),
                wsjtx::Request::Reply { mode, text, audio_hz } => {
                    let Some(e) = &self.engine else { break };
                    let (worker, p) = if mode == "FT4" { (&e.ft4, &FT4) } else { (&e.ft8, &FT8) };
                    let found = worker.messages().into_iter().rev().find(|m| m.text == text && (m.audio_hz - audio_hz as f64).abs() < 2.0);
                    if let Some(m) = found {
                        // Called at once only where the operator has TX enabled and is in
                        // the mode; otherwise the station is just picked.
                        let call = self.armed && self.digital.is_some_and(|d| std::ptr::eq(d, p));
                        self.set_digital(Some(p));
                        self.ft.pick(&m, p, call, self.lang == Lang::Tr);
                    }
                }
            }
        }
        self.udp = Some(udp);
    }

    fn link_settings(&mut self, ui: &mut egui::Ui) {
        ui::caption(ui, self.t("Other programs (this computer)", "Diğer programlar (bu bilgisayar)"));
        let before = (self.rig_on, self.rig_port, self.udp_on, self.udp_port);
        let mut done = false;
        egui::Grid::new("links").num_columns(2).spacing(vec2(8.0, 4.0)).show(ui, |ui| {
            ui.checkbox(&mut self.rig_on, "rigctld (Hamlib)").on_hover_text(self.t(
                "Loggers and WSJT-X read and set frequency and mode: rig \"Hamlib NET rigctl\", 127.0.0.1 and this port. Frequencies are those of the downlink (10489 MHz). They can key the transmitter only while TX is enabled here.",
                "Log programları ve WSJT-X frekansı ve modu okur, ayarlar: telsiz \"Hamlib NET rigctl\", adres 127.0.0.1 ve bu port. Frekanslar downlink'tir (10489 MHz). Vericiyi yalnızca burada TX etkinken anahtarlayabilirler.",
            ));
            let r = ui.add(egui::DragValue::new(&mut self.rig_port).range(1024..=65535));
            done |= r.drag_stopped() || r.lost_focus();
            ui.end_row();
            let label = self.t("WSJT-X messages (UDP)", "WSJT-X iletileri (UDP)");
            ui.checkbox(&mut self.udp_on, label).on_hover_text(self.t(
                "GridTracker, JTAlert and loggers get the decodes and the contacts logged, as from WSJT-X. A station picked there is picked here; it is called only while TX is enabled.",
                "GridTracker, JTAlert ve log programları çözümleri ve loglanan QSO'ları WSJT-X'ten gelir gibi alır. Orada seçilen istasyon burada da seçilir; yalnızca TX etkinken çağrılır.",
            ));
            let r = ui.add(egui::DragValue::new(&mut self.udp_port).range(1024..=65535));
            done |= r.drag_stopped() || r.lost_focus();
            ui.end_row();
        });
        if (before.0, before.2) != (self.rig_on, self.udp_on) || done {
            self.open_links(ui.ctx());
            self.save();
        }
        if let Some(r) = &self.rig {
            let n = r.clients();
            let text = if n == 0 { self.t("rigctld: waiting for a program", "rigctld: program bekleniyor").to_string() } else { format!("rigctld: {n} {}", self.t("connected", "bağlı")) };
            ui.label(RichText::new(text).size(11.0).color(if n > 0 { GOOD() } else { DIM() }));
        }
        for e in self.link_errors.iter().flatten() {
            ui.label(RichText::new(e).size(11.0).color(ALERT()));
        }
    }

    // ---- Menu and status bar ------------------------------------------------------

    /// Goes to the mode of key `i`: the voice and CW modes, then FT8 and FT4.
    fn set_mode(&mut self, i: usize) {
        if let Some(&m) = MODES.get(i) {
            self.set_digital(None);
            self.mode = m;
            self.rig_packet = false;
        } else {
            let p: &'static Protocol = if i == MODES.len() { &FT8 } else { &FT4 };
            if !self.digital.is_some_and(|d| std::ptr::eq(d, p)) {
                self.set_digital(Some(p));
            }
        }
    }

    /// The modes and which one is in use, in the order of `set_mode`.
    fn modes(&self) -> Vec<(&'static str, bool)> {
        let digital = |p: &'static Protocol| self.digital.is_some_and(|d| std::ptr::eq(d, p));
        let mut keys: Vec<(&str, bool)> = MODES.iter().map(|m| (m.name(), self.mode == *m && self.digital.is_none())).collect();
        keys.push((FT8.name, digital(&FT8)));
        keys.push((FT4.name, digital(&FT4)));
        keys
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button(self.t("Radio", "Radyo"), |ui| {
                for (i, (name, on)) in self.modes().into_iter().enumerate() {
                    if ui.radio(on, name).clicked() {
                        self.set_mode(i);
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button(self.t("Reconnect the radio", "Cihaza yeniden bağlan")).clicked() {
                    self.start(ui.ctx());
                    ui.close();
                }
                if ui.button(self.t("Quit", "Çıkış")).clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button(self.t("View", "Görünüm"), |ui| {
                let light = ui::palette::light();
                for (day, name) in [(false, self.t("Dark", "Koyu")), (true, self.t("Light", "Açık"))] {
                    if ui.radio(light == day, name).clicked() && light != day {
                        self.set_theme(ui.ctx(), day);
                    }
                }
                ui.separator();
                for (lang, name) in [(Lang::En, "English"), (Lang::Tr, "Türkçe")] {
                    if ui.radio(self.lang == lang, name).clicked() {
                        self.lang = lang;
                        self.save();
                    }
                }
                ui.separator();
                let label = self.t("Peaks on the spectrum", "Spektrumda tepe izi");
                ui.checkbox(&mut self.peak_hold, label);
            });
            ui.menu_button("Log", |ui| {
                if ui.button(self.t("New QSO…", "Yeni QSO…")).clicked() {
                    let mode = self.log_mode();
                    self.log.new_contact(mode);
                    ui.close();
                }
            });
            if ui.button(self.t("Settings", "Ayarlar")).clicked() {
                self.show_settings = !self.show_settings;
                if self.show_settings {
                    self.ports = qo_all::serial::ports();
                    // The settings as they are now, not as last left unapplied.
                    self.edit_serial = self.serial.config.clone();
                }
            }
            ui.menu_button(self.t("Help", "Yardım"), |ui| {
                ui.set_min_width(330.0);
                ui.label(RichText::new(self.t("On the spectrum", "Spektrumda")).font(ui::semi(12.5)));
                for (what, does) in [
                    (self.t("Click", "Tık"), self.t("listen there", "orayı dinle")),
                    (self.t("Right click", "Sağ tık"), self.t("transmit there (shift)", "orada yayın yap (shift)")),
                    (self.t("Wheel", "Tekerlek"), self.t("10 Hz, with Shift 100 Hz", "10 Hz, Shift ile 100 Hz")),
                    (self.t("Band strip", "Bant şeridi"), self.t("click: go there", "tık: oraya git")),
                ] {
                    ui.horizontal(|ui| {
                        ui.add_sized(vec2(90.0, 18.0), egui::Label::new(RichText::new(what).color(MUTED())).halign(egui::Align::Min));
                        ui.label(does);
                    });
                }
                ui.separator();
                ui.label(RichText::new(self.t("Keyboard", "Klavye")).font(ui::semi(12.5)));
                ui.label(self.t("Space: PTT while held. Escape: stop transmitting", "Boşluk: basılıyken PTT. Escape: yayını kes"));
                ui.separator();
                ui.hyperlink_to(self.t("QO-ALL on GitHub", "GitHub'da QO-ALL"), "https://github.com/sozden/QO-ALL");
                ui.label(RichText::new(format!("QO-ALL {}, GPL-3.0-or-later", env!("CARGO_PKG_VERSION"))).color(MUTED()));
            });
        });
    }

    /// The radio and the links at the bottom of the window, with the clock.
    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let item = |ui: &mut egui::Ui, text: &str, color: Color32| {
            let r = ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).selectable(false));
            let x = r.rect.right() + 8.0;
            ui.painter().vline(x, ui.max_rect().expand2(vec2(0.0, 3.0)).y_range(), Stroke::new(1.0, BORDER()));
            ui.add_space(12.0);
            r
        };
        ui.horizontal_centered(|ui| {
            match (&self.error, &self.model) {
                (Some(e), _) => {
                    ui::tag(ui, e.clone(), ALERT(), ALERT_BG());
                }
                (None, Some(m)) => {
                    item(ui, m, TEXT());
                    if !matches!(self.tx_capable, Some(Ok(()))) {
                        item(ui, self.t("receive only", "yalnızca alıcı"), TX());
                    }
                }
                (None, None) => {
                    item(ui, self.t("Connecting…", "Bağlanıyor…"), MUTED());
                }
            }
            let set = self.config.sample_rate;
            if self.rate > 0.0 && self.rate < set * 0.95 {
                item(ui, &format!("{:.2} / {:.1} MS/s", self.rate / 1e6, set / 1e6), ALERT())
                    .on_hover_text(self.t("The radio delivers fewer samples than set", "Cihaz ayarlanandan az örnek gönderiyor"));
            } else {
                item(ui, &format!("{:.1} MS/s", set / 1e6), TEXT());
            }
            item(ui, &format!("LNB {:+.0} Hz", self.correction), TEXT());
            if let Some(r) = &self.rig {
                let n = r.clients();
                item(ui, &format!("rigctld {}: {n} {}", self.rig_port, self.t("connected", "bağlı")), if n > 0 { TEXT() } else { MUTED() });
            }
            if self.udp.is_some() {
                item(ui, &format!("WSJT-X UDP {}", self.udp_port), TEXT());
            }
            for w in self.warning.iter().chain(&self.rate_notice) {
                item(ui, w, TX());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                ui.label(RichText::new(format!("{} UTC", clock(now))).font(ui::semi(12.5)).color(TEXT()));
            });
        });
    }

    // ---- Frequency displays -------------------------------------------------------

    fn vfos(&mut self, ui: &mut egui::Ui) {
        let status = self.engine.as_ref().map(|e| e.tx_status.lock().unwrap().clone()).unwrap_or_default();
        let transmitting = status.state == TxState::Transmit;
        let level = self.engine.as_ref().map_or(-150.0, |e| e.listener.level_db());
        // The level in dBm (for the meter's note and the calibration), and the needle:
        // the signal over the noise, rising fast and falling slower.
        let dbm = self.dbm(level);
        self.meter_dbm += (dbm - self.meter_dbm) * if dbm > self.meter_dbm { 0.6 } else { 0.25 };
        let snr = self.snr_db().unwrap_or(0.0);
        self.snr += (snr - self.snr) * if snr > self.snr { 0.5 } else { 0.15 };
        ui.ctx().request_repaint_after(Duration::from_millis(50));

        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 100.0), Sense::hover());
        // Receiver, meter, transmitter; in a small window the meter gives way.
        let meter_w = if rect.width() > 760.0 { 208.0 } else { 0.0 };
        let tx_w = ((rect.width() - meter_w) * 0.45).min(360.0);
        let tx_rect = Rect::from_min_max(pos2(rect.right() - tx_w, rect.top()), rect.max);
        let meter_rect = Rect::from_min_max(pos2(tx_rect.left() - meter_w, rect.top()), pos2(tx_rect.left(), rect.bottom()));
        let rx_rect = Rect::from_min_max(rect.min, pos2(meter_rect.left(), rect.bottom()));
        ui.painter().rect_filled(rect, CornerRadius::ZERO, ui::mix(DEEP(), Color32::BLACK, if ui::palette::light() { 0.0 } else { 0.25 }));
        if transmitting {
            ui.painter().rect_filled(tx_rect, CornerRadius::ZERO, ALERT_BG());
        }
        let line = Stroke::new(1.0, BORDER());
        ui.painter().vline(tx_rect.left(), rect.y_range(), line);
        ui.painter().rect_stroke(rect, CornerRadius::ZERO, line, egui::StrokeKind::Inside);
        if meter_w > 0.0 {
            ui::s_meter(ui, meter_rect, self.snr, &format!("{:.0} dBm", self.meter_dbm).replace('-', "−"));
        }
        let part = |ui: &mut egui::Ui, r: Rect, id: &str| {
            let mut u = ui.new_child(egui::UiBuilder::new().id_salt(id).max_rect(r.shrink2(vec2(12.0, 6.0))).layout(egui::Layout::top_down(egui::Align::Min)));
            u.set_clip_rect(r.intersect(ui.clip_rect()));
            u.spacing_mut().item_spacing.y = 3.0;
            u
        };

        // Receiver.
        let mut u = part(ui, rx_rect, "rx");
        let size = (rx_rect.width() / 7.2).clamp(24.0, 45.0);
        u.horizontal(|ui| {
            ui.set_height(22.0);
            ui.label(RichText::new("RX").font(ui::semi(13.0)).color(RX()));
            let width = self.rx_width();
            let mode = match self.digital {
                Some(p) => p.name.to_string(),
                None if self.mode == Mode::Cw => format!("CW {width:.0} Hz"),
                None => format!("USB {:.1} kHz", width / 1e3),
            };
            ui.label(RichText::new(mode).color(MUTED()));
            ui.label(RichText::new(bandplan::segment(self.rx_listen())).color(MUTED()));
            if self.rit_on {
                ui.label(RichText::new(format!("RIT {:+.0}", self.rit)).color(MUTED()));
            }
            let beacon = self.engine.as_ref().map(|e| e.beacon.lock().unwrap().status);
            let (text, color) = match beacon {
                Some(BeaconStatus::Locked { .. }) => (self.t("Beacon locked", "Beacon kilitli"), GOOD()),
                Some(BeaconStatus::NotFound) => (self.t("Beacon not found", "Beacon bulunamadı"), ALERT()),
                Some(BeaconStatus::OutsideBand) => (self.t("Beacon outside the band", "Beacon bant dışında"), ALERT()),
                _ => (self.t("Looking for the beacon…", "Beacon aranıyor…"), MUTED()),
            };
            ui.label(RichText::new(text).color(color));
        });
        u.add_space((62.0 - size * 1.1) / 2.0);
        let change = ui::vfo(&mut u, self.rx_dial, size, RX());
        if change != 0.0 {
            self.tune_rx(self.rx_dial + change);
        }

        // Transmitter: the uplink (2.4 GHz) without the corrections, and under it where
        // it comes down among the others.
        let mut u = part(ui, tx_rect, "tx");
        let size = (tx_rect.width() / 8.0).clamp(22.0, 35.0);
        let down = self.tx_signal();
        u.horizontal(|ui| {
            ui.label(RichText::new("TX").font(ui::semi(13.0)).color(TX()));
            let tip = self.t(
                "Linked: the transmitter follows the receiver. Click to set a separate (shift) frequency.",
                "Bağlı: verici alıcıyı izler. Ayrı (shift) frekans için tıklayın.",
            );
            if ui::choice_response(ui, self.t("Linked to RX", "RX'e bağlı"), self.linked, LIT()).on_hover_text(tip).clicked() {
                if self.linked {
                    self.tx_dial = self.rx_dial;
                }
                self.linked = !self.linked;
            }
            if transmitting {
                ui.label(RichText::new(self.t("ON AIR", "YAYINDA")).font(ui::semi(13.0)).color(ALERT()));
            }
        });
        u.add_space(1.0);
        let change = ui::vfo(&mut u, bandplan::uplink(down), size, TX());
        let shift = if self.linked { String::new() } else { format!("shift {:+.2} kHz, ", (self.tx_downlink() - self.rx_dial) / 1e3) };
        let mut line = format!("{shift}{} {:+.0} Hz", self.t("correction", "düzeltme"), self.tx_correction);
        if !self.auto_uplink {
            line += self.t(" (manual)", " (elle)");
        }
        if let Some(m) = self.last_measurement {
            line += &format!(", {} {:+.0} Hz", self.t("measured", "ölçülen"), m.estimate.offset_hz);
        }
        u.add(egui::Label::new(RichText::new(line).size(11.5).color(MUTED())).truncate()).on_hover_text(format!(
            "{} {:.5} MHz\n{}",
            self.t("Comes down on", "İndiği yer"),
            down / 1e6,
            self.t(
                "Your own signal is found on the downlink while you transmit (voice or tune tone) and the uplink is corrected by what it is off",
                "Yayın yaparken kendi sinyaliniz downlink'te bulunur (ses ya da ton) ve uplink kayma kadar düzeltilir",
            )
        ));
        if change != 0.0 {
            if self.linked {
                self.tune_rx(self.rx_dial + change);
            } else {
                self.tx_dial = ((self.tx_dial + change) / 10.0).round() * 10.0;
            }
        }
    }

    // ---- Left column: the receiver ------------------------------------------------

    fn receiver_column(&mut self, ui: &mut egui::Ui) {
        let cw = self.mode == Mode::Cw && self.digital.is_none();
        ui::group(ui, self.t("Mode", "Mod"), "", |ui| {
            if let Some(i) = ui::keys(ui, &self.modes(), 4) {
                self.set_mode(i);
            }
        });
        if self.digital.is_none() {
            let (a, b) = self.mode.passband(self.rx_width());
            let note = format!("{a:.0}–{b:.0} Hz");
            ui::group(ui, self.t("Receive filter", "Alıcı filtresi"), &note, |ui| {
                let widths = if cw { &CW_WIDTHS } else { &SSB_WIDTHS };
                let current = if cw { &mut self.cw_width } else { &mut self.ssb_width };
                let names: Vec<String> = widths.iter().map(|w| if cw { format!("{w:.0}") } else { format!("{:.1}", w / 1e3) }).collect();
                let keys: Vec<(&str, bool)> = names.iter().zip(widths).map(|(n, w)| (n.as_str(), w == current)).collect();
                if let Some(i) = ui::keys(ui, &keys, 6) {
                    *current = widths[i];
                }
            });
        }
        ui::group(ui, self.t("AGC and noise", "AGC ve gürültü"), "", |ui| {
            let names = [self.t("Fast", "Hızlı"), self.t("Medium", "Orta"), self.t("Slow", "Yavaş")];
            let keys: Vec<(&str, bool)> = AgcSpeed::ALL.iter().zip(names).map(|(a, n)| (n, *a == self.agc)).collect();
            if let Some(i) = ui::keys(ui, &keys, 3) {
                self.agc = AgcSpeed::ALL[i];
            }
            if self.digital.is_none() && !cw {
                let w = ui.available_width();
                let tip = self.t("Automatic notch: takes out steady whistles", "Otomatik çentik: sabit ıslıkları siler");
                if ui::key(ui, self.t("Automatic notch", "Otomatik çentik"), self.notch, LIT(), vec2(w, 24.0)).on_hover_text(tip).clicked() {
                    self.notch = !self.notch;
                }
            }
        });
        ui::group(ui, self.t("Tuning", "Ayar"), "", |ui| {
            offset_row(ui, "RIT", &mut self.rit_on, &mut self.rit);
            offset_row(ui, "XIT", &mut self.xit_on, &mut self.xit);
            let w = ui.available_width();
            let tip = self.t("A click on the spectrum finds the signal's own dial by itself", "Spektruma tıklayınca sinyalin frekansı kendiliğinden bulunur");
            if ui::key(ui, self.t("Lock on signals", "Sinyale kilitlen"), self.auto_lock, LIT(), vec2(w, 24.0)).on_hover_text(tip).clicked() {
                self.auto_lock = !self.auto_lock;
            }
        });
        ui::group(ui, self.t("Sound", "Ses"), if self.muted { self.t("muted", "sessiz") } else { "" }, |ui| {
            let (v, r) = ui::slider(ui, self.t("Speaker", "Hoparlör"), (self.volume * 100.0).round() as f64, 0.0..=100.0, 1.0, " %");
            if r.changed() || v != (self.volume * 100.0).round() as f64 {
                self.volume = v as f32 / 100.0;
                self.muted = false;
            }
            ui.horizontal(|ui| {
                ui::name(ui, self.t("RX on TX", "TX'te RX")).on_hover_text(self.t(
                    "The receiver's sound while you transmit: your own echo comes a quarter second late",
                    "Yayındayken alıcının sesi: kendi ekonuz çeyrek saniye geç gelir",
                ));
                let names = [self.t("Full", "Tam"), self.t("Low", "Kısık"), self.t("Off", "Yok")];
                let keys: Vec<(&str, bool)> = OnTx::ALL.iter().zip(names).map(|(o, n)| (n, *o == self.on_tx)).collect();
                if let Some(i) = ui::keys(ui, &keys, 3) {
                    self.on_tx = OnTx::ALL[i];
                    self.save();
                }
            });
            let listener = self.engine.as_ref().map(|e| e.listener.clone());
            let (playing, seconds) = listener.as_ref().map_or((false, 0.0), |l| l.echo());
            let echo = if playing {
                self.t("Stop echo", "Ekoyu durdur").to_string()
            } else if seconds > 0.5 {
                format!("{} {seconds:.0} s", self.t("Last echo", "Son eko"))
            } else {
                self.t("Last echo", "Son eko").to_string()
            };
            match ui::keys(ui, &[(self.t("Mute", "Sessiz"), self.muted), (&echo, playing)], 2) {
                Some(0) => self.muted = !self.muted,
                // The last transmission as it came back from the satellite.
                Some(_) if playing || seconds > 0.5 => {
                    if let Some(l) = listener {
                        l.toggle_echo();
                    }
                }
                _ => {}
            }
        });
        ui::group(ui, self.t("Display", "Ekran"), "", |ui| {
            let keys: Vec<(&str, bool)> = ["520 kHz", "60 kHz", "12 kHz"].into_iter().enumerate().map(|(i, n)| (n, self.zoom == i)).collect();
            if let Some(i) = ui::keys(ui, &keys, 3) {
                self.zoom = i;
                self.zoom_center = self.rx_dial;
                self.clear_waterfall();
                self.line.clear();
            }
            // To the right: less range, so more contrast.
            let sum = (WF_SPANS.0 + WF_SPANS.1) as f64;
            let percent = |span: f64| ((sum - span - WF_SPANS.0 as f64) / (WF_SPANS.1 - WF_SPANS.0) as f64 * 100.0).round();
            let was = (self.wf_span, self.wf_base);
            let (v, r) = ui::slider(ui, self.t("Contrast", "Kontrast"), percent(self.wf_span as f64), 0.0..=100.0, 1.0, " %");
            let r = r.on_hover_text(self.t("Right: weak signals stand out. Double click: as it was", "Sağa: zayıf sinyaller belirginleşir. Çift tık: ilk hali"));
            if r.double_clicked() {
                self.wf_span = WF_SPAN;
            } else if v != percent(self.wf_span as f64) {
                self.wf_span = (sum - WF_SPANS.0 as f64 - v / 100.0 * (WF_SPANS.1 - WF_SPANS.0) as f64) as f32;
            }
            // To the right: the colours begin lower, so the noise comes out of the dark.
            let bright = |base: f32| ((WF_BASES.1 - base) / (WF_BASES.1 - WF_BASES.0) * 100.0).round() as f64;
            let (v, r) = ui::slider(ui, self.t("Brightness", "Parlaklık"), bright(self.wf_base), 0.0..=100.0, 1.0, " %");
            let r = r.on_hover_text(self.t(
                "The waterfall's background. Right: lighter, left: darker. Double click: as it was",
                "Şelalenin zemini. Sağa: açılır, sola: kararır. Çift tık: ilk hali",
            ));
            if r.double_clicked() {
                self.wf_base = WF_BASE;
            } else if v != bright(self.wf_base) {
                self.wf_base = WF_BASES.1 - v as f32 / 100.0 * (WF_BASES.1 - WF_BASES.0);
            }
            if was != (self.wf_span, self.wf_base) {
                self.paint_waterfall();
            }
        });
        let grid = self.ft.seq.my_grid.clone();
        if let Some(p) = geo::pointing(&grid) {
            ui::group(ui, self.t("Dish", "Çanak"), &grid, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let skew = format!("{:.1}° {}", p.skew.abs(), if p.skew >= 0.0 { "↻" } else { "↺" });
                for (name, value) in [
                    (self.t("Azimuth", "Azimut"), format!("{:.1}°", p.azimuth)),
                    (self.t("Elevation", "Yükseliş"), format!("{:.1}°", p.elevation)),
                    (self.t("LNB skew", "LNB açısı"), skew),
                ] {
                    ui.horizontal(|ui| {
                        ui.set_height(18.0);
                        ui.label(RichText::new(name).color(MUTED()));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(value));
                    });
                }
            });
        }
    }

    // ---- Right column: the transmitter --------------------------------------------

    /// The own signal over the beacon (dB), as measured in the last few minutes.
    fn over_beacon(&self) -> Option<f32> {
        self.engine.as_ref()?.selfcheck.power().filter(|p| p.at.elapsed() < Duration::from_secs(300)).map(|p| p.over_beacon_db)
    }

    /// Stronger than the beacon: said under the meters, with a key that takes the power
    /// down by as much.
    fn over_beacon_ui(&mut self, ui: &mut egui::Ui) {
        let over = self.over_beacon().unwrap_or(0.0);
        if over <= OVER_BEACON_DB {
            return;
        }
        let by = over.ceil();
        ui::tag(ui, format!("{} +{over:.0} dB", self.t("Over the beacon", "Beacon'dan güçlü")), ALERT(), ALERT_BG());
        let text = if self.lang == Lang::Tr { format!("Gücü {by:.0} dB düşür") } else { format!("Power down {by:.0} dB") };
        let w = ui.available_width();
        if ui::key(ui, &text, true, LIT(), vec2(w, 24.0)).clicked() {
            self.attenuation = (self.attenuation + by as f64).min(MAX_ATTENUATION);
        }
    }

    fn levels(&mut self, ui: &mut egui::Ui, status: &qo_all::engine::TxStatus) {
        let on = status.state == TxState::Transmit;
        let voice = self.digital.is_none() && self.mode != Mode::Cw;
        let db = |v: f32| if on { format!("{v:.1} dB") } else { "—".to_string() };
        if voice {
            let peak = status.mic_peak_db;
            let reading = if peak < -99.0 { "—".to_string() } else { format!("{peak:.0} dBFS") };
            let m = ui::Meter { name: self.t("Microphone", "Mikrofon"), reading: &reading, value: peak, range: (-50.0, 0.0), warn: -10.0, bad: -3.0, ticks: &[-50.0, -40.0, -30.0, -20.0, -10.0, 0.0], mark: None };
            ui::meter(ui, &m).on_hover_text(self.t(
                "Microphone peaks after the gain, also while receiving: speak into the amber, keep out of the red",
                "Kazançtan sonraki mikrofon tepeleri, dinlerken de: konuşurken sarıya gelsin, kırmızıya girmesin",
            ));
        }
        let m = ui::Meter { name: "ALC", reading: &db(status.alc_db), value: if on { status.alc_db } else { 0.0 }, range: (0.0, 15.0), warn: 5.0, bad: 10.0, ticks: &[0.0, 5.0, 10.0, 15.0], mark: None };
        ui::meter(ui, &m).on_hover_text(self.t(
            "How much the limiter holds the peaks down: a few dB are fine, more only distorts",
            "Sınırlayıcının tepeleri ne kadar bastırdığı: birkaç dB iyi, fazlası yalnızca bozar",
        ));
        if voice && self.compress {
            let m = ui::Meter { name: self.t("Compressor", "Kompresör"), reading: &db(status.comp_db), value: if on { status.comp_db } else { 0.0 }, range: (0.0, 20.0), warn: 10.0, bad: 15.0, ticks: &[0.0, 5.0, 10.0, 15.0, 20.0], mark: None };
            ui::meter(ui, &m).on_hover_text(self.t("What the compressor takes off the loud parts", "Kompresörün gür yerlerden aldığı"));
        }
        let power = self.over_beacon();
        let reading = power.map_or("—".to_string(), |p| format!("{p:+.0} dB"));
        let m = ui::Meter { name: self.t("Against the beacon", "Beacon'a göre"), reading: &reading, value: power.unwrap_or(-99.0), range: (-30.0, 12.0), warn: -3.0, bad: OVER_BEACON_DB, ticks: &[-30.0, -20.0, -10.0, 0.0, 10.0], mark: None };
        ui::meter(ui, &m).on_hover_text(self.t(
            "Your own signal on the downlink against the middle beacon (speech peaks to its mean power). On QO-100 nobody should be stronger than the beacon. The first reading comes after about 3 s of speech or tone.",
            "Downlink'teki kendi sinyaliniz, orta beacon'a göre (konuşma tepeleri, beacon'ın ortalama gücüne karşı). QO-100'de kimse beacon'dan güçlü olmamalı. İlk ölçüm yaklaşık 3 sn konuşma ya da tondan sonra gelir.",
        ));
        self.over_beacon_ui(ui);
    }

    fn transmitter_column(&mut self, ui: &mut egui::Ui) {
        let status = self.engine.as_ref().map(|e| e.tx_status.lock().unwrap().clone()).unwrap_or_default();
        let voice = self.digital.is_none() && self.mode != Mode::Cw;
        ui::group(ui, self.t("Transmit levels", "Gönderme seviyeleri"), "", |ui| self.levels(ui, &status));
        ui::group(ui, self.t("Transmitter", "Gönderme"), "", |ui| {
            self.attenuation = -ui::slider(ui, self.t("Power", "Çıkış gücü"), -self.attenuation, -MAX_ATTENUATION..=0.0, 0.5, " dB").0;
            if voice {
                self.mic_gain_db = ui::slider(ui, self.t("Mic gain", "Mik kazancı"), self.mic_gain_db as f64, -20.0..=20.0, 1.0, " dB").0 as f32;
                let w = ui.available_width();
                if ui::key(ui, self.t("Compressor", "Kompresör"), self.compress, LIT(), vec2(w, 24.0)).clicked() {
                    self.compress = !self.compress;
                }
            } else {
                // The level of the digital/CW audio: the power through the sound, as
                // WSJT-X's Pwr slider.
                self.drive = ui::slider(ui, "Drive", (self.drive * 100.0).round() as f64, 5.0..=100.0, 1.0, " %").0 as f32 / 100.0;
            }
        });
        if voice {
            self.vox_ui(ui, &status);
            ui::group(ui, self.t("Voice messages", "Ses kaydı"), "", |ui| self.voice_ui(ui));
        }
        ui::group(ui, self.t("Sound devices", "Ses aygıtları"), "", |ui| {
            let default = self.t("System default", "Sistem varsayılanı");
            let w = ui.available_width() - 4.0;
            if let Some(Err(e)) = self.engine.as_ref().map(|e| e.microphone.clone()) {
                ui.label(RichText::new(format!("{}: {e}", self.t("No microphone", "Mikrofon yok"))).size(11.5).color(ALERT()));
            }
            ui.label(RichText::new(self.t("Microphone", "Mikrofon")).color(MUTED()));
            let current = self.config.microphone.clone();
            let (pick, open) = device_combo(ui, "mic", w, &self.mics, &current, default);
            if open {
                self.mics = qo_all::audio::input_devices();
            }
            if let Some(id) = pick {
                self.config.microphone = id.clone();
                if let Some(e) = self.engine.as_mut() {
                    e.set_microphone(id);
                }
                self.save();
            }
            ui.label(RichText::new(self.t("Speaker", "Hoparlör")).color(MUTED()));
            let current = self.config.speaker.clone();
            let (pick, open) = device_combo(ui, "speaker", w, &self.speakers, &current, default);
            if open {
                self.speakers = qo_all::audio::output_devices();
            }
            if let Some(id) = pick {
                self.config.speaker = id.clone();
                if let Some(e) = self.engine.as_mut() {
                    e.set_speaker(id);
                }
                self.save();
            }
        });
    }

    /// VOX: on and off, with its adjustments behind a key.
    fn vox_ui(&mut self, ui: &mut egui::Ui, status: &qo_all::engine::TxStatus) {
        let note = if status.vox_keyed { self.t("voice", "ses var") } else { "" };
        ui::group(ui, "VOX", note, |ui| {
            let anti = self.vox.anti_vox_db.is_some();
            match ui::keys(ui, &[("VOX", self.vox.enabled), ("Anti-VOX", anti), (self.t("Adjust", "Ayarla"), self.vox_open)], 3) {
                Some(0) => self.vox.enabled = !self.vox.enabled,
                // Anti-VOX ignores the speaker's sound reaching the microphone.
                Some(1) => self.vox.anti_vox_db = if anti { None } else { Some(6.0) },
                Some(_) => self.vox_open = !self.vox_open,
                None => {}
            }
            if !self.vox_open {
                return;
            }
            let reading = format!("{:.0} dBFS", status.mic_db.max(-99.0));
            ui::meter(ui, &ui::Meter { name: self.t("Level", "Seviye"), reading: &reading, value: status.mic_db, range: (-70.0, 0.0), warn: 0.0, bad: 0.0, ticks: &[], mark: Some(self.vox.threshold_db) });
            self.vox.threshold_db = ui::slider(ui, self.t("Threshold", "Eşik"), self.vox.threshold_db as f64, -70.0..=0.0, 1.0, " dB").0 as f32;
            self.vox.hang_ms = ui::slider(ui, self.t("Hang", "Bekleme"), self.vox.hang_ms as f64, 100.0..=2000.0, 50.0, " ms").0 as _;
            let (v, r) = ui::slider(ui, self.t("Pre-roll", "Ön tampon"), self.vox.preroll_ms as f64, 0.0..=300.0, 10.0, " ms");
            r.on_hover_text(self.t("Delays the microphone so the first syllable is sent too", "İlk hece de gitsin diye mikrofon sesini geciktirir"));
            self.vox.preroll_ms = v as _;
            if let Some(m) = self.vox.anti_vox_db {
                self.vox.anti_vox_db = Some(ui::slider(ui, "Anti-VOX", m as f64, 0.0..=20.0, 1.0, " dB").0 as f32);
            }
        });
    }

    /// The recorded messages: an empty one is recorded with a click, a recorded one sent.
    fn voice_ui(&mut self, ui: &mut egui::Ui) {
        let rate = qo_all::audio::RATE;
        let Some((state, listener)) = self.engine.as_ref().map(|e| (e.voice.clone(), e.listener.clone())) else { return };
        let (recorded, full, sending) = {
            let v = state.lock().unwrap();
            let sending = v.sending.as_ref().map(|(clip, pos)| (clip.clone(), clip.len().saturating_sub(*pos) as f64 / rate));
            (v.recording.as_ref().map(|r| r.len() as f64 / rate), v.full(rate), sending)
        };
        let can = self.armed && matches!(self.tx_capable, Some(Ok(())));
        let (mut record, mut finish) = (None, full);
        let width = ((ui.available_width() - 3.0 * (voice::SLOTS as f32 - 1.0)) / voice::SLOTS as f32).floor();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            for i in 0..voice::SLOTS {
                let n = i + 1;
                let going = self.clips[i].as_ref().and_then(|c| sending.as_ref().filter(|(s, _)| std::sync::Arc::ptr_eq(s, c))).map(|(_, left)| *left);
                let (text, on, color) = match (&self.clips[i], self.recording == Some(i)) {
                    (_, true) => (format!("■ {n}  {:.0} s", recorded.unwrap_or(0.0)), true, ALERT()),
                    (None, _) => (format!("{n}: {}", self.t("empty", "boş")), false, MUTED()),
                    (Some(_), _) if going.is_some() => (format!("■ {n}  {:.0} s", going.unwrap_or(0.0)), true, ALERT()),
                    (Some(c), _) => (format!("▶ {n}  {:.0} s", c.len() as f64 / rate), false, LIT()),
                };
                let tip = match (&self.clips[i], self.recording == Some(i)) {
                    (_, true) => self.t("Click: recording ends", "Tık: kayıt biter"),
                    (None, _) => self.t("Empty. Click: record from the microphone", "Boş. Tık: mikrofondan kaydet"),
                    (Some(_), _) if can => self.t("Click: send. Right click: listen, record again, delete", "Tık: yayınla. Sağ tık: dinle, yeniden kaydet, sil"),
                    (Some(_), _) => self.t("TX is off. Click: listen. Right click: record again, delete", "TX kapalı. Tık: dinle. Sağ tık: yeniden kaydet, sil"),
                };
                let r = ui::key(ui, &text, on, color, vec2(width, 24.0)).on_hover_text(tip);
                if r.clicked() {
                    match &self.clips[i] {
                        _ if self.recording == Some(i) => finish = true,
                        _ if self.recording.is_some() => {}
                        None => record = Some(i),
                        Some(_) if going.is_some() => state.lock().unwrap().sending = None,
                        Some(c) if can => state.lock().unwrap().send(c.clone()),
                        Some(_) if listener.echo().0 => listener.toggle_echo(),
                        Some(c) => listener.play(c.to_vec()),
                    }
                }
                if let Some(c) = self.clips[i].clone().filter(|_| self.recording.is_none() && going.is_none()) {
                    r.context_menu(|ui| {
                        if ui.button(self.t("Listen", "Dinle")).clicked() {
                            listener.play(c.to_vec());
                            ui.close();
                        }
                        if ui.button(self.t("Record again", "Yeniden kaydet")).clicked() {
                            record = Some(i);
                            ui.close();
                        }
                        if ui.button(self.t("Delete", "Sil")).clicked() {
                            self.clips[i] = None;
                            if let Some(p) = voice::path(i) {
                                let _ = std::fs::remove_file(p);
                            }
                            ui.close();
                        }
                    });
                }
            }
        });
        if let Some(i) = record {
            self.recording = Some(i);
            state.lock().unwrap().recording = Some(Vec::new());
        } else if finish && let Some(i) = self.recording.take() {
            // Nothing said: what was there stays.
            let audio = state.lock().unwrap().recording.take().unwrap_or_default();
            if let Some(clip) = voice::trim(&audio, rate) {
                if let Some(Err(e)) = voice::path(i).map(|p| voice::save(&p, &clip, rate)) {
                    self.warning = Some(e);
                }
                self.clips[i] = Some(std::sync::Arc::new(clip));
            }
        }
    }

    /// Keying, always at the foot of the right column.
    fn on_air(&mut self, ui: &mut egui::Ui) {
        let status = self.engine.as_ref().map(|e| e.tx_status.lock().unwrap().clone()).unwrap_or_default();
        let can = matches!(self.tx_capable, Some(Ok(())));
        let on = status.state == TxState::Transmit;
        let clock = |s: u64| format!("{}:{:02}", s / 60, s % 60);
        let note = match status.remaining.filter(|_| on) {
            Some(r) => format!("{} {}", self.t("left", "kalan"), clock(r.as_secs())),
            None => format!("{} {}", self.t("limit", "süre sınırı"), clock(self.time_out_s as u64)),
        };
        ui::group(ui, self.t("Transmission", "Yayın"), &note, |ui| {
            if let Some(Err(why)) = &self.tx_capable {
                let text = if !self.config.tx_enabled {
                    self.t("Receive only: TX is off in the settings", "Yalnızca alıcı: TX ayarlarda kapalı").to_string()
                } else {
                    format!("{}: {why}", self.t("Receive only", "Yalnızca alıcı"))
                };
                ui.label(RichText::new(text).size(11.5).color(TX()));
            }
            let w = ((ui.available_width() - 4.0) / 2.0).floor();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let text = if self.armed { self.t("TX enabled", "TX etkin") } else { self.t("TX disabled", "TX kapalı") };
                if ui.add_enabled_ui(can, |ui| ui::key(ui, text, self.armed, LIT(), vec2(w, 32.0))).inner.clicked() {
                    self.armed = !self.armed;
                    if !self.armed {
                        self.ptt_latched = false;
                        self.tune = false;
                    }
                }
                // Tune in every mode: a steady tone where the signal will be, to find it
                // on the waterfall and set the power.
                let tip = match self.digital {
                    Some(_) => self.t("A steady tone on the FT transmit frequency", "FT gönderme frekansında sabit bir ton"),
                    None if self.mode == Mode::Cw => self.t("A steady carrier on the dial", "Dinleme frekansında sabit bir taşıyıcı"),
                    None => self.t("A steady tone 1 kHz above the dial", "Dinleme frekansının 1 kHz üstünde sabit bir ton"),
                };
                if ui.add_enabled_ui(can && self.armed, |ui| ui::key(ui, "Tune", self.tune, ALERT(), vec2(w, 32.0))).inner.on_hover_text(tip).clicked() {
                    self.tune = !self.tune;
                }
            });
            // In FT8/FT4 the sequence keys the transmitter, in CW the keyer: no PTT.
            if self.digital.is_none() && self.mode != Mode::Cw {
                let left = status.remaining.filter(|_| on).map(|r| r.as_secs_f32() / self.time_out_s.max(1) as f32);
                if ui::ptt_key(ui, self.ptt_latched || on, can && self.armed, left) && can && self.armed {
                    self.ptt_latched = !self.ptt_latched;
                }
            }
            let (state, color) = match status.state {
                TxState::Transmit => (self.t("On the air", "Yayında").to_string(), ALERT()),
                TxState::Receive => (self.t("Receiving", "Alışta").to_string(), GOOD()),
                TxState::Blocked(b) => (self.blocked_text(b).to_string(), TX()),
            };
            ui.label(RichText::new(state).color(color));
            let rate = self.config.tx_rate();
            if on && status.sent_rate > 0.0 && status.sent_rate < rate * 0.9 {
                let text = format!("{} {:.2}/{:.2} MS/s", self.t("The link is too slow:", "Bağlantı yetmiyor:"), status.sent_rate / 1e6, rate / 1e6);
                ui.label(RichText::new(text).size(11.5).color(ALERT()));
            }
            if let Some(e) = &status.error {
                ui.label(RichText::new(e).size(11.5).color(ALERT()));
            }
        });
    }

    // ---- Band strip, spectrum and waterfall ---------------------------------------

    /// Colour of a part of the band plan.
    fn segment_color(use_: bandplan::Use) -> Color32 {
        match use_ {
            bandplan::Use::Beacon => Color32::from_rgb(0xa0, 0x40, 0x38),
            bandplan::Use::Cw => Color32::from_rgb(0x3f, 0x7a, 0x4a),
            bandplan::Use::Digital => Color32::from_rgb(0x37, 0x64, 0x8f),
            bandplan::Use::Mixed => Color32::from_rgb(0x59, 0x6a, 0x78),
            bandplan::Use::Ssb => Color32::from_rgb(0x8a, 0x6a, 0x2a),
        }
    }

    /// The band plan's segments from `lo` to `hi` (Hz) over `rect`.
    fn band_plan(&self, p: &egui::Painter, rect: Rect, lo: f64, hi: f64) {
        let x_of = |hz: f64| rect.left() + ((hz - lo) / (hi - lo)) as f32 * rect.width();
        for (a, b, use_) in bandplan::SEGMENTS {
            let r = Rect::from_min_max(pos2(x_of(a).max(rect.left()), rect.top()), pos2(x_of(b).min(rect.right()), rect.bottom()));
            if r.width() <= 0.0 {
                continue;
            }
            p.rect_filled(r, CornerRadius::ZERO, Self::segment_color(use_));
            p.vline(r.right(), r.y_range(), Stroke::new(1.0, Color32::from_black_alpha(90)));
            let label = match use_ {
                bandplan::Use::Digital => self.t("FT8, digital", "FT8, dijital").to_string(),
                u => u.label().to_string(),
            };
            let galley = p.layout_no_wrap(label, FontId::proportional(11.0), Color32::WHITE);
            if galley.size().x + 6.0 < r.width() {
                p.galley(r.center() - galley.size() / 2.0, galley, Color32::WHITE);
            }
        }
    }

    /// The whole transponder in a strip over a zoomed spectrum: what is elsewhere stays in
    /// sight. A click goes there.
    fn band_strip(&mut self, ui: &mut egui::Ui) {
        let (outer, _) = ui.allocate_exact_size(vec2(ui.available_width(), 52.0), Sense::hover());
        let rect = Rect::from_min_max(outer.min + vec2(GUTTER, 1.0), outer.max - vec2(1.0, 1.0));
        let response = ui.interact(rect, ui.id().with("band_strip"), Sense::click());
        let tex = self.strip_tex.get_or_insert_with(|| ui.ctx().load_texture("band", self.strip.clone(), TextureOptions::LINEAR)).clone();
        let p = ui.painter_at(outer);
        p.rect_filled(outer, CornerRadius::ZERO, CARD());
        p.rect_stroke(outer, CornerRadius::ZERO, Stroke::new(1.0, BORDER()), egui::StrokeKind::Inside);
        let plan = Rect::from_min_max(pos2(rect.left(), rect.bottom() - 15.0), rect.max);
        let picture = Rect::from_min_max(rect.min, pos2(rect.right(), plan.top()));
        p.image(tex.id(), picture, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        let (lo, hi) = self.strip_band;
        self.band_plan(&p, plan, lo, hi);
        let x_of = |hz: f64| rect.left() + ((hz - lo) / (hi - lo)) as f32 * rect.width();
        let (a, b) = self.view_band();
        let view = Rect::from_min_max(pos2(x_of(a), rect.top()), pos2(x_of(b), rect.bottom()));
        p.rect_filled(view, CornerRadius::ZERO, Color32::from_white_alpha(30));
        p.rect_stroke(view, CornerRadius::ZERO, Stroke::new(1.0, Color32::WHITE), egui::StrokeKind::Inside);
        p.vline(x_of(self.tx_signal()), picture.y_range(), Stroke::new(1.0, Color32::from_rgb(0xf0, 0xb0, 0x4c)));
        p.vline(x_of(self.rx_listen()), picture.y_range(), Stroke::new(1.0, Color32::WHITE));
        let hz_of = |x: f32| lo + ((x - rect.left()) / rect.width()) as f64 * (hi - lo);
        if let Some(pos) = response.hover_pos() {
            let hz = hz_of(pos.x);
            let text = format!("{:.3} MHz, {}", hz / 1e6, bandplan::segment(hz));
            response.clone().on_hover_text_at_pointer(text);
        }
        // In FT8/FT4 the dial stays where it is.
        if response.clicked()
            && self.digital.is_none()
            && let Some(pos) = response.interact_pointer_pos()
        {
            let hz = hz_of(pos.x);
            self.rx_dial = (hz / 10.0).round() * 10.0;
            self.zoom_center = self.rx_dial;
            self.clear_waterfall();
            self.line.clear();
        }
    }

    fn spectrum(&mut self, ui: &mut egui::Ui) {
        let outer = ui.available_rect_before_wrap();
        // The scales stand in a margin at the left.
        let rect = Rect::from_min_max(outer.min + vec2(GUTTER, 1.0), outer.max - vec2(1.0, 1.0));
        let response = ui.interact(rect, ui.id().with("spectrum"), Sense::click());
        let tex = self
            .waterfall_tex
            .get_or_insert_with(|| ui.ctx().load_texture("waterfall", self.waterfall.clone(), TextureOptions::LINEAR))
            .clone();
        let margin = ui.painter_at(outer);
        margin.rect_filled(outer, CornerRadius::ZERO, CARD());
        margin.rect_stroke(outer, CornerRadius::ZERO, Stroke::new(1.0, BORDER()), egui::StrokeKind::Inside);
        let painter = ui.painter_at(rect);
        let spec = Rect::from_min_size(rect.min, vec2(rect.width(), (rect.height() * 0.4).max(70.0)));
        painter.rect_filled(spec, CornerRadius::ZERO, DEEP());
        // Under the spectrum the frequency axis; not zoomed in, the band plan as well
        // (otherwise it is in the strip above).
        let strip_h = if self.zoom == 0 { 15.0 } else { 0.0 };
        let axis = Rect::from_min_max(pos2(rect.left(), spec.bottom()), pos2(rect.right(), spec.bottom() + strip_h + 17.0));
        let wf = Rect::from_min_max(pos2(rect.left(), axis.bottom()), rect.max);
        painter.image(tex.id(), wf, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);

        let (lo_hz, hi_hz) = if self.line.is_empty() { self.view_band() } else { self.line_band };
        let width_hz = (hi_hz - lo_hz).max(1.0);
        let x_of = |hz: f64| rect.left() + ((hz - lo_hz) / width_hz) as f32 * rect.width();
        let hz_of = |x: f32| lo_hz + ((x - rect.left()) / rect.width()) as f64 * width_hz;
        let small = FontId::proportional(11.0);

        // Beacons: nobody transmits there.
        for (a, b) in bandplan::RESERVED_HZ {
            let r = Rect::from_min_max(pos2(x_of(a).max(rect.left()), spec.top()), pos2(x_of(b).min(rect.right()), spec.bottom()));
            if r.width() > 0.0 {
                painter.rect_filled(r, CornerRadius::ZERO, ALERT().gamma_multiply(0.08));
            }
        }
        // Frequency grid and axis.
        let step = ui::nice_step(width_hz / (rect.width() as f64 / 85.0));
        painter.rect_filled(axis, CornerRadius::ZERO, CARD());
        let strip = Rect::from_min_size(axis.min, vec2(axis.width(), strip_h));
        if strip_h > 0.0 {
            self.band_plan(&painter, strip, lo_hz, hi_hz);
        }
        let scale_y = (strip.bottom() + axis.bottom()) / 2.0;
        let mut f = (lo_hz / step).ceil() * step;
        while f <= hi_hz {
            let x = x_of(f);
            painter.vline(x, spec.y_range(), Stroke::new(1.0, GRID()));
            let label = if step >= 1e3 { format!("{:.3}", f / 1e6) } else { format!("{:.4}", f / 1e6) };
            // At the edges the label moves in, so it stays whole.
            let galley = painter.layout_no_wrap(label, small.clone(), MUTED());
            let half = galley.size().x / 2.0 + 2.0;
            let at = x.clamp(rect.left() + half, (rect.right() - half).max(rect.left() + half));
            painter.galley(pos2(at - half + 2.0, scale_y - galley.size().y / 2.0), galley, MUTED());
            f += step;
        }
        // Level scale in dBm (per FFT bin), every 10 dB, or 20 and more where there is
        // little height.
        let (db_lo, db_hi) = (self.floor - 6.0, self.floor + 55.0);
        let y_of = |db: f32| spec.bottom() - ((db - db_lo) / (db_hi - db_lo)).clamp(0.0, 1.0) * (spec.height() - 10.0);
        let off = self.dbm(0.0);
        let per_10 = (y_of(db_lo) - y_of(db_lo + 10.0)).max(1.0);
        let db_step = [10.0, 20.0, 30.0].into_iter().find(|s| per_10 * s / 10.0 >= 17.0).unwrap_or(60.0);
        let mut d = ((db_lo + off) / db_step).ceil() * db_step;
        while d <= db_hi + off {
            let y = y_of(d - off);
            if y > spec.top() + 6.0 && y < spec.bottom() - 4.0 {
                painter.hline(rect.x_range(), y, Stroke::new(1.0, GRID()));
                margin.text(pos2(rect.left() - 4.0, y), Align2::RIGHT_CENTER, format!("{d:.0}").replace('-', "−"), FontId::proportional(10.5), MUTED());
            }
            d += db_step;
        }
        // Time scale of the waterfall.
        let total = self.frame_s * WATERFALL_ROWS as f32;
        let t_step = ui::nice_step((total / (wf.height() / 45.0).max(1.0)) as f64) as f32;
        let mut t = t_step;
        while t < total {
            let y = wf.top() + t / total * wf.height();
            if y < wf.bottom() - 6.0 {
                margin.hline(rect.left() - 4.0..=rect.left(), y, Stroke::new(1.0, MUTED()));
                margin.text(pos2(rect.left() - 6.0, y), Align2::RIGHT_CENTER, format!("{t:.0} s"), FontId::proportional(10.5), MUTED());
            }
            t += t_step;
        }
        // Spectrum line, filled below.
        if self.line.len() > 1 {
            let n = self.line.len();
            let points: Vec<egui::Pos2> =
                self.line.iter().enumerate().map(|(i, &v)| pos2(rect.left() + (i as f32 + 0.5) / n as f32 * rect.width(), y_of(v))).collect();
            let mut mesh = egui::Mesh::default();
            let fill = TRACE().gamma_multiply(0.2);
            for p in &points {
                mesh.colored_vertex(*p, fill);
                mesh.colored_vertex(pos2(p.x, spec.bottom()), fill);
            }
            for i in 0..(n as u32 - 1) {
                let k = i * 2;
                mesh.add_triangle(k, k + 1, k + 2);
                mesh.add_triangle(k + 1, k + 3, k + 2);
            }
            painter.add(egui::Shape::mesh(mesh));
            if self.peak_hold && self.peaks.len() == n {
                let top = self.peaks.iter().enumerate().map(|(i, &v)| pos2(points[i].x, y_of(v))).collect();
                painter.add(egui::Shape::line(top, Stroke::new(1.0, TRACE().gamma_multiply(0.5))));
            }
            painter.add(egui::Shape::line(points, Stroke::new(1.2, TRACE())));
        }
        // Receiver passband and dial. Over the waterfall, which is dark on both themes,
        // in light tones.
        let over = wf.y_range();
        let (pa, pb) = self.mode.passband(self.rx_width());
        let listen = self.rx_listen();
        let band = |y: egui::Rangef| {
            let r = Rect::from_x_y_ranges(x_of(listen + pa)..=x_of(listen + pb), y);
            if r.width() < 3.0 { r.expand2(vec2((3.0 - r.width()) / 2.0, 0.0)) } else { r }
        };
        painter.rect_filled(band(spec.y_range()), CornerRadius::ZERO, RX().gamma_multiply(0.13));
        painter.rect_filled(band(over), CornerRadius::ZERO, Color32::from_white_alpha(30));
        let rx_x = x_of(listen);
        painter.vline(rx_x, spec.y_range(), Stroke::new(1.0, RX()));
        painter.vline(rx_x, over, Stroke::new(1.0, Color32::from_white_alpha(190)));
        let flag = |x: f32, text: &str, color: Color32, left: bool| {
            let galley = painter.layout_no_wrap(text.into(), ui::semi(11.0), DEEP());
            let w = galley.size().x + 8.0;
            let r = Rect::from_min_size(pos2(if left { x - w - 2.0 } else { x + 3.0 }, spec.top() + 3.0), vec2(w, 15.0));
            painter.rect_filled(r, CornerRadius::ZERO, color);
            painter.galley(r.center() - galley.size() / 2.0, galley, DEEP());
        };
        // In FT8/FT4 the own tones lie above the dial: the flags stand the other way round.
        flag(rx_x, "RX", RX(), self.digital.is_some());
        // Transmitter dial.
        let amber = Color32::from_rgb(0xf0, 0xb0, 0x4c);
        if let Some(p) = self.digital {
            // FT8/FT4: the tones' place.
            let a = self.tx_signal() + self.ft.audio_hz;
            let (x0, x1) = (x_of(a), x_of(a + FtPanel::signal_width(p)).max(x_of(a) + 2.0));
            painter.rect_stroke(Rect::from_x_y_ranges(x0..=x1, spec.y_range()), CornerRadius::ZERO, Stroke::new(1.5, TX()), egui::StrokeKind::Middle);
            painter.rect_stroke(Rect::from_x_y_ranges(x0..=x1, over), CornerRadius::ZERO, Stroke::new(1.5, amber), egui::StrokeKind::Middle);
            flag(x1, "TX", TX(), false);
        } else {
            let tx_x = x_of(self.tx_signal());
            ui::dashed_vline(&painter, tx_x, spec.top(), spec.bottom(), Stroke::new(1.5, TX()));
            ui::dashed_vline(&painter, tx_x, wf.top(), wf.bottom(), Stroke::new(1.5, amber));
            flag(tx_x, "TX", TX(), true);
        }

        // Hover readout.
        if let Some(p) = response.hover_pos() {
            let hz = hz_of(p.x);
            painter.vline(p.x, spec.y_range(), Stroke::new(1.0, MUTED().gamma_multiply(0.6)));
            let text = format!("{:.3} MHz, {}", hz / 1e6, bandplan::segment(hz));
            let galley = painter.layout_no_wrap(text, FontId::proportional(12.0), TEXT());
            let size = galley.size() + vec2(10.0, 4.0);
            let x = if p.x + 8.0 + size.x > rect.right() { p.x - 8.0 - size.x } else { p.x + 8.0 };
            let r = Rect::from_min_size(pos2(x, spec.top() + 22.0), size);
            painter.rect_filled(r, CornerRadius::ZERO, CARD());
            painter.rect_stroke(r, CornerRadius::ZERO, Stroke::new(1.0, BORDER()), egui::StrokeKind::Inside);
            painter.galley(r.min + vec2(5.0, 2.0), galley, TEXT());
            let (steps, shift) = ui::wheel_steps(ui);
            if steps != 0 {
                self.tune_rx(self.rx_dial + steps as f64 * if shift { 100.0 } else { 10.0 });
            }
        }
        let place = |app: &Self, x: f32| {
            let hz = hz_of(x);
            if app.auto_lock {
                tune::snap(&app.line, app.line_band.0, app.line_band.1, hz, app.mode).unwrap_or(hz)
            } else {
                hz
            }
        };
        if response.clicked()
            && let Some(pos) = response.interact_pointer_pos()
        {
            if let Some(p) = self.digital {
                // FT8/FT4: a click sets where the own tones go (the dial stays).
                let max = 2_700.0 - FtPanel::signal_width(p);
                self.ft.audio_hz = (hz_of(pos.x) - self.tx_signal()).clamp(300.0, max).round();
            } else {
                let hz = place(self, pos.x);
                self.tune_rx(hz);
            }
        }
        if response.secondary_clicked()
            && let Some(p) = response.interact_pointer_pos()
        {
            self.tx_dial = (place(self, p.x) / 10.0).round() * 10.0;
            self.linked = false;
        }
    }

    // ---- Under the waterfall ------------------------------------------------------

    /// Decoders, CW sending and the log, side by side.
    fn lower(&mut self, ui: &mut egui::Ui) {
        let h = ui.available_height();
        let w = ui.available_width();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if self.mode == Mode::Cw {
                let side = (w * 0.36).clamp(300.0, 420.0);
                let half = ((w - side - 12.0) / 2.0).floor();
                self.decoders(ui, vec2(half, h));
                let (mut head, mut body) = ui::pane(ui, vec2(side, h), 8.0);
                self.cw_card(&mut head, &mut body);
                self.log_ui(ui, vec2(half, h), false);
            } else {
                let half = ((w - 6.0) / 2.0).floor();
                self.decoders(ui, vec2(half, h));
                self.log_ui(ui, vec2(half, h), false);
            }
        });
    }

    fn decoders(&mut self, ui: &mut egui::Ui, size: egui::Vec2) {
        let (mut head, mut body) = ui::pane(ui, size, 0.0);
        let title = match self.tab {
            DecoderTab::Cw => format!("{}, {:.3}", self.t("Decoded", "Çözülen"), self.rx_dial / 1e6),
            _ => format!("{}, {:.3}", self.t("Decoded", "Çözülen"), FT_DIAL_HZ / 1e6),
        };
        ui::title(&mut head, title);
        head.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            for (tab, name) in [(DecoderTab::Cw, "CW"), (DecoderTab::Ft4, "FT4"), (DecoderTab::Ft8, "FT8")] {
                if ui::small_key(ui, name, self.tab == tab).clicked() {
                    self.tab = tab;
                }
            }
        });
        let ui = &mut body;
        let note = |ui: &mut egui::Ui, text: &str| {
            ui.painter().rect_filled(ui.max_rect(), CornerRadius::ZERO, DEEP());
            ui.painter().text(ui.max_rect().min + vec2(8.0, 6.0), Align2::LEFT_TOP, text, FontId::proportional(12.5), MUTED());
        };
        let Some(e) = &self.engine else { return };
        if self.tab != DecoderTab::Cw {
            let (worker, p) = if self.tab == DecoderTab::Ft8 { (&e.ft8, &FT8) } else { (&e.ft4, &FT4) };
            let messages = worker.messages();
            if self.tab == DecoderTab::Ft4 && !self.ft4_on {
                note(ui, self.t("FT4 decoding is off.", "FT4 çözme kapalı."));
                ui.add_space(28.0);
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    if ui::choice(ui, self.t("Decode FT4", "FT4 çöz"), false, LIT()) {
                        self.ft4_on = true;
                    }
                });
                return;
            }
            if messages.is_empty() {
                note(ui, self.t("Waiting for the end of the slot…", "Dilimin sonu bekleniyor…"));
                return;
            }
            let tip = self.t("Double click: to this mode, with this station", "Çift tık: bu moda geç, bu istasyonu seç");
            if let Some(m) = self.ft.rows(ui, &messages, tip, self.lang == Lang::Tr) {
                // The station is only picked: nothing goes out until Tx is enabled there.
                self.set_digital(Some(p));
                self.ft.pick(&m, p, false, self.lang == Lang::Tr);
            }
            return;
        }
        let (speed, text) = match (self.mode, e.listener.cw()) {
            (Mode::Cw, Some(cw)) => {
                // The last 600 characters (by character: Turkish letters are wider).
                let count = cw.text.chars().count();
                (format!("{:.0} WPM {}", cw.wpm, if cw.key_down { "■" } else { "" }), cw.text.chars().skip(count.saturating_sub(600)).collect::<String>())
            }
            _ => {
                note(ui, self.t("Switch to CW and click a CW signal.", "CW'ye geçip bir CW sinyaline tıklayın."));
                return;
            }
        };
        ui.painter().rect_filled(ui.max_rect(), CornerRadius::ZERO, DEEP());
        egui::Frame::new().inner_margin(egui::Margin::same(8)).show(ui, |ui| {
            ui.label(RichText::new(speed).color(MUTED()));
            egui::ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
                ui.label(RichText::new(text).size(15.0).color(TEXT()));
            });
        });
    }

    /// The mode new contacts are logged with.
    fn log_mode(&self) -> &'static str {
        match self.digital {
            Some(p) => p.name,
            None if self.mode == Mode::Cw => "CW",
            None => "SSB",
        }
    }

    /// The log, with what a new contact is logged with.
    fn log_ui(&mut self, ui: &mut egui::Ui, size: egui::Vec2, folds: bool) {
        let (my_call, my_grid) = (self.ft.seq.my_call.clone(), self.ft.seq.my_grid.clone());
        let st = Station { my_call: &my_call, my_grid: &my_grid, mode: self.log_mode(), tx_hz: self.uplink(), rx_hz: self.rx_listen() };
        let tr = self.lang == Lang::Tr;
        self.log.ui(ui, size, &st, folds, tr);
        if std::mem::take(&mut self.log.changed) {
            self.ft.reload_worked();
        }
    }

    /// CW sending: text, ready messages, speed, a straight key and paddles.
    fn cw_card(&mut self, head: &mut egui::Ui, ui: &mut egui::Ui) {
        let Some(e) = self.engine.as_ref() else { return };
        let keyer = e.keyer.clone();
        let call = self.ft.seq.my_call.clone();
        ui::title(head, self.t("CW sending", "CW gönderme"));
        self.cw_wpm = ui::slider(ui, self.t("Speed", "Hız"), self.cw_wpm, 8.0..=40.0, 1.0, " WPM").0;
        if !self.armed {
            ui.label(RichText::new(self.t("Switch TX on (right) to send", "Göndermek için sağdaki TX'i açın")).size(11.0).color(TX()));
        }
        // Text: Enter sends it.
        let hint = self.t("Text to send, Enter", "Gönderilecek metin, Enter");
        let r = ui.add(egui::TextEdit::singleline(&mut self.cw_text).desired_width(ui.available_width()).hint_text(hint));
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let mut send: Option<String> = None;
        ui.horizontal_wrapped(|ui| {
            if ui::choice(ui, self.t("Send", "Gönder"), false, TX()) || enter {
                send = Some(self.cw_text.clone());
                self.cw_text.clear();
            }
            if ui::choice(ui, self.t("Stop", "Durdur"), false, TX()) {
                keyer.lock().unwrap().stop();
            }
            let me = if call.is_empty() { "DE".to_string() } else { call.clone() };
            for (label, text) in [
                ("CQ", format!("CQ CQ CQ DE {me} {me} K")),
                ("DE", format!("DE {me} K")),
                ("599", "UR 599 5NN BK".to_string()),
                ("73", format!("TU 73 DE {me} <SK>")),
            ] {
                if ui::choice(ui, label, false, LIT()) {
                    send = Some(text);
                }
            }
        });
        if let Some(text) = send.filter(|t| !t.trim().is_empty())
            && self.armed
        {
            keyer.lock().unwrap().send(&text.to_uppercase());
        }
        let left = keyer.lock().unwrap().text_left();
        if left > 0 {
            let secs = left as f64 * 1.2 / self.cw_wpm;
            ui.label(RichText::new(format!("{} {secs:.0} s", self.t("Sending", "Gönderiliyor"))).size(11.0).color(ALERT()));
        }
        ui.add_space(4.0);
        // The keys: held with the mouse (or [ ] and Space on the keyboard).
        ui.horizontal(|ui| {
            let w = ((ui.available_width() - 12.0) / 3.0).floor();
            let key = |ui: &mut egui::Ui, label: &str| ui::key(ui, label, false, LIT(), vec2(w, 34.0)).is_pointer_button_down_on();
            let straight = key(ui, self.t("Key", "Anahtar"));
            let dit = key(ui, "· dit");
            let dah = key(ui, "— dah");
            let typing = ui.ctx().egui_wants_keyboard_input();
            let (k_straight, k_dit, k_dah) = ui.input(|i| (i.key_down(egui::Key::Space), i.key_down(egui::Key::OpenBracket), i.key_down(egui::Key::CloseBracket)));
            let armed = self.armed;
            let mut k = keyer.lock().unwrap();
            k.set_window(armed && (straight || (k_straight && !typing)), armed && (dit || (k_dit && !typing)), armed && (dah || (k_dah && !typing)));
        });
        ui.label(RichText::new(self.t("Keyboard: Space = key, [ = dit, ] = dah", "Klavye: Boşluk = anahtar, [ = dit, ] = dah")).size(11.0).color(DIM()));
    }

    /// FT8/FT4: band activity, the contact and the controls.
    fn ft_panes(&mut self, ui: &mut egui::Ui, p: &'static Protocol) {
        let tr = self.lang == Lang::Tr;
        let armed = self.armed && matches!(self.tx_capable, Some(Ok(())));
        let (w, h) = (ui.available_width() - 12.0, ui.available_height());
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let controls = (w * 0.33).clamp(290.0, 440.0);
            let activity = ((w - controls) * 0.62).floor();
            let qso = w - controls - activity;
            let (mut head, mut body) = ui::pane(ui, vec2(activity, h), 0.0);
            if let Some(e) = self.engine.as_ref() {
                self.ft.activity(&mut head, &mut body, e, p, tr);
            }
            let (mut head, mut body) = ui::pane(ui, vec2(qso, h), 0.0);
            self.ft.qso_pane(&mut head, &mut body, tr);
            let (mut head, mut body) = ui::pane(ui, vec2(controls, h), 7.0);
            self.ft.controls(&mut head, &mut body, self.engine.as_ref(), p, armed, tr);
        });
    }

    fn blocked_text(&self, b: Blocked) -> &'static str {
        match b {
            Blocked::NotArmed => self.t("TX is disabled", "TX kapalı"),
            Blocked::Band(Refusal::OnBeacon) => self.t("On a beacon: not allowed", "Beacon üzerinde: yasak"),
            Blocked::Band(Refusal::OutsideTransponder) => self.t("Outside the transponder", "Transponder dışında"),
            Blocked::TimedOut => self.t("Time-out: release PTT/VOX", "Süre doldu: PTT/VOX bırakın"),
            Blocked::NoRadio => self.t("No transmitter", "Verici yok"),
        }
    }

    // ---- Settings -----------------------------------------------------------------

    /// The radio being set up, from the settings' fields.
    fn edit_device(&self) -> DeviceChoice {
        match self.edit_kind {
            RadioKind::Simulator => DeviceChoice::Simulator,
            RadioKind::Iio => DeviceChoice::Iio(iio::normalize_uri(&self.edit_uri)),
            RadioKind::RtlUsb => DeviceChoice::RtlSdr(self.edit_rtl_index),
            RadioKind::RtlTcp => DeviceChoice::RtlTcp(self.edit_rtl_tcp.trim().to_string()),
            RadioKind::HackRf => {
                let sn = self.edit_hackrf.trim();
                DeviceChoice::HackRf((!sn.is_empty()).then(|| sn.to_string()))
            }
        }
    }

    /// The radio: its kind and address, transmitting or not, the sample rate.
    fn radio_settings(&mut self, ui: &mut egui::Ui) {
        ui::caption(ui, self.t("Radio", "Cihaz"));
        let kinds = [
            (RadioKind::Simulator, self.t("Simulator (no radio)", "Simülatör (cihazsız)")),
            (RadioKind::Iio, self.t("ADALM-Pluto, LibreSDR (AD936x), RX + TX", "ADALM-Pluto, LibreSDR (AD936x), RX + TX")),
            (RadioKind::RtlUsb, self.t("RTL-SDR on USB, RX only", "RTL-SDR, USB, yalnızca RX")),
            (RadioKind::RtlTcp, self.t("RTL-SDR over the network (rtl_tcp), RX only", "RTL-SDR, ağ üzerinden (rtl_tcp), yalnızca RX")),
            (RadioKind::HackRf, self.t("HackRF One on USB, RX only", "HackRF One, USB, yalnızca RX")),
        ];
        for (kind, label) in kinds {
            ui.radio_value(&mut self.edit_kind, kind, label);
        }
        ui.add_space(2.0);
        let small = |ui: &mut egui::Ui, text: String, color: Color32| {
            ui.label(RichText::new(text).size(11.0).color(color));
        };
        match self.edit_kind {
            RadioKind::Simulator => {}
            RadioKind::Iio => {
                ui.horizontal(|ui| {
                    ui.label("URI");
                    ui.text_edit_singleline(&mut self.edit_uri);
                });
                if ui.button(self.t("Search USB", "USB'de ara")).clicked() {
                    self.usb_found = iio::scan_usb();
                    if self.usb_found.is_empty() {
                        self.usb_found.push((String::new(), self.t("Nothing found on USB", "USB'de cihaz bulunamadı").into()));
                    }
                }
                for (uri, description) in self.usb_found.clone() {
                    if !uri.is_empty() && ui.button(format!("{uri}, {description}")).clicked() {
                        self.edit_uri = uri;
                    } else if uri.is_empty() {
                        small(ui, description, MUTED());
                    }
                }
                small(ui, self.t("Network: ip:192.168.2.1, USB: usb:1.2.5", "Ağ: ip:192.168.2.1, USB: usb:1.2.5").into(), DIM());
                if let Err(e) = iio::library_status() {
                    small(ui, format!("libiio: {e}"), ALERT());
                }
            }
            RadioKind::RtlUsb => {
                ui.horizontal(|ui| {
                    ui.label(self.t("Device no.", "Cihaz no."));
                    ui.add(egui::DragValue::new(&mut self.edit_rtl_index).range(0..=15));
                    if ui.button(self.t("Search USB", "USB'de ara")).clicked() {
                        self.rtl_found = qo_all::rtlsdr::devices();
                    }
                });
                for (i, d) in self.rtl_found.clone() {
                    if ui.selectable_label(self.edit_rtl_index == i, format!("#{i}, {d}")).clicked() {
                        self.edit_rtl_index = i;
                    }
                }
                match qo_all::rtlsdr::library_status() {
                    Err(e) => small(ui, format!("librtlsdr: {e}"), ALERT()),
                    Ok(()) if cfg!(windows) => small(ui, self.t("Windows: the dongle needs the WinUSB driver (Zadig)", "Windows: cihaz için WinUSB sürücüsü gerekir (Zadig)").into(), DIM()),
                    Ok(()) => {}
                }
            }
            RadioKind::RtlTcp => {
                ui.horizontal(|ui| {
                    ui.label(self.t("Server", "Sunucu"));
                    ui.add(egui::TextEdit::singleline(&mut self.edit_rtl_tcp).hint_text("192.168.1.20:1234"));
                });
                small(ui, self.t("On the other computer: rtl_tcp -a <its address>", "Diğer bilgisayarda: rtl_tcp -a <adresi>").into(), DIM());
            }
            RadioKind::HackRf => {
                ui.horizontal(|ui| {
                    ui.label(self.t("Serial no.", "Seri no."));
                    let hint = self.t("the first one", "ilk bulunan");
                    ui.add(egui::TextEdit::singleline(&mut self.edit_hackrf).desired_width(150.0).hint_text(hint));
                    if ui.button(self.t("Search", "Ara")).clicked() {
                        self.hackrf_found = qo_all::hackrf::devices();
                    }
                });
                for sn in self.hackrf_found.clone() {
                    if ui.selectable_label(self.edit_hackrf == sn, &sn).clicked() {
                        self.edit_hackrf = sn;
                    }
                }
                if let Err(e) = qo_all::hackrf::library_status() {
                    small(ui, format!("libhackrf: {e}"), ALERT());
                }
            }
        }
        let device = self.edit_device();
        // Transmitting: only on radios that can, and only after the warning.
        if device.can_transmit() {
            let mut on = self.edit_tx_enabled;
            let label = self.t("TX enabled (transmit with this radio)", "TX etkin (bu cihazla yayın yap)");
            let color = if on { ALERT() } else { TEXT() };
            if ui.checkbox(&mut on, RichText::new(label).color(color)).changed() {
                if on {
                    self.tx_warning = true;
                } else {
                    self.edit_tx_enabled = false;
                }
            }
            if !self.edit_tx_enabled {
                small(ui, self.t("Receive only: the transmitter stays off", "Yalnızca alıcı: verici kapalı kalır").into(), DIM());
            }
        }
        ui.add_space(4.0);
        ui.label(if device.can_transmit() { self.t("Sample rate (receive and transmit)", "Örnekleme hızı (alma ve gönderme)") } else { self.t("Sample rate", "Örnekleme hızı") });
        if !device.rates().contains(&self.edit_rate) {
            self.edit_rate = fit_rate(&device, if matches!(device, DeviceChoice::Iio(ref u) if u.starts_with("ip:")) { LOW_RATE } else { 2.4e6 });
        }
        for &rate in device.rates() {
            let label = match (&device, rate) {
                (DeviceChoice::Simulator | DeviceChoice::Iio(_), r) if r < 1e6 => self.t("0.6 MS/s, Pluto on Ethernet (FIR filter in the radio)", "0.6 MS/s, Ethernet'li Pluto (cihazda FIR filtresi)").to_string(),
                (DeviceChoice::Simulator | DeviceChoice::Iio(_), _) => self.t("2.4 MS/s, USB, LibreSDR", "2.4 MS/s, USB, LibreSDR").to_string(),
                (DeviceChoice::RtlSdr(_) | DeviceChoice::RtlTcp(_), r) if r < 2e6 => self.t("1.8 MS/s, for a slower network", "1.8 MS/s, yavaş ağ için").to_string(),
                (_, r) => format!("{:.1} MS/s", r / 1e6),
            };
            ui.radio_value(&mut self.edit_rate, rate, label);
        }
    }

    /// Asked before transmitting is allowed: an open output can damage the radio.
    fn tx_warning_ui(&mut self, ctx: &egui::Context) {
        let mut answer = None;
        egui::Modal::new(egui::Id::new("tx_warning")).show(ctx, |ui| {
            ui.set_max_width(420.0);
            ui.label(RichText::new(self.t("Transmit with this radio?", "Bu cihazla yayın yapılsın mı?")).size(17.0).strong().color(ALERT()));
            ui.add_space(6.0);
            ui.label(self.t(
                "Make sure an antenna (or a dummy load) is connected to the TX output and its SWR is good, and that the amplifier after it is set up. Transmitting into an open or badly matched output can damage the radio and the amplifier.",
                "TX çıkışına bir anten (ya da yapay yük) bağlı olduğundan, SWR'sinin düzgün olduğundan ve arkasındaki amplifikatörün hazır olduğundan emin olun. Açık ya da uyumsuz bir çıkışa yayın yapmak cihaza ve amplifikatöre zarar verebilir.",
            ));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(RichText::new(self.t("Yes, the antenna is connected", "Evet, anten bağlı")).color(BG())).fill(ALERT())).clicked() {
                    answer = Some(true);
                }
                if ui.button(self.t("Cancel", "Vazgeç")).clicked() {
                    answer = Some(false);
                }
            });
        });
        if let Some(yes) = answer {
            self.edit_tx_enabled = yes;
            self.tx_warning = false;
        }
    }

    /// PTT out and the CW key in on serial ports.
    fn serial_settings(&mut self, ui: &mut egui::Ui) {
        ui::caption(ui, self.t("Serial ports (PTT, CW key)", "Seri portlar (PTT, CW anahtarı)"));
        let none = self.t("none", "yok");
        let ports = self.ports.clone();
        let port_combo = |ui: &mut egui::Ui, salt: &str, value: &mut String| {
            let text = if value.is_empty() { none.to_string() } else { value.clone() };
            egui::ComboBox::from_id_salt(salt).width(110.0).selected_text(text).show_ui(ui, |ui| {
                ui.selectable_value(value, String::new(), none);
                for (name, driver) in &ports {
                    let label = if driver.is_empty() { name.clone() } else { format!("{name}, {driver}") };
                    ui.selectable_value(value, name.clone(), label);
                }
            });
        };
        egui::Grid::new("serial").num_columns(3).spacing(vec2(8.0, 4.0)).show(ui, |ui| {
            ui.label(self.t("PTT out", "PTT çıkışı"));
            port_combo(ui, "ptt_port", &mut self.edit_serial.ptt_port);
            let off = self.t("off", "kapalı");
            let line_name = |l: PttLine| if l == PttLine::Off { off } else { l.name() };
            egui::ComboBox::from_id_salt("ptt_line").width(70.0).selected_text(line_name(self.edit_serial.ptt_line)).show_ui(ui, |ui| {
                for l in PttLine::ALL {
                    ui.selectable_value(&mut self.edit_serial.ptt_line, l, line_name(l));
                }
            });
            ui.end_row();
            ui.label(self.t("CW key in", "CW anahtar girişi"));
            port_combo(ui, "key_port", &mut self.edit_serial.key_port);
            ui.label("");
            ui.end_row();
        });
        let wiring = |k: KeyInput, tr: bool| match (k, tr) {
            (KeyInput::Off, false) => "off",
            (KeyInput::Off, true) => "kapalı",
            (KeyInput::StraightCts, false) => "Straight key on CTS",
            (KeyInput::StraightCts, true) => "Düz anahtar CTS'de",
            (KeyInput::StraightDsr, false) => "Straight key on DSR",
            (KeyInput::StraightDsr, true) => "Düz anahtar DSR'de",
            (KeyInput::PaddleDsrCts, false) => "Paddle: dit DSR, dah CTS",
            (KeyInput::PaddleDsrCts, true) => "Paddle: dit DSR, dah CTS",
            (KeyInput::PaddleCtsDsr, false) => "Paddle: dit CTS, dah DSR",
            (KeyInput::PaddleCtsDsr, true) => "Paddle: dit CTS, dah DSR",
        };
        let tr = self.lang == Lang::Tr;
        egui::ComboBox::from_id_salt("key_input").width(220.0).selected_text(wiring(self.edit_serial.key_input, tr)).show_ui(ui, |ui| {
            for k in KeyInput::ALL {
                ui.selectable_value(&mut self.edit_serial.key_input, k, wiring(k, tr));
            }
        });
        ui.label(
            RichText::new(self.t(
                "PTT goes high while transmitting, in every mode. The key gets its supply from DTR and RTS (held high): wire it between DTR and CTS/DSR. It works in CW with TX enabled.",
                "PTT her modda yayın boyunca yüksek olur. Anahtar beslemesini DTR ve RTS'den alır (yüksek tutulur): DTR ile CTS/DSR arasına bağlayın. CW'de, TX etkinken çalışır.",
            ))
            .size(11.0)
            .color(DIM()),
        );
        if ui.small_button(self.t("Read the ports again", "Portları yeniden oku")).clicked() {
            self.ports = qo_all::serial::ports();
        }
        // What the lines do now.
        if self.serial.active() {
            let st = self.serial.state();
            let mut text = format!("PTT {}", if st.ptt { "⏺" } else { "○" });
            if self.serial.config.key_input != KeyInput::Off {
                let (s, dit, dah) = st.key;
                text += &format!(", {} {}{}{}", self.t("key", "anahtar"), if s { "■" } else { "□" }, if dit { " dit" } else { "" }, if dah { " dah" } else { "" });
            }
            ui.label(RichText::new(text).size(11.0).color(GOOD()));
        }
        for e in &self.serial.errors {
            ui.label(RichText::new(e).size(11.0).color(ALERT()));
        }
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            // Theme: applied at once.
            ui.horizontal(|ui| {
                ui.label(self.t("Theme", "Tema"));
                let light = ui::palette::light();
                let (night, paper) = (self.t("Dark", "Koyu"), self.t("Light", "Açık"));
                if ui.radio(!light, night).clicked() && light {
                    self.set_theme(ui.ctx(), false);
                }
                if ui.radio(light, paper).clicked() && !light {
                    self.set_theme(ui.ctx(), true);
                }
            });
            ui.add_space(6.0);
            self.radio_settings(ui);
            ui.add_space(8.0);
            ui::caption(ui, self.t("Receiver", "Alıcı"));
            ui.horizontal(|ui| {
                ui.label(self.t("LNB LO", "LNB LO"));
                ui.add(egui::DragValue::new(&mut self.edit_lnb_mhz).speed(0.001).suffix(" MHz").max_decimals(3));
            });
            ui.horizontal(|ui| {
                ui.label(self.t("Radio frequency error", "Cihaz frekans hatası"));
                ui.add(egui::DragValue::new(&mut self.edit_ppm).speed(0.1).range(-200.0..=200.0).suffix(" ppm").max_decimals(1));
            })
            .response
            .on_hover_text(self.t(
                "For radios without a TCXO (many RTL-SDRs, HackRF): the beacon lock looks only ±15 kHz around where the beacon should be. Positive: the radio tunes high.",
                "TCXO'suz cihazlar için (çoğu RTL-SDR, HackRF): beacon kilidi beacon'ın olması gereken yerin yalnızca ±15 kHz çevresine bakar. Pozitif: cihaz yüksek ayarlıyor.",
            ));
            ui.horizontal(|ui| {
                ui.label(self.t("dBm calibration", "dBm kalibrasyonu"));
                if ui.add(egui::DragValue::new(&mut self.dbm_cal).speed(0.5).range(-60.0..=60.0).suffix(" dB").max_decimals(1)).changed() {
                    self.save();
                }
            })
            .response
            .on_hover_text(self.t(
                "dBm readings are estimated from the radio's gain. Feed a known level (signal generator) and set this so the meter shows it.",
                "dBm değerleri cihaz kazancından tahmin edilir. Bilinen bir seviye (sinyal üreteci) verip gösterge onu gösterecek şekilde ayarlayın.",
            ));
            // Calibrating in one step: the level fed in, the meter's reading now.
            let reading = self.meter_dbm;
            ui.horizontal(|ui| {
                ui.label(self.t("Level fed in", "Verilen seviye"));
                ui.add(egui::DragValue::new(&mut self.cal_known_dbm).speed(0.5).range(-150.0..=0.0).suffix(" dBm").max_decimals(1));
                let ok = reading > -150.0;
                if ui.add_enabled(ok, egui::Button::new(self.t("Calibrate", "Kalibre et"))).clicked() {
                    self.dbm_cal = ((self.dbm_cal + self.cal_known_dbm - reading) * 10.0).round() / 10.0;
                    self.save();
                }
            })
            .response
            .on_hover_text(self.t(
                "With the generator's tone in the receiver's passband (manual gain): the calibration is set so the meter shows this level.",
                "Üretecin tonu alıcının geçiş bandındayken (elle kazanç): kalibrasyon, gösterge bu seviyeyi gösterecek şekilde ayarlanır.",
            ));
            ui.label(RichText::new(format!("{}: {reading:.1} dBm", self.t("Meter now", "Gösterge şu an"))).size(11.0).color(DIM()));
            ui.horizontal(|ui| {
                let label = self.t("Automatic gain", "Otomatik kazanç");
                ui.checkbox(&mut self.edit_auto_gain, label);
                ui.add_enabled(!self.edit_auto_gain, egui::Slider::new(&mut self.edit_gain, 0.0..=70.0).suffix(" dB").step_by(1.0));
            });
            ui.add_space(8.0);
            ui::caption(ui, self.t("Transmitter", "Verici"));
            let auto = self.t("Correct the uplink automatically", "Uplink'i otomatik düzelt");
            ui.checkbox(&mut self.auto_uplink, auto).on_hover_text(self.t(
                "Finds your own signal on the downlink while you transmit and moves the uplink so that it comes down on your dial (plus XIT)",
                "Yayın yaparken kendi sinyalinizi downlink'te bulur ve uplink'i, sinyal dinleme frekansınıza (artı XIT) insin diye kaydırır",
            ));
            ui.horizontal(|ui| {
                ui.label(self.t("Uplink correction", "Uplink düzeltmesi"));
                ui.add(egui::DragValue::new(&mut self.tx_correction).speed(10.0).suffix(" Hz"));
            })
            .response
            .on_hover_text(self.t(
                "Added to the uplink frequency so that your signal comes down where you listen",
                "Sinyaliniz dinlediğiniz yere insin diye uplink frekansına eklenir",
            ));
            ui.horizontal(|ui| {
                ui.label(self.t("Time-out", "Zaman aşımı"));
                ui.add(egui::Slider::new(&mut self.time_out_s, 30..=600).suffix(" s").step_by(10.0));
            });
            ui.add_space(8.0);
            ui::caption(ui, self.t("Station and log", "İstasyon ve log"));
            egui::Grid::new("station").num_columns(2).spacing(vec2(8.0, 4.0)).show(ui, |ui| {
                ui.label(self.t("Call sign", "Çağrı işareti"));
                ui.add(egui::TextEdit::singleline(&mut self.edit_call).desired_width(120.0).char_limit(11));
                ui.end_row();
                ui.label(self.t("Locator", "Lokatör"));
                ui.add(egui::TextEdit::singleline(&mut self.edit_grid).desired_width(120.0).char_limit(6));
                ui.end_row();
            });
            if geo::position(&self.edit_grid).is_some() {
                let text = match geo::pointing(&self.edit_grid) {
                    Some(p) => format!(
                        "{}: {} {:.1}°, {} {:.1}°, LNB {:.0}° {}",
                        self.t("Dish", "Çanak"),
                        self.t("azimuth", "azimut"),
                        p.azimuth,
                        self.t("elevation", "yükseliş"),
                        p.elevation,
                        p.skew.abs(),
                        if p.skew >= 0.0 { "↻" } else { "↺" },
                    ),
                    None => self.t("QO-100 is below the horizon there", "QO-100 orada ufkun altında").to_string(),
                };
                ui.label(RichText::new(text).size(11.0).color(DIM())).on_hover_text(self.t(
                    "Azimuth from true north (a compass shows magnetic north). LNB: turned from vertical, ↻ clockwise when you stand behind the dish and look at the satellite.",
                    "Azimut gerçek kuzeye göredir (pusula manyetik kuzeyi gösterir). LNB: dikeyden dönüş; ↻ çanağın arkasında durup uyduya bakarken saat yönü.",
                ));
            }
            ui.label(self.t("ADIF log file", "ADIF log dosyası"));
            ui.add(egui::TextEdit::singleline(&mut self.edit_log).desired_width(ui.available_width() - 10.0));
            ui.horizontal(|ui| {
                if ui.button(self.t("QO-ALL's own", "QO-ALL'ın kendi")).clicked() {
                    self.edit_log = ftpanel::default_log().display().to_string();
                }
                if let Some(w) = ftpanel::wsjtx_log()
                    && ui.button(self.t("WSJT-X's log", "WSJT-X logu")).clicked()
                {
                    self.edit_log = w.display().to_string();
                }
            });
            ui.label(RichText::new(format!("{} {}", self.ft.worked.len(), self.t("stations in the log", "istasyon logda"))).size(11.0).color(DIM()));
            ui.add_space(8.0);
            ui::caption(ui, self.t("Alerts (FT8/FT4)", "Uyarılar (FT8/FT4)"));
            egui::Grid::new("alerts").num_columns(3).spacing(vec2(10.0, 3.0)).show(ui, |ui| {
                ui.label("");
                ui.label(RichText::new(self.t("show", "göster")).size(11.0).color(MUTED()));
                ui.label(RichText::new(self.t("sound", "ses")).size(11.0).color(MUTED()));
                ui.end_row();
                ui.label(self.t("New DXCC", "Yeni DXCC"));
                ui.checkbox(&mut self.ft.alerts.dxcc_show, "");
                ui.checkbox(&mut self.ft.alerts.dxcc_sound, "");
                ui.end_row();
                ui.label(self.t("New locator (square)", "Yeni lokatör (kare)"));
                ui.checkbox(&mut self.ft.alerts.grid_show, "");
                ui.checkbox(&mut self.ft.alerts.grid_sound, "");
                ui.end_row();
            });
            ui.label(self.t("Country file (cty.dat)", "Ülke dosyası (cty.dat)"));
            let hint = self.t("found automatically", "kendiliğinden bulunur");
            ui.add(egui::TextEdit::singleline(&mut self.edit_cty).desired_width(ui.available_width() - 10.0).hint_text(hint));
            let (worked, known) = self.ft.entity_counts();
            let cty_state = match &self.ft.cty_path {
                Some(p) if known > 0 => format!("{known} {}, {worked} {}, {}", self.t("entities", "ülke"), self.t("worked", "çalışılmış"), p.display()),
                _ => self.t("Not found: install WSJT-X or give the file", "Bulunamadı: WSJT-X kurun ya da dosyayı girin").to_string(),
            };
            ui.label(RichText::new(cty_state).size(11.0).color(DIM()));
            ui.add_space(8.0);
            self.serial_settings(ui);
            ui.add_space(8.0);
            self.link_settings(ui);
            ui.add_space(12.0);
            // Only a change of the radio's set-up restarts it; the rest applies at once.
            let mut config = StationConfig {
                device: self.edit_device(),
                lnb_lo_hz: self.edit_lnb_mhz * 1e6,
                tx_enabled: self.edit_tx_enabled,
                ppm: self.edit_ppm,
                ..self.config.clone()
            }
            .with_rate(self.edit_rate);
            config.rx_gain = (!self.edit_auto_gain).then_some(self.edit_gain);
            let restart = StationConfig { rx_gain: self.config.rx_gain, ..config.clone() } != self.config;
            let label = if restart { self.t("Apply (restarts the radio)", "Uygula (cihaz yeniden başlar)") } else { self.t("Apply", "Uygula") };
            let width = ui.available_width() - 10.0;
            if ui::key(ui, label, true, LIT(), vec2(width, 28.0)).clicked() {
                if let DeviceChoice::Iio(u) = &config.device {
                    self.edit_uri = u.clone();
                }
                if !restart
                    && config.rx_gain != self.config.rx_gain
                    && let Some(e) = &self.engine
                {
                    e.set_gain(config.rx_gain);
                }
                self.config = config;
                self.ft.set_station(&self.edit_call, &self.edit_grid, std::path::PathBuf::from(self.edit_log.trim()));
                self.log.set_path(self.ft.log_path.clone());
                let cty = self.edit_cty.trim();
                self.ft.set_cty((!cty.is_empty()).then(|| std::path::PathBuf::from(cty)));
                if self.edit_serial != self.serial.config {
                    // The old ports are let go before the new ones open.
                    self.serial = SerialIo::start(SerialConfig::default());
                    self.serial = SerialIo::start(self.edit_serial.clone());
                    self.serial.attach(self.engine.as_ref().map(|e| e.serial_station()));
                }
                self.save();
                if restart {
                    self.start(ui.ctx());
                }
                self.show_settings = false;
            }
            ui.add_space(8.0);
            ui.label(RichText::new(format!("QO-ALL {}, GPL-3.0-or-later", env!("CARGO_PKG_VERSION"))).size(11.0).color(DIM()));
        });
    }
}

/// RIT or XIT: a switch, its offset and a key back to zero. Dragging or the mouse wheel
/// changes the offset by 10 Hz steps (Shift: 100 Hz).
fn offset_row(ui: &mut egui::Ui, name: &str, on: &mut bool, hz: &mut f64) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        if ui::key(ui, name, *on, LIT(), vec2(46.0, 24.0)).clicked() {
            *on = !*on;
        }
        let width = ui.available_width() - 31.0;
        let value = egui::DragValue::new(hz).speed(10.0).range(-5_000.0..=5_000.0).suffix(" Hz").custom_formatter(|v, _| format!("{v:+.0}"));
        let response = ui.add_enabled_ui(*on, |ui| ui.add_sized(vec2(width, 24.0), value)).inner;
        if *on && response.hovered() {
            let (steps, shift) = ui::wheel_steps(ui);
            *hz = (*hz + steps as f64 * if shift { 100.0 } else { 10.0 }).clamp(-5_000.0, 5_000.0);
        }
        if ui::key(ui, "0", false, LIT(), vec2(28.0, 24.0)).clicked() {
            *hz = 0.0;
        }
    });
    *hz = (*hz / 10.0).round() * 10.0;
}

/// A sound device chooser: the device picked (Some(None) = the system's default), and
/// whether the list was just opened (to read the devices again).
fn device_combo(ui: &mut egui::Ui, salt: &str, width: f32, list: &[qo_all::audio::OutputDevice], current: &Option<String>, default: &str) -> (Option<Option<String>>, bool) {
    let name = current.as_ref().and_then(|id| list.iter().find(|d| &d.id == id)).map_or(default.to_string(), |d| d.name.clone());
    let fits = ((width / 7.3) as usize).max(5);
    let short: String = if name.chars().count() > fits { name.chars().take(fits - 1).chain(['…']).collect() } else { name.clone() };
    let mut pick = None;
    let r = egui::ComboBox::from_id_salt(salt).width(width).selected_text(RichText::new(short).size(12.0)).show_ui(ui, |ui| {
        if ui.selectable_label(current.is_none(), default).clicked() {
            pick = Some(None);
        }
        for d in list {
            if ui.selectable_label(current.as_ref() == Some(&d.id), &d.name).clicked() {
                pick = Some(Some(d.id.clone()));
            }
        }
    });
    let r = r.response.on_hover_text(name);
    (pick.filter(|p| p != current), r.clicked())
}

/// Whether an AD936x radio opened at the low (Ethernet FIR) rate should rather run at
/// 2.4 MS/s: only an ADALM-Pluto needs the low rate (its Ethernet is 100 Mbit); other
/// boards on the network, such as the LibreSDR (gigabit, Tezuka firmware), lose the
/// connection with the low rate's FIR filters.
fn needs_full_rate(config: &StationConfig, model: &str) -> bool {
    matches!(config.device, DeviceChoice::Iio(_))
        && config.sample_rate < qo_all::iio::FIR_RATE_LIMIT
        && !model.trim().is_empty()
        && !model.to_lowercase().contains("pluto")
}

fn clock(secs: u64) -> String {
    let s = secs % 86_400;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

impl eframe::App for App {
    /// What goes on without the window being looked at: it is called before every drawing,
    /// and also while the window is minimised.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        // Space held = push to talk; Escape drops a latched PTT.
        let typing = ctx.egui_wants_keyboard_input();
        let (space, escape) = ctx.input(|i| (i.key_down(egui::Key::Space), i.key_pressed(egui::Key::Escape)));
        if escape {
            self.ptt_latched = false;
            self.tune = false;
            self.rig_ptt = false;
            if let Some(e) = &self.engine {
                e.voice.lock().unwrap().sending = None;
            }
        }
        // A recording is for the voice modes' card, where it is ended.
        let cw = self.mode == Mode::Cw && self.digital.is_none();
        if (cw || self.digital.is_some()) && self.recording.take().is_some() && let Some(e) = &self.engine {
            e.voice.lock().unwrap().recording = None;
        }
        self.serve_links();
        let cw = self.mode == Mode::Cw && self.digital.is_none();
        let ptt = self.armed && !cw && (self.ptt_latched || self.rig_ptt || (space && !typing));
        self.set_ptt(ptt);
        self.sync();
        if let (Some(p), Some(e)) = (self.digital, self.engine.as_ref()) {
            let (dial, uplink) = (self.tx_signal(), self.uplink());
            let armed = self.armed && matches!(self.tx_capable, Some(Ok(())));
            self.ft.update(e, p, armed, dial, uplink, self.lang == Lang::Tr);
        }
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let plain = |fill: Color32, x: i8, y: i8| egui::Frame::new().fill(fill).inner_margin(egui::Margin::symmetric(x, y));
        egui::Panel::top("menu").frame(plain(BG(), 4, 1)).show(ui, |ui| self.menu_bar(ui));
        egui::Panel::bottom("status").resizable(false).exact_size(24.0).frame(plain(RAISED(), 10, 3)).show(ui, |ui| self.status_bar(ui));
        // The receiver at the left, the transmitter at the right with its keys always at
        // the foot; what does not fit a low window scrolls.
        let column = |id: &'static str| egui::ScrollArea::vertical().id_salt(id).auto_shrink([false, false]);
        egui::Panel::left("receiver").resizable(false).exact_size(COLUMN).show_separator_line(false).frame(plain(BG(), 6, 6)).show(ui, |ui| {
            column("receiver").show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                self.receiver_column(ui);
            });
        });
        egui::Panel::right("transmitter").resizable(false).exact_size(COLUMN).show_separator_line(false).frame(plain(BG(), 6, 6)).show(ui, |ui| {
            egui::Panel::bottom("air").resizable(false).show_separator_line(false).frame(egui::Frame::new()).show(ui, |ui| self.on_air(ui));
            column("transmitter").show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                self.transmitter_column(ui);
            });
        });
        let middle = |top: i8, bottom: i8| egui::Frame::new().fill(BG()).inner_margin(egui::Margin { left: 0, right: 0, top, bottom });
        egui::Panel::top("vfos").show_separator_line(false).frame(middle(6, 0)).show(ui, |ui| self.vfos(ui));
        if self.zoom > 0 {
            egui::Panel::top("band").show_separator_line(false).frame(middle(6, 0)).show(ui, |ui| self.band_strip(ui));
        }
        // FT8 and FT4 have their own panels, with their own heights.
        if let Some(p) = self.digital {
            // Folded the log is another, fixed panel, so the open one keeps its height.
            let log = if self.log.folded {
                egui::Panel::bottom("log_line").resizable(false).exact_size(30.0)
            } else {
                egui::Panel::bottom("log_rows").resizable(true).default_size(140.0).size_range(90.0..=400.0)
            };
            log.show_separator_line(false).frame(middle(0, 6)).show(ui, |ui| {
                let size = ui.available_size();
                self.log_ui(ui, size, true);
            });
            egui::Panel::bottom("ft").resizable(true).default_size(268.0).size_range(180.0..=560.0).show_separator_line(false).frame(middle(0, 6)).show(ui, |ui| self.ft_panes(ui, p));
        } else {
            egui::Panel::bottom("lower").resizable(true).default_size(215.0).size_range(120.0..=520.0).show_separator_line(false).frame(middle(0, 6)).show(ui, |ui| self.lower(ui));
        }
        egui::CentralPanel::default().frame(middle(6, 6)).show(ui, |ui| self.spectrum(ui));
        if self.show_settings {
            let mut open = true;
            let height = (ui.ctx().content_rect().height() - 120.0).clamp(300.0, 760.0);
            egui::Window::new(self.t("Settings", "Ayarlar"))
                .id(egui::Id::new("settings"))
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_pos(ui.ctx().content_rect().center() - vec2(200.0, height / 2.0 + 20.0))
                .show(ui.ctx(), |ui| {
                    ui.set_width(400.0);
                    ui.set_height(height);
                    self.settings_panel(ui);
                });
            self.show_settings &= open;
        }
        if self.tx_warning {
            self.tx_warning_ui(ui.ctx());
        }
    }

    fn on_exit(&mut self) {
        self.set_ptt(false);
        self.save();
        self.engine = None;
    }
}
