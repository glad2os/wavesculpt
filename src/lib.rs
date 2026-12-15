//! WaveSculpt — многополосный LFO volume shaper (VST3 / CLAP) с
//! темпо-синхронным осциллографом.
//!
//! Потоки:
//! * **Audio thread** (`process`) — только чтение `triple_buffer::Output`
//!   (LUT кривых), запись в `rtrb::Producer` (пакеты осциллографа) и
//!   атомики транспорта. Ни аллокаций, ни мьютексов, ни паник.
//! * **GUI thread** — редактирует кривые, «запекает» LUT в
//!   `triple_buffer::Input`, вычитывает `rtrb::Consumer`.
//! * **Host / main thread** (`activate`, (де)сериализация) — выделяет буферы,
//!   пересоздаёт каналы, восстанавливает LUT из сохранённого состояния.

use nice_plug::prelude::*;
use nice_plug_egui::{EguiEditor, EguiEditorState, RepaintNotifier};
use rtrb::{Consumer, Producer};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

pub mod clock;
pub mod curve;
mod curve_store;
pub mod dsp;
mod gui;
pub mod rack;
pub mod scope;

use clock::{PhaseClock, SyncMode, RETRIGGER_DECLICK_MS};
use curve::{LfoTables, NUM_BANDS};
use curve_store::CurveStore;
use dsp::crush::{CrushParams, BITS_MAX, BITS_MIN, RATE_MIN_HZ};
use dsp::denormal::DenormalGuard;
use dsp::drive::{DriveAlgo, DriveParams, Oversampling, DRIVE_MAX_DB};
use dsp::envelope::{DetectorMode, EnvelopeFollower, TransientDetector};
use dsp::filtershaper::{FilterKind, FilterParams, FREQ_MAX_HZ, FREQ_MIN_HZ};
use dsp::pan::{PanMode, PanParams, HAAS_MAX_MS};
use dsp::shaper::{BandControl, SubBlockParams, SMOOTH_MAX_MS, SMOOTH_MIN_MS, SUB_BLOCK};
use dsp::timeshaper::{TimeParams, XFADE_MAX_MS, XFADE_MIN_MS};
use dsp::width::WidthParams;
use rack::{load_order, PieceParams, Rack};
use scope::{scope_channel, ScopePacket, TransportShared};
use std::sync::atomic::AtomicU32;

// ───────────────────────────── Параметры ─────────────────────────────

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LfoRate {
    #[name = "1/16"]
    Sixteenth,
    #[name = "1/8"]
    Eighth,
    #[name = "1/4"]
    Quarter,
    #[name = "1/2"]
    Half,
    #[name = "1 bar"]
    Bar,
    #[name = "2 bars"]
    TwoBars,
    #[name = "4 bars"]
    FourBars,
}

impl LfoRate {
    /// Длина цикла в тактах.
    pub fn bars(self) -> f64 {
        match self {
            LfoRate::Sixteenth => 1.0 / 16.0,
            LfoRate::Eighth => 1.0 / 8.0,
            LfoRate::Quarter => 1.0 / 4.0,
            LfoRate::Half => 1.0 / 2.0,
            LfoRate::Bar => 1.0,
            LfoRate::TwoBars => 2.0,
            LfoRate::FourBars => 4.0,
        }
    }
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandMode {
    #[name = "Full band"]
    Single,
    #[name = "3 bands"]
    Three,
}

#[derive(Params)]
pub struct BandParams {
    #[id = "depth"]
    pub depth: FloatParam,
    /// Dry/Wet полосы. Без встроенного сглаживателя: рампу (вместе с Bypass)
    /// делает `VolumeShaper`, чтобы не сглаживать дважды.
    #[id = "bmix"]
    pub mix: FloatParam,
    #[id = "byp"]
    pub bypass: BoolParam,
}

impl BandParams {
    fn new(index: usize) -> Self {
        let _ = index;
        Self {
            depth: FloatParam::new("Depth", 1.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_smoother(SmoothingStyle::Linear(30.0))
                .with_unit(" %")
                .with_value_to_string(v2s_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage()),
            mix: FloatParam::new("Band Mix", 1.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_unit(" %")
                .with_value_to_string(v2s_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage()),
            bypass: BoolParam::new("Bypass", false),
        }
    }
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterType {
    #[name = "Low-pass"]
    Lowpass,
    #[name = "High-pass"]
    Highpass,
    #[name = "Band-pass"]
    Bandpass,
    #[name = "Notch"]
    Notch,
}

impl From<FilterType> for FilterKind {
    fn from(t: FilterType) -> Self {
        match t {
            FilterType::Lowpass => FilterKind::Lowpass,
            FilterType::Highpass => FilterKind::Highpass,
            FilterType::Bandpass => FilterKind::Bandpass,
            FilterType::Notch => FilterKind::Notch,
        }
    }
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterSlope {
    #[name = "12 dB"]
    Db12,
    #[name = "24 dB"]
    Db24,
}

#[derive(Params)]
pub struct FilterShaperParams {
    #[id = "f_on"]
    pub enabled: BoolParam,
    #[id = "f_type"]
    pub kind: EnumParam<FilterType>,
    #[id = "f_slope"]
    pub slope: EnumParam<FilterSlope>,
    /// Частота среза при y = 0 кривой.
    #[id = "f_min"]
    pub f_min: FloatParam,
    /// Частота среза при y = 1 кривой.
    #[id = "f_max"]
    pub f_max: FloatParam,
    #[id = "f_reso"]
    pub resonance: FloatParam,
    /// Dry/Wet. Рампу (и для On/Off) делает сам модуль.
    #[id = "f_mix"]
    pub mix: FloatParam,
}

impl Default for FilterShaperParams {
    fn default() -> Self {
        let freq = |name: &str, default: f32| {
            FloatParam::new(
                name,
                default,
                FloatRange::Skewed {
                    min: FREQ_MIN_HZ,
                    max: FREQ_MAX_HZ,
                    factor: FloatRange::skew_factor(-2.0),
                },
            )
            .with_smoother(SmoothingStyle::Logarithmic(50.0))
            .with_value_to_string(v2s_hz_then_khz(0))
            .with_string_to_value(formatters::s2v_f32_hz_then_khz())
        };
        Self {
            enabled: BoolParam::new("Filter On", false),
            kind: EnumParam::new("Filter Type", FilterType::Lowpass),
            slope: EnumParam::new("Filter Slope", FilterSlope::Db24),
            f_min: freq("Filter Min", 200.0),
            f_max: freq("Filter Max", 12_000.0),
            resonance: FloatParam::new(
                "Filter Reso",
                0.2,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_smoother(SmoothingStyle::Linear(30.0))
            .with_unit(" %")
            .with_value_to_string(v2s_percentage(0))
            .with_string_to_value(formatters::s2v_f32_percentage()),
            mix: FloatParam::new("Filter Mix", 1.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_unit(" %")
                .with_value_to_string(v2s_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage()),
        }
    }
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveType {
    #[name = "Soft Clip"]
    Soft,
    #[name = "Hard Clip"]
    Hard,
    #[name = "Tube"]
    Tube,
    #[name = "Sine Fold"]
    Fold,
}

impl From<DriveType> for DriveAlgo {
    fn from(t: DriveType) -> Self {
        match t {
            DriveType::Soft => DriveAlgo::SoftClip,
            DriveType::Hard => DriveAlgo::HardClip,
            DriveType::Tube => DriveAlgo::Tube,
            DriveType::Fold => DriveAlgo::SineFold,
        }
    }
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OversamplingMode {
    #[name = "Off"]
    Off,
    #[name = "2x"]
    X2,
    #[name = "4x"]
    X4,
}

impl From<OversamplingMode> for Oversampling {
    fn from(m: OversamplingMode) -> Self {
        match m {
            OversamplingMode::Off => Oversampling::Off,
            OversamplingMode::X2 => Oversampling::X2,
            OversamplingMode::X4 => Oversampling::X4,
        }
    }
}

#[derive(Params)]
pub struct DriveShaperParams {
    #[id = "d_on"]
    pub enabled: BoolParam,
    #[id = "d_type"]
    pub kind: EnumParam<DriveType>,
    #[id = "d_os"]
    pub oversampling: EnumParam<OversamplingMode>,
    /// Drive при y = 0 кривой.
    #[id = "d_min"]
    pub drive_min: FloatParam,
    /// Drive при y = 1 кривой.
    #[id = "d_max"]
    pub drive_max: FloatParam,
    #[id = "d_mix"]
    pub mix: FloatParam,
}

impl Default for DriveShaperParams {
    fn default() -> Self {
        let db = |name: &str, default: f32| {
            FloatParam::new(
                name,
                default,
                FloatRange::Linear {
                    min: 0.0,
                    max: DRIVE_MAX_DB,
                },
            )
            .with_smoother(SmoothingStyle::Linear(40.0))
            .with_unit(" dB")
            .with_value_to_string(formatters::v2s_f32_rounded(1))
        };
        Self {
            enabled: BoolParam::new("Drive On", false),
            kind: EnumParam::new("Drive Type", DriveType::Soft),
            oversampling: EnumParam::new("Oversampling", OversamplingMode::X2),
            drive_min: db("Drive Min", 0.0),
            drive_max: db("Drive Max", 18.0),
            mix: FloatParam::new("Drive Mix", 1.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_unit(" %")
                .with_value_to_string(v2s_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage()),
        }
    }
}

#[derive(Params)]
pub struct CrushShaperParams {
    #[id = "c_on"]
    pub enabled: BoolParam,
    /// Разрядность при y = 1 кривой (дробная, без ступенек).
    #[id = "c_bits"]
    pub bits: FloatParam,
    /// Частота дискретизации при y = 1 кривой.
    #[id = "c_rate"]
    pub rate: FloatParam,
    /// Линейная интерполяция между ступеньками S&H.
    #[id = "c_lin"]
    pub smooth_steps: BoolParam,
    #[id = "c_mix"]
    pub mix: FloatParam,
}

impl Default for CrushShaperParams {
    fn default() -> Self {
        Self {
            enabled: BoolParam::new("Crush On", false),
            bits: FloatParam::new(
                "Crush Bits",
                8.0,
                FloatRange::Linear {
                    min: BITS_MIN,
                    max: BITS_MAX,
                },
            )
            .with_smoother(SmoothingStyle::Linear(40.0))
            .with_unit(" bit")
            .with_value_to_string(formatters::v2s_f32_rounded(1)),
            rate: FloatParam::new(
                "Crush Rate",
                8_000.0,
                FloatRange::Skewed {
                    min: RATE_MIN_HZ,
                    max: 48_000.0,
                    factor: FloatRange::skew_factor(-2.0),
                },
            )
            .with_smoother(SmoothingStyle::Logarithmic(40.0))
            .with_value_to_string(v2s_hz_then_khz(1))
            .with_string_to_value(formatters::s2v_f32_hz_then_khz()),
            smooth_steps: BoolParam::new("Crush Linear", false),
            mix: FloatParam::new("Crush Mix", 1.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_unit(" %")
                .with_value_to_string(v2s_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage()),
        }
    }
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LfoSync {
    #[name = "Host"]
    Host,
    #[name = "MIDI Trigger"]
    Midi,
    #[name = "Audio Trigger"]
    Audio,
}

impl From<LfoSync> for SyncMode {
    fn from(s: LfoSync) -> Self {
        match s {
            LfoSync::Host => SyncMode::Host,
            LfoSync::Midi => SyncMode::Midi,
            LfoSync::Audio => SyncMode::Audio,
        }
    }
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectorSource {
    #[name = "Sidechain"]
    Sidechain,
    #[name = "Main Input"]
    Main,
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectorModeParam {
    #[name = "Peak"]
    Peak,
    #[name = "RMS"]
    Rms,
}

/// Триггеры и Envelope Follower.
#[derive(Params)]
pub struct ModulationParams {
    #[id = "m_sync"]
    pub sync: EnumParam<LfoSync>,
    /// В режимах триггера: один цикл и стоп в конце кривой.
    #[id = "m_oneshot"]
    pub one_shot: BoolParam,
    #[id = "m_src"]
    pub source: EnumParam<DetectorSource>,
    #[id = "m_det"]
    pub detector: EnumParam<DetectorModeParam>,
    #[id = "m_att"]
    pub attack: FloatParam,
    #[id = "m_rel"]
    pub release: FloatParam,
    /// Чувствительность follower'а (усиление перед нормированием в 0..1).
    #[id = "m_gain"]
    pub env_gain: FloatParam,
    /// Порог транзиента: превышение быстрой огибающей над медленной.
    #[id = "m_thr"]
    pub threshold: FloatParam,
    /// Мёртвое время после срабатывания.
    #[id = "m_hold"]
    pub hold: FloatParam,
    /// Огибающая → глубина VolumeShaper (−1..1: инверсия при < 0).
    #[id = "m_e2d"]
    pub env_to_depth: FloatParam,
    /// Огибающая → скорость LFO (только MIDI/Audio Trigger), до ×4.
    #[id = "m_e2r"]
    pub env_to_rate: FloatParam,
}

impl Default for ModulationParams {
    fn default() -> Self {
        let ms = |name: &str, default: f32, min: f32, max: f32| {
            FloatParam::new(
                name,
                default,
                FloatRange::Skewed {
                    min,
                    max,
                    factor: FloatRange::skew_factor(-2.0),
                },
            )
            .with_unit(" ms")
            .with_value_to_string(formatters::v2s_f32_rounded(1))
        };
        let amount = |name: &str, min: f32| {
            FloatParam::new(name, 0.0, FloatRange::Linear { min, max: 1.0 })
                .with_smoother(SmoothingStyle::Linear(30.0))
                .with_unit(" %")
                .with_value_to_string(v2s_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage())
        };
        Self {
            sync: EnumParam::new("LFO Sync", LfoSync::Host),
            one_shot: BoolParam::new("One-shot", false),
            source: EnumParam::new("Detector Source", DetectorSource::Sidechain),
            detector: EnumParam::new("Detector Mode", DetectorModeParam::Peak),
            attack: ms("Env Attack", 5.0, 0.1, 200.0),
            release: ms("Env Release", 120.0, 5.0, 2000.0),
            env_gain: FloatParam::new(
                "Env Gain",
                0.0,
                FloatRange::Linear {
                    min: -24.0,
                    max: 24.0,
                },
            )
            .with_unit(" dB")
            .with_value_to_string(formatters::v2s_f32_rounded(1)),
            threshold: FloatParam::new(
                "Trig Threshold",
                6.0,
                FloatRange::Linear {
                    min: 1.0,
                    max: 24.0,
                },
            )
            .with_unit(" dB")
            .with_value_to_string(formatters::v2s_f32_rounded(1)),
            hold: ms("Trig Hold", 100.0, 10.0, 1000.0),
            env_to_depth: amount("Env → Depth", -1.0),
            env_to_rate: amount("Env → Rate", 0.0),
        }
    }
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanModeParam {
    #[name = "Equal Power"]
    EqualPower,
    #[name = "Haas"]
    Haas,
}

impl From<PanModeParam> for PanMode {
    fn from(m: PanModeParam) -> Self {
        match m {
            PanModeParam::EqualPower => PanMode::EqualPower,
            PanModeParam::Haas => PanMode::Haas,
        }
    }
}

#[derive(Params)]
pub struct PanShaperParams {
    #[id = "p_on"]
    pub enabled: BoolParam,
    #[id = "p_mode"]
    pub mode: EnumParam<PanModeParam>,
    /// Масштаб отклонения кривой от центра.
    #[id = "p_depth"]
    pub depth: FloatParam,
    /// Задержка Хааса при крайнем положении кривой.
    #[id = "p_haas"]
    pub haas_ms: FloatParam,
}

impl Default for PanShaperParams {
    fn default() -> Self {
        Self {
            enabled: BoolParam::new("Pan On", false),
            mode: EnumParam::new("Pan Mode", PanModeParam::EqualPower),
            depth: FloatParam::new("Pan Depth", 1.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_smoother(SmoothingStyle::Linear(30.0))
                .with_unit(" %")
                .with_value_to_string(v2s_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage()),
            haas_ms: FloatParam::new(
                "Haas Delay",
                10.0,
                FloatRange::Linear {
                    min: 0.0,
                    max: HAAS_MAX_MS,
                },
            )
            .with_smoother(SmoothingStyle::Linear(80.0))
            .with_unit(" ms")
            .with_value_to_string(formatters::v2s_f32_rounded(1)),
        }
    }
}

#[derive(Params)]
pub struct WidthShaperParams {
    #[id = "w_on"]
    pub enabled: BoolParam,
    /// Модулировать ширину Low-полосы (по умолчанию нет — бас не трогаем).
    #[id = "w_low"]
    pub mod_low: BoolParam,
    #[id = "w_mid"]
    pub mod_mid: BoolParam,
    #[id = "w_high"]
    pub mod_high: BoolParam,
    /// Low-полоса всегда в моно (в режиме 3 bands).
    #[id = "w_lomono"]
    pub low_mono: BoolParam,
}

impl Default for WidthShaperParams {
    fn default() -> Self {
        Self {
            enabled: BoolParam::new("Width On", false),
            mod_low: BoolParam::new("Width Low", false),
            mod_mid: BoolParam::new("Width Mid", true),
            mod_high: BoolParam::new("Width High", true),
            low_mono: BoolParam::new("Low Mono", true),
        }
    }
}

#[derive(Params)]
pub struct TimeShaperParams {
    #[id = "t_on"]
    pub enabled: BoolParam,
    /// Максимальная глубина «назад во времени» (для y = 0), в долях цикла LFO.
    #[id = "t_range"]
    pub range: FloatParam,
    /// Dry/Wet TimeShaper. Рампу (и для On/Off) делает сам модуль.
    #[id = "t_mix"]
    pub mix: FloatParam,
    /// Длительность кроссфейда головок при прыжке.
    #[id = "t_xfade"]
    pub xfade: FloatParam,
}

impl Default for TimeShaperParams {
    fn default() -> Self {
        Self {
            enabled: BoolParam::new("Time On", false),
            range: FloatParam::new("Time Range", 0.5, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_smoother(SmoothingStyle::Linear(80.0))
                .with_unit(" cycle")
                .with_value_to_string(formatters::v2s_f32_rounded(3)),
            mix: FloatParam::new("Time Mix", 1.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_unit(" %")
                .with_value_to_string(v2s_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage()),
            xfade: FloatParam::new(
                "Time X-Fade",
                3.0,
                FloatRange::Linear {
                    min: XFADE_MIN_MS,
                    max: XFADE_MAX_MS,
                },
            )
            .with_unit(" ms")
            .with_value_to_string(formatters::v2s_f32_rounded(1)),
        }
    }
}

/// Как `formatters::v2s_f32_percentage`, но без «-0»: у двуполярных
/// параметров малое отрицательное значение иначе показывается как «-0 %»,
/// а после разбора обратно — «0 %».
fn v2s_percentage(digits: usize) -> Arc<dyn Fn(f32) -> String + Send + Sync> {
    Arc::new(move |value| strip_negative_zero(format!("{:.digits$}", value * 100.0)))
}

/// «-0», «-0.0» → «0», «0.0».
fn strip_negative_zero(s: String) -> String {
    match s.strip_prefix('-') {
        Some(rest) if rest.parse::<f32>().is_ok_and(|v| v == 0.0) => rest.to_string(),
        _ => s,
    }
}

/// Как `formatters::v2s_f32_hz_then_khz`, но единица выбирается по уже
/// округлённому значению. Иначе 999.97 Гц при 0 знаках показывается как
/// «1000 Hz», а после разбора обратно — «1.0 kHz» (clap-validator
/// `param-conversions` требует стабильного кругового преобразования).
fn v2s_hz_then_khz(digits: usize) -> Arc<dyn Fn(f32) -> String + Send + Sync> {
    Arc::new(move |value| {
        let hz = format!("{value:.digits$}");
        if hz.parse::<f32>().is_ok_and(|v| v.abs() < 1000.0) {
            format!("{hz} Hz")
        } else {
            format!("{:.prec$} kHz", value / 1000.0, prec = digits.max(1))
        }
    })
}

#[derive(Params)]
pub struct WsParams {
    /// Масштаб окна, % (75/100/125/150).
    #[persist = "editor-zoom"]
    pub editor_zoom: Arc<AtomicU32>,

    /// Кривые LFO. Аудио-поток к этому RwLock НЕ обращается — только GUI,
    /// (де)сериализация и `activate()`.
    #[persist = "curves"]
    pub curves: CurveStore,

    /// Порядок модулей рэка, упакованный в u32 (см. `rack::pack_order`).
    /// GUI пишет, аудио-поток читает атомарно — без блокировок и аллокаций.
    #[persist = "rack-order"]
    pub rack_order: Arc<AtomicU32>,

    #[id = "rate"]
    pub rate: EnumParam<LfoRate>,
    #[id = "mode"]
    pub mode: EnumParam<BandMode>,
    #[id = "xlo"]
    pub xover_low: FloatParam,
    #[id = "xhi"]
    pub xover_high: FloatParam,
    /// Постоянная времени anti-click one-pole сглаживания огибающей.
    #[id = "smooth"]
    pub smooth: FloatParam,
    #[id = "mix"]
    pub mix: FloatParam,
    #[id = "out"]
    pub output_gain: FloatParam,

    #[nested(group = "Time")]
    pub time: TimeShaperParams,

    #[nested(group = "Filter")]
    pub filter: FilterShaperParams,

    #[nested(group = "Drive")]
    pub drive: DriveShaperParams,

    #[nested(group = "Crush")]
    pub crush: CrushShaperParams,

    #[nested(group = "Trigger")]
    pub modulation: ModulationParams,

    #[nested(group = "Pan")]
    pub pan: PanShaperParams,

    #[nested(group = "Width")]
    pub width: WidthShaperParams,

    #[nested(array, group = "Band")]
    pub bands: [BandParams; NUM_BANDS],
}

impl Default for WsParams {
    fn default() -> Self {
        Self {
            editor_zoom: Arc::new(AtomicU32::new(100)),
            curves: CurveStore::default(),
            rack_order: Arc::new(AtomicU32::new(0)),
            rate: EnumParam::new("Rate", LfoRate::Quarter),
            mode: EnumParam::new("Mode", BandMode::Three),
            xover_low: FloatParam::new(
                "Low X-Over",
                200.0,
                FloatRange::Skewed {
                    min: 30.0,
                    max: 1_000.0,
                    factor: FloatRange::skew_factor(-1.5),
                },
            )
            .with_smoother(SmoothingStyle::Logarithmic(40.0))
            .with_value_to_string(v2s_hz_then_khz(0))
            .with_string_to_value(formatters::s2v_f32_hz_then_khz()),
            xover_high: FloatParam::new(
                "High X-Over",
                2_500.0,
                FloatRange::Skewed {
                    min: 1_000.0,
                    max: 16_000.0,
                    factor: FloatRange::skew_factor(-1.5),
                },
            )
            .with_smoother(SmoothingStyle::Logarithmic(40.0))
            .with_value_to_string(v2s_hz_then_khz(1))
            .with_string_to_value(formatters::s2v_f32_hz_then_khz()),
            smooth: FloatParam::new(
                "Smooth",
                1.0,
                FloatRange::Skewed {
                    min: SMOOTH_MIN_MS,
                    max: SMOOTH_MAX_MS,
                    factor: FloatRange::skew_factor(-1.5),
                },
            )
            .with_smoother(SmoothingStyle::Linear(50.0))
            .with_unit(" ms")
            .with_value_to_string(formatters::v2s_f32_rounded(2)),
            mix: FloatParam::new("Mix", 1.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_smoother(SmoothingStyle::Linear(20.0))
                .with_unit(" %")
                .with_value_to_string(v2s_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage()),
            output_gain: FloatParam::new(
                "Output",
                util::db_to_gain(0.0),
                FloatRange::Skewed {
                    min: util::db_to_gain(-24.0),
                    max: util::db_to_gain(12.0),
                    factor: FloatRange::gain_skew_factor(-24.0, 12.0),
                },
            )
            .with_smoother(SmoothingStyle::Logarithmic(30.0))
            .with_unit(" dB")
            .with_value_to_string(formatters::v2s_f32_gain_to_db(1))
            .with_string_to_value(formatters::s2v_f32_gain_to_db()),
            time: TimeShaperParams::default(),
            filter: FilterShaperParams::default(),
            drive: DriveShaperParams::default(),
            crush: CrushShaperParams::default(),
            pan: PanShaperParams::default(),
            modulation: ModulationParams::default(),
            width: WidthShaperParams::default(),
            bands: std::array::from_fn(BandParams::new),
        }
    }
}

// ───────────────────────────── Плагин ─────────────────────────────

pub struct WaveSculpt {
    params: Arc<WsParams>,
    sample_rate: f32,
    /// Все модули + порядок + Global Mix/Output + осциллограф.
    rack: Rack,

    /// Аудио-сторона тройного буфера LUT: `read()` = атомарная подмена индекса.
    lut_out: triple_buffer::Output<LfoTables>,
    // Писательская сторона — в `params.curves` (GUI, загрузка состояния, activate()).
    scope_tx: Option<Producer<ScopePacket>>,
    scope_rx: Arc<Mutex<Option<Consumer<ScopePacket>>>>,
    transport_shared: Arc<TransportShared>,

    /// Фаза LFO: позиция хоста + свободная фаза для ретриггера.
    clock: PhaseClock,
    follower: EnvelopeFollower,
    detector: TransientDetector,

    mix_buf: [f32; SUB_BLOCK],
    out_buf: [f32; SUB_BLOCK],

    /// Окно редактора (размер, открыто ли) и будильник перерисовки.
    window: Arc<EguiEditorState>,
    repaint: RepaintNotifier,

    /// Тесты: сколько кусков обработано (проверка, что события не дробят
    /// обработку без нужды).
    #[cfg(test)]
    pieces: usize,
}

impl Default for WaveSculpt {
    fn default() -> Self {
        let params = Arc::new(WsParams::default());
        let lut_out = params.curves.connect();
        Self {
            params,
            sample_rate: 48_000.0,
            rack: Rack::placeholder(48_000.0),
            lut_out,
            scope_tx: None,
            scope_rx: Arc::new(Mutex::new(None)),
            transport_shared: Arc::new(TransportShared::default()),
            clock: PhaseClock::new(48_000.0),
            follower: EnvelopeFollower::new(5.0, 120.0, 48_000.0, DetectorMode::Peak),
            detector: TransientDetector::new(48_000.0),
            mix_buf: [1.0; SUB_BLOCK],
            out_buf: [1.0; SUB_BLOCK],
            window: gui::window_state(),
            repaint: RepaintNotifier::new(),
            #[cfg(test)]
            pieces: 0,
        }
    }
}

impl WaveSculpt {
    fn width_params(&self, phase_start: f32, phase_inc: f32, smooth_ms: f32) -> WidthParams {
        let w = &self.params.width;
        WidthParams {
            enabled: w.enabled.value(),
            phase_start,
            phase_inc,
            modulate: [w.mod_low.value(), w.mod_mid.value(), w.mod_high.value()],
            low_mono: w.low_mono.value(),
            smooth_ms,
        }
    }

    /// Текущие (несглаженные) значения параметров полос — для `activate()`.
    fn band_controls_now(&self) -> [BandControl; NUM_BANDS] {
        std::array::from_fn(|b| {
            let bp = &self.params.bands[b];
            BandControl {
                depth: bp.depth.value(),
                mix: bp.mix.value(),
                bypass: bp.bypass.value(),
            }
        })
    }
}

impl Plugin for WaveSculpt {
    const NAME: &'static str = "WaveSculpt";
    const VENDOR: &'static str = "glad2os";
    const URL: &'static str = "https://github.com/glad2os/wavesculpt";
    const EMAIL: &'static str = "";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    /// Первый (основной) вариант — стерео + стерео-сайдчейн; второй — без
    /// сайдчейна для хостов, которые его не поддерживают.
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[
        AudioIOLayout {
            main_input_channels: NonZeroU32::new(2),
            main_output_channels: NonZeroU32::new(2),
            aux_input_ports: &[new_nonzero_u32(2)],
            names: PortNames {
                layout: Some("Stereo + Sidechain"),
                main_input: Some("Input"),
                main_output: Some("Output"),
                aux_inputs: &["Sidechain"],
                aux_outputs: &[],
            },
            ..AudioIOLayout::const_default()
        },
        AudioIOLayout {
            main_input_channels: NonZeroU32::new(2),
            main_output_channels: NonZeroU32::new(2),
            ..AudioIOLayout::const_default()
        },
    ];

    /// NoteOn для MIDI-ретриггера.
    const MIDI_INPUT: MidiConfig = MidiConfig::Basic;

    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type Editor = EguiEditor<gui::Gui>;
    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Self::Editor> {
        gui::create(
            self.params.clone(),
            self.scope_rx.clone(),
            self.transport_shared.clone(),
            self.window.clone(),
            self.repaint.clone(),
        )
    }

    /// Все аллокации — здесь. Хост вызывает activate() и после загрузки
    /// состояния, поэтому тут же LUT пересобирается из сохранённых кривых.
    fn activate(
        &mut self,
        _layout: &AudioIOLayout,
        config: &BufferConfig,
        _context: &mut impl ActivateContext<Self>,
    ) -> bool {
        self.sample_rate = config.sample_rate;
        // Ring buffer TimeShaper (32 с, 2^n, выровнен под кэш-линию) и буфер
        // Хааса выделяются здесь, в Rack::new.
        let mut rack = Rack::new(config.sample_rate);
        rack.volume.snap_band_mix(&self.band_controls_now());
        if let Some(ts) = rack.time.as_mut() {
            ts.snap_mix(
                self.params.time.enabled.value(),
                self.params.time.mix.value(),
            );
        }
        rack.filter.snap_mix(
            self.params.filter.enabled.value(),
            self.params.filter.mix.value(),
        );
        rack.drive.snap_mix(
            self.params.drive.enabled.value(),
            self.params.drive.mix.value(),
        );
        rack.crush.snap_mix(
            self.params.crush.enabled.value(),
            self.params.crush.mix.value(),
        );
        if let Some(pan) = rack.pan.as_mut() {
            pan.snap(
                self.params.pan.enabled.value(),
                self.params.pan.mode.value().into(),
            );
        }
        rack.width.snap(&self.width_params(0.0, 0.0, 1.0));
        // Порядок из сохранённого состояния — сразу, без фейда.
        rack.set_order_immediate(load_order(&self.params.rack_order));
        self.rack = rack;
        self.clock = PhaseClock::new(config.sample_rate);
        self.follower = EnvelopeFollower::new(5.0, 120.0, config.sample_rate, DetectorMode::Peak);
        self.detector = TransientDetector::new(config.sample_rate);

        let (tx, rx) = scope_channel();
        self.scope_tx = Some(tx);
        if let Ok(mut slot) = self.scope_rx.lock() {
            *slot = Some(rx);
        }

        self.params.curves.republish();
        true
    }

    fn reset(&mut self) {
        self.rack.reset();
        self.follower.reset();
        self.detector.reset();
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        let _ftz = DenormalGuard::new();

        // ── Транспорт DAW ──
        let transport = context.transport();
        let tempo = transport.tempo.unwrap_or(120.0).clamp(10.0, 999.0);
        let num = transport.time_sig_numerator.unwrap_or(4).max(1) as f64;
        let den = transport.time_sig_denominator.unwrap_or(4).max(1) as f64;
        let beats_per_bar = num * 4.0 / den;
        let cycle_beats = (self.params.rate.value().bars() * beats_per_bar).max(1.0e-3);
        let beats_per_sample = tempo / 60.0 / self.sample_rate as f64;

        let playing = transport.playing;
        if playing {
            if let Some(pos) = transport.pos_beats() {
                self.clock.beat_pos = pos;
            }
        }
        self.rack
            .scope
            .set_cycle_length(cycle_beats / beats_per_sample);
        // Новый порядок от GUI: применится через короткий фейд на границе куска.
        self.rack.request_order(load_order(&self.params.rack_order));

        let three_band = self.params.mode.value() == BandMode::Three;
        let cycle_samples = cycle_beats / beats_per_sample;
        let phase_inc = (beats_per_sample / cycle_beats) as f32;
        let time_on = self.params.time.enabled.value();
        let time_mix = self.params.time.mix.value();
        let time_xfade = self.params.time.xfade.value();
        let fp = &self.params.filter;
        let filter_on = fp.enabled.value();
        let filter_kind = FilterKind::from(fp.kind.value());
        let filter_24 = fp.slope.value() == FilterSlope::Db24;
        let filter_mix = fp.mix.value();
        let dp = &self.params.drive;
        let (drive_on, drive_algo, drive_os, drive_mix) = (
            dp.enabled.value(),
            DriveAlgo::from(dp.kind.value()),
            Oversampling::from(dp.oversampling.value()),
            dp.mix.value(),
        );
        let cp = &self.params.crush;
        let (crush_on, crush_lin, crush_mix) =
            (cp.enabled.value(), cp.smooth_steps.value(), cp.mix.value());
        let pp = &self.params.pan;
        let (pan_on, pan_mode) = (pp.enabled.value(), PanMode::from(pp.mode.value()));
        let mut width_params = self.width_params(0.0, phase_inc, 1.0);

        // ── Триггеры и Envelope Follower ──
        let mp = &self.params.modulation;
        let sync = SyncMode::from(mp.sync.value());
        let one_shot = mp.one_shot.value() && sync != SyncMode::Host;
        let use_sidechain = mp.source.value() == DetectorSource::Sidechain;
        let det_mode = match mp.detector.value() {
            DetectorModeParam::Peak => DetectorMode::Peak,
            DetectorModeParam::Rms => DetectorMode::Rms,
        };
        let env_gain = util::db_to_gain(mp.env_gain.value());
        self.follower.configure(
            mp.attack.value(),
            mp.release.value(),
            self.sample_rate,
            det_mode,
        );
        self.detector
            .configure(mp.threshold.value(), mp.hold.value());
        let mut triggers = 0u32;

        // Сайдчейн: первый aux-вход, если он есть и стерео; иначе — основной вход.
        let sidechain: Option<(&[f32], &[f32])> = if use_sidechain {
            aux.inputs
                .first()
                .and_then(|b| match b.as_slice_immutable() {
                    [l, r, ..] => Some((&l[..], &r[..])),
                    _ => None,
                })
        } else {
            None
        };

        // MIDI: события отсортированы по времени; держим «следующее».
        let mut next_event = context.next_event();

        // Самая свежая опубликованная GUI таблица LUT (wait-free).
        let tables = self.lut_out.read();

        let channels = buffer.as_slice();
        let [left, right, ..] = channels else {
            return ProcessStatus::Normal;
        };
        let total = left.len().min(right.len());

        // ── Куски: ≤ SUB_BLOCK и разрезанные на сэмплах ретриггера ──
        let mut start = 0;
        let mut det_pos = 0usize;
        let mut pending_audio: Option<usize> = None;
        while start < total {
            // 1. MIDI NoteOn с timing ≤ start: сэмпл-точный ретриггер.
            //    Остальные события (и любые ноты вне режима MIDI) ничего не
            //    меняют, поэтому вычитываются сразу и кусок не режут: иначе
            //    плотный поток нот дробил бы обработку на куски по 1 сэмплу.
            while let Some(ev) = next_event {
                let retrigger = sync == SyncMode::Midi && matches!(ev, NoteEvent::NoteOn { .. });
                if retrigger && ev.timing() as usize > start {
                    break;
                }
                if retrigger {
                    self.clock.retrigger();
                    triggers += 1;
                }
                next_event = context.next_event();
            }

            // 2. Аудио-триггер, найденный ранее, приходится ровно на start.
            if pending_audio == Some(start) {
                self.clock.retrigger();
                triggers += 1;
                pending_audio = None;
            }
            // 3. Сканируем вперёд до следующей атаки (исходный, ещё не
            //    обработанный сигнал — куски после start не тронуты).
            if sync == SyncMode::Audio && pending_audio.is_none() && det_pos < total {
                let found = match sidechain {
                    Some((sl, sr)) => match (sl.get(det_pos..total), sr.get(det_pos..total)) {
                        (Some(a), Some(b)) => self.detector.scan(a, b),
                        _ => None,
                    },
                    None => match (left.get(det_pos..total), right.get(det_pos..total)) {
                        (Some(a), Some(b)) => self.detector.scan(a, b),
                        _ => None,
                    },
                };
                match found {
                    Some(i) => {
                        pending_audio = Some(det_pos + i);
                        det_pos += i + 1;
                    }
                    None => det_pos = total,
                }
                if pending_audio == Some(start) {
                    self.clock.retrigger();
                    triggers += 1;
                    pending_audio = None;
                }
            }

            // 4. Огибающая → скорость (только режимы триггера) и фаза куска.
            let env_level = (self.follower.value() * env_gain).clamp(0.0, 1.0);
            let rate_mult = if sync == SyncMode::Host {
                1.0
            } else {
                (mp_env_rate(&self.params.modulation) * env_level * 2.0).exp2() as f64
            };
            let piece = self
                .clock
                .piece(sync, cycle_beats, phase_inc as f64, rate_mult, one_shot);

            // 5. Длина куска: до суб-блока, конца one-shot, следующего
            //    ретриггера (в `next_event` остаются только NoteOn режима MIDI).
            let mut len = (total - start).min(SUB_BLOCK).min(piece.max_len);
            if let Some(ev) = &next_event {
                let t = ev.timing() as usize;
                if t > start {
                    len = len.min(t - start);
                }
            }
            if let Some(a) = pending_audio {
                if a > start {
                    len = len.min(a - start);
                }
            }
            let len = len.max(1);
            let end = start + len;
            #[cfg(test)]
            {
                self.pieces += 1;
            }

            // 6. Envelope Follower по исходному сигналу куска.
            match sidechain {
                Some((sl, sr)) => {
                    if let (Some(a), Some(b)) = (sl.get(start..end), sr.get(start..end)) {
                        self.follower.process(a, b);
                    }
                }
                None => {
                    if let (Some(a), Some(b)) = (left.get(start..end), right.get(start..end)) {
                        self.follower.process(a, b);
                    }
                }
            }

            let (Some(l), Some(r)) = (left.get_mut(start..end), right.get_mut(start..end)) else {
                break;
            };

            // Параметры: один шаг сглаживателя на весь суб-блок для дорогих
            // (частоты фильтров → tan()), по-сэмпловые блоки для дешёвых.
            let f_lo = self.params.xover_low.smoothed.next_step(len as u32);
            let f_hi = self.params.xover_high.smoothed.next_step(len as u32);
            if three_band {
                self.rack.volume.set_crossover(f_lo, f_hi);
            }
            // Огибающая → глубина: amt > 0 — шейпинг тем сильнее, чем громче
            // сайдчейн; amt < 0 — наоборот.
            let e2d = self
                .params
                .modulation
                .env_to_depth
                .smoothed
                .next_step(len as u32);
            let depth_mult = if e2d >= 0.0 {
                1.0 + e2d * (env_level - 1.0)
            } else {
                1.0 + e2d * env_level
            };
            let bands: [BandControl; NUM_BANDS] = std::array::from_fn(|b| {
                let bp = &self.params.bands[b];
                BandControl {
                    depth: bp.depth.smoothed.next_step(len as u32) * depth_mult,
                    mix: bp.mix.value(),
                    bypass: bp.bypass.value(),
                }
            });
            let smooth_ms = self.params.smooth.smoothed.next_step(len as u32);
            // Микро-кроссфейд ретриггера: скачок кривой после сброса фазы
            // сглаживается не короче RETRIGGER_DECLICK_MS.
            let smooth_ms = if piece.declick {
                smooth_ms.max(RETRIGGER_DECLICK_MS)
            } else {
                smooth_ms
            };
            self.params.mix.smoothed.next_block(&mut self.mix_buf, len);
            self.params
                .output_gain
                .smoothed
                .next_block(&mut self.out_buf, len);

            let phase_start = piece.phase_start;
            let phase_inc = piece.phase_inc;
            let time_range = self.params.time.range.smoothed.next_step(len as u32);

            // Параметры всех модулей рэка на этот кусок (порядок — внутри Rack).
            let dp = &self.params.drive;
            let cp = &self.params.crush;
            let fp = &self.params.filter;
            let pp = &self.params.pan;
            width_params.phase_start = phase_start;
            width_params.phase_inc = phase_inc;
            width_params.smooth_ms = smooth_ms;
            let piece_params = PieceParams {
                time: TimeParams {
                    enabled: time_on,
                    phase_start,
                    phase_inc,
                    range_samples: time_range as f64 * cycle_samples,
                    mix: time_mix,
                    xfade_ms: time_xfade,
                },
                drive: DriveParams {
                    enabled: drive_on,
                    algo: drive_algo,
                    oversampling: drive_os,
                    phase_start,
                    phase_inc,
                    drive_min_db: dp.drive_min.smoothed.next_step(len as u32),
                    drive_max_db: dp.drive_max.smoothed.next_step(len as u32),
                    mix: drive_mix,
                    smooth_ms,
                },
                crush: CrushParams {
                    enabled: crush_on,
                    phase_start,
                    phase_inc,
                    bits: cp.bits.smoothed.next_step(len as u32),
                    rate_hz: cp.rate.smoothed.next_step(len as u32),
                    smooth_steps: crush_lin,
                    mix: crush_mix,
                    smooth_ms,
                },
                filter: FilterParams {
                    enabled: filter_on,
                    kind: filter_kind,
                    slope24: filter_24,
                    phase_start,
                    phase_inc,
                    f_min: fp.f_min.smoothed.next_step(len as u32),
                    f_max: fp.f_max.smoothed.next_step(len as u32),
                    resonance: fp.resonance.smoothed.next_step(len as u32),
                    mix: filter_mix,
                    smooth_ms,
                },
                pan: PanParams {
                    enabled: pan_on,
                    mode: pan_mode,
                    phase_start,
                    phase_inc,
                    depth: pp.depth.smoothed.next_step(len as u32),
                    haas_ms: pp.haas_ms.smoothed.next_step(len as u32),
                    smooth_ms,
                },
                width: width_params,
                volume: SubBlockParams {
                    phase_start,
                    phase_inc,
                    three_band,
                    smooth_ms,
                    bands,
                },
                mix: &self.mix_buf,
                out_gain: &self.out_buf,
            };
            self.rack
                .process_piece(l, r, &piece_params, tables, self.scope_tx.as_mut());

            self.clock.advance(len, beats_per_sample, &piece, one_shot);
            start = end;
        }
        // События за концом буфера (не должны приходить, но не теряем их).
        while let Some(ev) = next_event {
            if matches!(ev, NoteEvent::NoteOn { .. }) && sync == SyncMode::Midi {
                self.clock.retrigger();
                triggers += 1;
            }
            next_event = context.next_event();
        }

        // ── Состояние для GUI (атомики, Relaxed достаточно) ──
        let ts = &self.transport_shared;
        ts.phase.store(self.clock.display_phase(sync, cycle_beats));
        ts.tempo.store(tempo as f32);
        ts.playing
            .store(playing, std::sync::atomic::Ordering::Relaxed);
        ts.envelope
            .store((self.follower.value() * env_gain).clamp(0.0, 1.0));
        if triggers > 0 {
            ts.triggers
                .fetch_add(triggers, std::sync::atomic::Ordering::Relaxed);
        }

        ProcessStatus::Normal
    }
}

#[inline]
fn mp_env_rate(m: &ModulationParams) -> f32 {
    m.env_to_rate.value()
}

impl ClapPlugin for WaveSculpt {
    const CLAP_ID: &'static str = "com.wavesculpt-audio.wavesculpt";
    const CLAP_DESCRIPTION: Option<&'static str> = Some("Multiband tempo-synced LFO volume shaper");
    const CLAP_MANUAL_URL: Option<&'static str> = Some(Self::URL);
    const CLAP_SUPPORT_URL: Option<&'static str> =
        Some("https://github.com/glad2os/wavesculpt/issues");
    const CLAP_FEATURES: &'static [ClapFeature] = &[
        ClapFeature::AudioEffect,
        ClapFeature::Stereo,
        ClapFeature::Utility,
    ];
}

impl Vst3Plugin for WaveSculpt {
    const VST3_CLASS_ID: [u8; 16] = *b"WaveSculptLfoFx1";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] =
        &[Vst3SubCategory::Fx, Vst3SubCategory::Dynamics];
}

nice_export_clap!(WaveSculpt);
nice_export_vst3!(WaveSculpt);

#[cfg(test)]
mod tests {
    use super::*;

    /// То же, что `param-conversions` в clap-validator: для каждого
    /// параметра значение → строка → значение → строка даёт ту же строку.
    #[test]
    fn param_string_conversions_roundtrip() {
        let params = WsParams::default();
        let mut checked = 0;
        for (id, ptr, _) in params.param_map() {
            let steps = unsafe { ptr.step_count() };
            let points: Vec<f32> = match steps {
                Some(n) => (0..=n).map(|k| k as f32 / n.max(1) as f32).collect(),
                None => (0..=2000).map(|k| k as f32 / 2000.0).collect(),
            };
            for v in points {
                let s1 = unsafe { ptr.normalized_value_to_string(v, true) };
                let Some(v2) = (unsafe { ptr.string_to_normalized_value(&s1) }) else {
                    panic!("{id}: строку '{s1}' (из {v}) не удалось разобрать");
                };
                let s2 = unsafe { ptr.normalized_value_to_string(v2, true) };
                assert_eq!(s1, s2, "{id}: {v} -> '{s1}' -> {v2} -> '{s2}'");
                checked += 1;
            }
        }
        assert!(checked > 1000);
    }

    #[test]
    fn hz_formatter_picks_unit_after_rounding() {
        let f = v2s_hz_then_khz(0);
        assert_eq!(f(999.4), "999 Hz");
        assert_eq!(f(999.97), "1.0 kHz");
        assert_eq!(f(12_345.0), "12.3 kHz");
        let f1 = v2s_hz_then_khz(1);
        assert_eq!(f1(999.96), "1.0 kHz");
        assert_eq!(f1(440.04), "440.0 Hz");
    }

    /// Минимальный хост: транспорт, очередь нот, без фоновых задач.
    struct TestHost {
        transport: Transport,
        events: std::collections::VecDeque<PluginNoteEvent<WaveSculpt>>,
    }

    impl ProcessContext<WaveSculpt> for TestHost {
        fn plugin_api(&self) -> PluginApi {
            PluginApi::Clap
        }
        fn execute_background(&self, _task: ()) {}
        fn execute_gui(&self, _task: ()) {}
        fn transport(&self) -> &Transport {
            &self.transport
        }
        fn next_event(&mut self) -> Option<PluginNoteEvent<WaveSculpt>> {
            self.events.pop_front()
        }
        fn try_send_event(
            &mut self,
            event: PluginNoteEvent<WaveSculpt>,
        ) -> Result<
            (),
            (
                PluginNoteEvent<WaveSculpt>,
                nice_plug::context::process::SendEventError,
            ),
        > {
            let _ = event;
            Ok(())
        }
        fn set_latency_samples(&self, _samples: u32) {}
        fn request_restart(&self) {}
        fn set_current_voice_capacity(&self, _capacity: u32) {}
    }

    impl ActivateContext<WaveSculpt> for TestHost {
        fn plugin_api(&self) -> PluginApi {
            PluginApi::Clap
        }
        fn execute(&self, _task: ()) {}
        fn set_latency_samples(&self, _samples: u32) {}
        fn set_current_voice_capacity(&self, _capacity: u32) {}
    }

    fn set_param<P: Param>(param: &P, normalized: f32) {
        unsafe {
            let ptr = param.as_ptr();
            ptr._internal_set_normalized_value(normalized);
            ptr._internal_update_smoother(48_000.0, true);
        }
    }

    /// Прогоняет плагин через настоящий `process()`: `blocks` блоков по
    /// `block` сэмплов синуса; `notes` — ставить ли NoteOn на каждый сэмпл.
    fn run_plugin(
        configure: impl Fn(&WsParams),
        blocks: usize,
        block: usize,
        notes: bool,
    ) -> (Vec<f32>, usize) {
        let mut plugin = WaveSculpt::default();
        configure(&plugin.params);
        let mut transport = Transport::new(48_000.0);
        transport.playing = true;
        transport.tempo = Some(120.0);
        let mut host = TestHost {
            transport,
            events: Default::default(),
        };
        let config = BufferConfig {
            sample_rate: 48_000.0,
            min_buffer_size: None,
            max_buffer_size: block as u32,
            process_mode: ProcessMode::Realtime,
        };
        assert!(plugin.activate(&WaveSculpt::AUDIO_IO_LAYOUTS[0], &config, &mut host));
        let mut out = Vec::with_capacity(blocks * block);
        let mut sc_l = vec![0.0f32; block];
        let mut sc_r = vec![0.0f32; block];
        for b in 0..blocks {
            let start = b * block;
            host.transport.pos_samples = Some(start as i64);
            host.transport.pos_beats = Some(start as f64 / 24_000.0);
            if notes {
                host.events = (0..block as u32)
                    .map(|timing| NoteEvent::NoteOn {
                        timing,
                        voice_id: nice_plug::midi::VoiceID::Wildcard,
                        channel: nice_plug::midi::Channel::Number(0),
                        key: nice_plug::midi::Key::Number(60),
                        velocity: 1.0,
                    })
                    .collect();
            }
            let mut l: Vec<f32> = (0..block)
                .map(|i| 0.5 * ((start + i) as f32 * 0.031).sin())
                .collect();
            let mut r = l.clone();
            let mut buffer = Buffer::default();
            unsafe {
                buffer.set_slices(block, |s| {
                    s.clear();
                    s.push(&mut l);
                    s.push(&mut r);
                });
            }
            let mut sc = Buffer::default();
            unsafe {
                sc.set_slices(block, |s| {
                    s.clear();
                    s.push(&mut sc_l);
                    s.push(&mut sc_r);
                });
            }
            let mut inputs = [sc];
            let mut aux = AuxiliaryBuffers {
                inputs: &mut inputs,
                outputs: &mut [],
            };
            plugin.process(&mut buffer, &mut aux, &mut host);
            drop(buffer);
            out.extend_from_slice(&l);
        }
        (out, plugin.pieces)
    }

    /// В режиме Host ноты не перезапускают LFO, а значит не должны и дробить
    /// обработку: блок с NoteOn на каждом сэмпле обрабатывается теми же
    /// кусками и звучит так же, как без нот.
    #[test]
    fn notes_do_not_split_processing_outside_midi_sync() {
        let configure = |p: &WsParams| {
            set_param(&p.filter.enabled, 1.0);
            set_param(&p.drive.enabled, 1.0);
        };
        let (plain, plain_pieces) = run_plugin(configure, 40, 512, false);
        let (with_notes, note_pieces) = run_plugin(configure, 40, 512, true);
        assert_eq!(plain_pieces, 40 * 512 / SUB_BLOCK);
        assert_eq!(note_pieces, plain_pieces);
        let max_diff = plain
            .iter()
            .zip(&with_notes)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_diff < 1e-6, "max difference {max_diff}");
    }

    /// В режиме MIDI каждая нота по-прежнему режет кусок на своём сэмпле.
    #[test]
    fn midi_sync_still_splits_on_every_note() {
        let configure = |p: &WsParams| set_param(&p.modulation.sync, 0.5);
        let (_, pieces) = run_plugin(configure, 4, 512, true);
        assert_eq!(pieces, 4 * 512);
    }
}
