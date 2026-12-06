//! Output stream lifecycle: negotiate a format, open, and run a prepared
//! real-time render source. Sample-type conversion happens at the edge.

use crate::buffer::{BufferPlan, BufferRange, BufferReport, plan_buffer};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use rawdawg_rt::shared::{AtomicF32, AtomicF64, Counter};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Per-callback information passed to the render source.
#[derive(Clone, Copy, Debug)]
pub struct CallbackInfo {
    pub sample_rate: u32,
    /// Monotonic count of frames rendered before this call.
    pub stream_frame: u64,
    /// Output latency reported by the backend, if known (seconds).
    pub output_latency_s: Option<f64>,
}

/// Prepared real-time renderer. All methods are called on the audio thread and
/// must obey the RT rules.
pub trait RenderSource: Send + 'static {
    /// Fill `left`/`right` (equal length, already zeroed) for one chunk.
    fn render(&mut self, left: &mut [f32], right: &mut [f32], info: &CallbackInfo);
}

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct StreamConfigRequest {
    /// Device id from [`crate::DeviceInfo::id`], or `None` for the default output.
    pub device_id: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub buffer_frames: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    #[error("no audio output device is available")]
    NoDevice,
    #[error("audio device {0} was not found")]
    DeviceNotFound(String),
    #[error("this build of rawDAWg has no {0} support (device {1})")]
    BackendUnavailable(String, String),
    #[error("device does not support the requested configuration ({0}); nearest supported: {1}")]
    UnsupportedConfig(String, String),
    #[error("could not open the audio stream: {0}")]
    Build(String),
    #[error("could not start the audio stream: {0}")]
    Play(String),
    #[error("the audio stream was lost: {0}")]
    Lost(String),
}

/// Shared status, updated by the audio thread with atomics only.
///
/// Buffer duration, callback execution time and output latency are three different things and
/// are kept apart: the *callback size* (frames per call, as observed), the *callback time* (how
/// long rendering one call took) with the *load* it is of that call's own deadline, and the
/// *output latency* the backend reports for the path from the callback to the converter.
#[derive(Debug, Default)]
pub struct StreamStatus {
    pub callbacks: Counter,
    pub frames: AtomicU64,
    /// Under- and overruns the backend reported (ASIO overload, ALSA/PipeWire xrun). Zero on
    /// a backend that reports none (WASAPI output) is not proof that none happened.
    pub xruns: Counter,
    /// Callbacks that started far later than the audio already delivered could bridge: a timing
    /// heuristic (see [`CallbackMeter`]), kept apart from the reported [`Self::xruns`].
    pub late_callbacks: Counter,
    pub oversized_callbacks: Counter,
    /// Observed frames per callback: the last one, and the smallest and largest so far
    /// (`min` is 0 until the first callback).
    pub last_callback_frames: AtomicU64,
    pub min_callback_frames: AtomicU64,
    pub max_callback_frames: AtomicU64,
    /// Time spent inside the callback: the last one and the longest so far.
    pub last_callback_ns: AtomicU64,
    pub max_callback_ns: AtomicU64,
    /// Callback time as a fraction of that callback's own deadline (its frames at the sample
    /// rate): the last one and the highest so far. 1.0 is the whole deadline.
    pub last_load: AtomicF32,
    pub max_load: AtomicF32,
    /// Output latency as the backend reports it; meaningful only once
    /// [`Self::output_latency_reported`] is set (see [`Self::output_latency_ms`]).
    pub output_latency_s: AtomicF64,
    pub output_latency_reported: AtomicBool,
    /// The system refused real-time scheduling for the audio thread (audio still plays).
    pub realtime_denied: AtomicBool,
    /// The system moved a default-device stream to another device (the stream kept running).
    pub device_changes: Counter,
    /// The backend ended the stream because its device changed under it (CPAL's
    /// `StreamInvalidated`; WASAPI reports it when Windows' default output changes for a
    /// default-device stream, which it never moves). Set with `failed`.
    pub invalidated: AtomicBool,
    /// The backend ended the stream because its device is gone (CPAL's `DeviceNotAvailable`;
    /// WASAPI reports it for a default-device stream when the system has no default output
    /// left). Set with `failed`.
    pub device_gone: AtomicBool,
    pub failed: AtomicBool,
    pub errors: Counter,
    pub error: Mutex<Option<String>>,
}

impl StreamStatus {
    pub fn error_message(&self) -> Option<String> {
        self.error.lock().ok().and_then(|g| g.clone())
    }

    /// Output latency in milliseconds as the backend reports it, or `None` when it reports
    /// none (a backend without the information gives zero, which is not a latency).
    pub fn output_latency_ms(&self) -> Option<f64> {
        self.output_latency_reported.load(Ordering::Relaxed).then(|| self.output_latency_s.load() * 1000.0)
    }

    /// Observed callback sizes `(smallest, largest)`, once a callback ran.
    pub fn callback_frames_range(&self) -> Option<(u64, u64)> {
        let (min, max) = (self.min_callback_frames.load(Ordering::Relaxed), self.max_callback_frames.load(Ordering::Relaxed));
        (min > 0).then_some((min, max.max(min)))
    }

    /// Forget the peaks (longest callback, highest load, callback size range) so the next
    /// values describe the present. UI thread; the audio thread simply records again.
    pub fn reset_peaks(&self) {
        self.max_callback_ns.store(0, Ordering::Relaxed);
        self.max_load.store(0.0);
        self.min_callback_frames.store(0, Ordering::Relaxed);
        self.max_callback_frames.store(0, Ordering::Relaxed);
    }
}

/// How a stream error reported by the backend is treated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    /// A glitch was reported; the stream keeps running.
    Xrun,
    /// Something worth showing; the stream keeps running.
    Notice,
    /// The stream is gone and must be reopened.
    Fatal,
}

/// CPAL reports glitches and notices through the same callback as a lost stream. Only the
/// kinds that end the stream may stop audio.
pub fn classify_error(kind: cpal::ErrorKind) -> ErrorClass {
    match kind {
        cpal::ErrorKind::Xrun => ErrorClass::Xrun,
        cpal::ErrorKind::RealtimeDenied | cpal::ErrorKind::DeviceChanged => ErrorClass::Notice,
        _ => ErrorClass::Fatal,
    }
}

/// Record a backend error on the status. Glitches and notices touch atomics only (some
/// backends report them from the audio thread); a fatal error is logged and its message kept.
pub fn record_stream_error(status: &StreamStatus, e: &cpal::Error) {
    match classify_error(e.kind()) {
        ErrorClass::Xrun => status.xruns.incr(),
        ErrorClass::Notice => match e.kind() {
            cpal::ErrorKind::RealtimeDenied => status.realtime_denied.store(true, Ordering::Relaxed),
            _ => status.device_changes.incr(),
        },
        ErrorClass::Fatal => {
            // Backends can report the same failure on every period: count, log the
            // first occurrence and then every 1000th, never flood.
            let n = status.errors.get();
            status.errors.incr();
            if n == 0 || n.is_multiple_of(1000) {
                log::error!("audio stream error (#{n}): {e}");
            }
            match e.kind() {
                cpal::ErrorKind::StreamInvalidated => status.invalidated.store(true, Ordering::SeqCst),
                cpal::ErrorKind::DeviceNotAvailable => status.device_gone.store(true, Ordering::SeqCst),
                _ => {}
            }
            status.failed.store(true, Ordering::SeqCst);
            if n == 0
                && let Ok(mut g) = status.error.lock()
            {
                *g = Some(e.to_string());
            }
        }
    }
}

/// A gap this many times longer than the audio delivered is a late callback…
const LATE_FACTOR: f64 = 2.5;
/// …with this much allowed on top (scheduling noise on very small buffers).
const LATE_SLACK_NS: f64 = 2_000_000.0;
/// Callbacks whose sizes say how much audio the device had to bridge a gap with.
const RECENT_CALLBACKS: usize = 8;

/// Per-callback accounting (audio thread; atomics and arithmetic only).
///
/// **Late callbacks.** A callback is late when it starts more than [`LATE_FACTOR`] buffer
/// durations (plus 2 ms) after the previous one. The buffer duration is the *largest of the
/// last eight callbacks*: the audio the device was given to play across the gap. The size of
/// the callback that just arrived says nothing about the gap before it, and comparing against
/// it (as rawDAWg once did) counted a late callback every time a small callback followed a
/// large one. This remains a heuristic: a backend with a deep buffer can survive a longer gap,
/// and a real underrun inside the device is only known to the backend
/// ([`StreamStatus::xruns`]).
///
/// **Load.** Each callback's time is compared with its own deadline (its frames at the sample
/// rate), so a varying callback size does not distort the percentage.
pub struct CallbackMeter {
    status: Arc<StreamStatus>,
    sample_rate: u32,
    last_start_ns: Option<u64>,
    recent_frames: [u32; RECENT_CALLBACKS],
    next: usize,
}

impl CallbackMeter {
    pub fn new(status: Arc<StreamStatus>, sample_rate: u32) -> Self {
        Self { status, sample_rate, last_start_ns: None, recent_frames: [0; RECENT_CALLBACKS], next: 0 }
    }

    /// A callback of `frames` starts at `now_ns` (any monotonic clock).
    pub fn begin(&mut self, now_ns: u64, frames: usize) {
        if let Some(prev) = self.last_start_ns {
            let cover = self.recent_frames.iter().copied().max().unwrap_or(0);
            if cover > 0 && self.sample_rate > 0 {
                let allowed_ns = f64::from(cover) / f64::from(self.sample_rate) * 1e9 * LATE_FACTOR + LATE_SLACK_NS;
                if now_ns.saturating_sub(prev) as f64 > allowed_ns {
                    self.status.late_callbacks.incr();
                }
            }
        }
        self.last_start_ns = Some(now_ns);
        if frames > 0 {
            self.recent_frames[self.next] = u32::try_from(frames).unwrap_or(u32::MAX);
            self.next = (self.next + 1) % RECENT_CALLBACKS;
        }
    }

    /// The callback of `frames` took `elapsed_ns`.
    pub fn end(&mut self, elapsed_ns: u64, frames: usize) {
        let st = &self.status;
        st.callbacks.incr();
        st.frames.fetch_add(frames as u64, Ordering::Relaxed);
        st.last_callback_ns.store(elapsed_ns, Ordering::Relaxed);
        st.max_callback_ns.fetch_max(elapsed_ns, Ordering::Relaxed);
        if frames == 0 {
            return;
        }
        let f = frames as u64;
        st.last_callback_frames.store(f, Ordering::Relaxed);
        // single writer: a plain read-compare-store is exact
        let min = st.min_callback_frames.load(Ordering::Relaxed);
        if min == 0 || f < min {
            st.min_callback_frames.store(f, Ordering::Relaxed);
        }
        st.max_callback_frames.fetch_max(f, Ordering::Relaxed);
        if self.sample_rate > 0 {
            let deadline_ns = frames as f64 / f64::from(self.sample_rate) * 1e9;
            let load = (elapsed_ns as f64 / deadline_ns) as f32;
            st.last_load.store(load);
            st.max_load.fetch_max(load);
        }
    }
}

/// Negotiated, actually-opened configuration (requested vs actual is shown in the UI).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActualConfig {
    pub device_id: String,
    pub device_name: String,
    pub backend: crate::AudioBackend,
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub sample_format: String,
    /// Requested, asked-for and negotiated buffer sizes (the observed size is in the status).
    pub buffer: BufferReport,
    /// Opened as "System default" (no device chosen): the device is whatever the system's
    /// default output is (`device_id` names the one it was when asked), and anything that
    /// reopens it opens the system default again, which on WASAPI follows Windows' default.
    #[serde(default)]
    pub system_default: bool,
}

pub struct OutputStream {
    /// `None` for a stream without a device ([`OutputStream::without_device`]).
    _stream: Option<cpal::Stream>,
    pub status: Arc<StreamStatus>,
    pub config: ActualConfig,
}

/// Maximum frames prepared per chunk; larger callbacks are split.
pub const MAX_CHUNK_FRAMES: usize = 8192;

struct Converter<S: RenderSource> {
    source: S,
    left: Vec<f32>,
    right: Vec<f32>,
    channels: usize,
    sample_rate: u32,
    status: Arc<StreamStatus>,
    meter: CallbackMeter,
    epoch: Instant,
    stream_frame: u64,
}

impl<S: RenderSource> Converter<S> {
    fn fill<T: SizedSample + FromSample<f32>>(&mut self, data: &mut [T], info: &cpal::OutputCallbackInfo) {
        let start = Instant::now();
        let total_frames = data.len() / self.channels.max(1);
        self.meter.begin(start.duration_since(self.epoch).as_nanos() as u64, total_frames);
        // a backend that knows no latency reports the playback time as the callback time:
        // that zero is "not reported", never a latency of 0 ms
        let latency = {
            let ts = info.timestamp();
            ts.playback.checked_duration_since(ts.callback).map(|d| d.as_secs_f64()).filter(|l| *l > 0.0)
        };
        if let Some(l) = latency {
            self.status.output_latency_s.store(l);
            self.status.output_latency_reported.store(true, Ordering::Relaxed);
        }
        if total_frames > MAX_CHUNK_FRAMES {
            self.status.oversized_callbacks.incr();
        }
        let mut done = 0usize;
        while done < total_frames {
            let n = (total_frames - done).min(MAX_CHUNK_FRAMES);
            let (l, r) = (&mut self.left[..n], &mut self.right[..n]);
            l.fill(0.0);
            r.fill(0.0);
            let cb = CallbackInfo { sample_rate: self.sample_rate, stream_frame: self.stream_frame, output_latency_s: latency };
            self.source.render(l, r, &cb);
            let frames = &mut data[done * self.channels..(done + n) * self.channels];
            match self.channels {
                1 => {
                    for (i, f) in frames.iter_mut().enumerate() {
                        *f = T::from_sample(0.5 * (l[i] + r[i]));
                    }
                }
                _ => {
                    for (i, frame) in frames.chunks_exact_mut(self.channels).enumerate() {
                        frame[0] = T::from_sample(l[i]);
                        frame[1] = T::from_sample(r[i]);
                        for extra in &mut frame[2..] {
                            *extra = T::from_sample(0.0f32);
                        }
                    }
                }
            }
            self.stream_frame += n as u64;
            done += n;
        }
        self.meter.end(start.elapsed().as_nanos() as u64, total_frames);
    }
}

/// The device a stored id names, looked up in the host the id belongs to and nowhere else:
/// a missing ASIO driver is never replaced by the same hardware under another backend.
pub(crate) fn device_by_id_string(id: &str) -> Result<(cpal::Host, cpal::Device), StreamError> {
    let backend = crate::AudioBackend::of_device_id(id);
    let Ok(parsed) = cpal::DeviceId::from_str(id) else {
        // the host is not part of this build (an ASIO id on a build without ASIO), or the
        // string is not an id at all
        return Err(match backend {
            Some(b) if !crate::devices::compiled_backends().contains(&b) => StreamError::BackendUnavailable(b.label().to_owned(), id.to_owned()),
            _ => StreamError::DeviceNotFound(id.to_owned()),
        });
    };
    let host = cpal::host_from_id(parsed.host()).map_err(|e| StreamError::Build(format!("{} is not available: {e}", crate::devices::backend_of(parsed.host()).label())))?;
    let device = host.device_by_id(&parsed).ok_or_else(|| StreamError::DeviceNotFound(id.to_owned()))?;
    Ok((host, device))
}

fn find_device(req: &StreamConfigRequest) -> Result<(cpal::Host, cpal::Device), StreamError> {
    if let Some(id) = &req.device_id {
        return device_by_id_string(id);
    }
    let host = cpal::default_host();
    let dev = host.default_output_device().ok_or(StreamError::NoDevice)?;
    Ok((host, dev))
}

/// Preference among the formats a device offers: float first, then the widest integers
/// (ASIO drivers offer exactly one, usually 32- or 24-bit integers).
pub(crate) fn format_rank(f: cpal::SampleFormat) -> u8 {
    match f {
        cpal::SampleFormat::F32 => 0,
        cpal::SampleFormat::I32 => 1,
        cpal::SampleFormat::I24 => 2,
        cpal::SampleFormat::I16 => 3,
        cpal::SampleFormat::F64 => 4,
        cpal::SampleFormat::U16 => 5,
        _ => 9,
    }
}

/// A candidate configuration range as offered by a device (backend-independent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigRange {
    pub channels: u16,
    pub min_rate_hz: u32,
    pub max_rate_hz: u32,
    pub sample_format: cpal::SampleFormat,
}

impl ConfigRange {
    fn contains(&self, rate: u32) -> bool {
        self.min_rate_hz <= rate && rate <= self.max_rate_hz
    }
}

/// Pure selection policy (testable without devices): prefer exactly stereo, then
/// more channels, then mono; prefer f32, then i32/i16/u16. Returns the chosen
/// range, or the list of what the device offers for the error message.
pub fn choose_config(ranges: &[ConfigRange], want_rate: u32) -> Result<ConfigRange, Vec<String>> {
    let mut candidates: Vec<&ConfigRange> = ranges.iter().filter(|r| r.channels >= 1 && r.contains(want_rate)).collect();
    candidates.sort_by_key(|r| {
        let ch_rank = match r.channels {
            2 => 0,
            n if n > 2 => 1,
            _ => 2,
        };
        (ch_rank, format_rank(r.sample_format))
    });
    if let Some(r) = candidates.first() {
        return Ok((*r).clone());
    }
    let mut nearest: Vec<String> = ranges.iter().map(|r| format!("{}ch {}-{} Hz {:?}", r.channels, r.min_rate_hz, r.max_rate_hz, r.sample_format)).collect();
    nearest.sort();
    nearest.dedup();
    Err(nearest)
}

/// Project rates a device can actually open (for the nearest-supported suggestion).
pub fn offered_project_rates(ranges: &[ConfigRange]) -> Vec<u32> {
    rawdawg_types::SampleRate::SUPPORTED.iter().copied().filter(|r| ranges.iter().any(|c| c.contains(*r))).collect()
}

/// The rate "device default" means: the rate the device reports as its current one, or, when
/// that is not a rate it offers (some ASIO drivers report 0 Hz until a stream runs), 48 kHz if
/// offered, else the first project rate it offers.
pub fn device_default_rate(ranges: &[ConfigRange], reported: u32) -> u32 {
    if ranges.iter().any(|r| r.contains(reported)) {
        return reported;
    }
    let offered = offered_project_rates(ranges);
    if offered.contains(&48_000) { 48_000 } else { offered.first().copied().unwrap_or(reported) }
}

/// Negotiate a stereo (or mono) output config for the request.
fn negotiate(device: &cpal::Device, req: &StreamConfigRequest) -> Result<cpal::SupportedStreamConfig, StreamError> {
    let default = device.default_output_config().map_err(|e| StreamError::Build(e.to_string()))?;
    let ranges: Vec<cpal::SupportedStreamConfigRange> = device.supported_output_configs().map_err(|e| StreamError::Build(e.to_string()))?.collect();
    let plain: Vec<ConfigRange> = ranges
        .iter()
        .map(|r| ConfigRange { channels: r.channels(), min_rate_hz: r.min_sample_rate(), max_rate_hz: r.max_sample_rate(), sample_format: r.sample_format() })
        .collect();
    let want_rate = req.sample_rate_hz.unwrap_or_else(|| device_default_rate(&plain, default.sample_rate()));
    match choose_config(&plain, want_rate) {
        Ok(chosen) => {
            let r = ranges
                .iter()
                .find(|r| {
                    r.channels() == chosen.channels
                        && r.min_sample_rate() == chosen.min_rate_hz
                        && r.max_sample_rate() == chosen.max_rate_hz
                        && r.sample_format() == chosen.sample_format
                })
                .expect("chosen range comes from the list");
            Ok((*r).with_sample_rate(want_rate))
        }
        Err(nearest) => {
            let rates = offered_project_rates(&plain);
            let hint = if rates.is_empty() { nearest.join("; ") } else { format!("project rates offered: {rates:?}; {}", nearest.join("; ")) };
            Err(StreamError::UnsupportedConfig(format!("{want_rate} Hz"), hint))
        }
    }
}

/// A resolved device and its negotiated configuration, not opened yet. Resolving first lets
/// the caller size the engine for the sample rate and open an input before the output starts
/// (an ASIO driver must be found before any stream holds it).
pub struct PreparedOutput {
    host: cpal::Host,
    device: cpal::Device,
    supported: cpal::SupportedStreamConfig,
    requested_buffer: Option<u32>,
    plan: BufferPlan,
    /// No device was chosen: the system's default output.
    system_default: bool,
}

impl PreparedOutput {
    pub fn sample_rate_hz(&self) -> u32 {
        self.supported.sample_rate()
    }
    pub fn channels(&self) -> u16 {
        self.supported.channels()
    }
    pub fn backend(&self) -> crate::AudioBackend {
        crate::devices::backend_of(self.host.id())
    }
    pub fn device_id(&self) -> String {
        self.device.id().map(|i| i.to_string()).unwrap_or_default()
    }
    /// Whether no device was chosen (the system's default output; see
    /// [`ActualConfig::system_default`]).
    pub fn system_default(&self) -> bool {
        self.system_default
    }
    /// The buffer sizes the device offers for the negotiated configuration.
    pub fn buffer_range(&self) -> BufferRange {
        buffer_range_of(self.supported.buffer_size())
    }
    /// The fixed size the backend will be asked for (`None`: its own default).
    pub fn asked_buffer_frames(&self) -> Option<u32> {
        self.plan.ask
    }

    /// Open and start the stream. Non-RT. `source` must be prepared for
    /// [`Self::sample_rate_hz`].
    pub fn start<S: RenderSource>(self, source: S) -> Result<OutputStream, StreamError> {
        let mut config = self.supported.config();
        if let Some(b) = self.plan.ask {
            config.buffer_size = cpal::BufferSize::Fixed(b);
        }
        let status = Arc::new(StreamStatus::default());
        let channels = usize::from(config.channels);
        let sample_rate = config.sample_rate;
        let device_id = self.device_id();
        let device_name = self.device.description().map(|d| d.name().to_owned()).unwrap_or_else(|_| device_id.clone());
        let converter = Converter {
            source,
            left: vec![0.0; MAX_CHUNK_FRAMES],
            right: vec![0.0; MAX_CHUNK_FRAMES],
            channels,
            sample_rate,
            status: status.clone(),
            meter: CallbackMeter::new(status.clone(), sample_rate),
            epoch: Instant::now(),
            stream_frame: 0,
        };
        let err_status = status.clone();
        let err_cb = move |e: cpal::Error| record_stream_error(&err_status, &e);
        let (device, format) = (&self.device, self.supported.sample_format());
        let stream = match format {
            cpal::SampleFormat::F32 => build::<f32, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::F64 => build::<f64, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::I8 => build::<i8, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::I16 => build::<i16, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::I24 => build::<cpal::I24, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::I32 => build::<i32, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::I64 => build::<i64, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::U8 => build::<u8, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::U16 => build::<u16, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::U24 => build::<cpal::U24, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::U32 => build::<u32, S>(device, &config, converter, err_cb),
            cpal::SampleFormat::U64 => build::<u64, S>(device, &config, converter, err_cb),
            other => {
                return Err(StreamError::UnsupportedConfig(format!("sample format {other:?}"), "rawDAWg converts to 8/16/24/32/64-bit integer and 32/64-bit float devices".into()));
            }
        }
        .map_err(|e| StreamError::Build(e.to_string()))?;
        // Asked before the stream plays: on ASIO this takes a lock the running callback also
        // takes, so it is never called on a playing stream.
        let negotiated = stream.buffer_size().ok().filter(|b| *b > 0);
        stream.play().map_err(|e| StreamError::Play(e.to_string()))?;
        let actual = ActualConfig {
            device_id,
            device_name,
            backend: crate::devices::backend_of(self.host.id()),
            sample_rate_hz: sample_rate,
            channels: config.channels,
            sample_format: format!("{format:?}"),
            buffer: BufferReport { requested_frames: self.requested_buffer, asked_frames: self.plan.ask, negotiated_frames: negotiated, note: self.plan.note },
            system_default: self.system_default,
        };
        let out = OutputStream { _stream: Some(stream), status, config: actual };
        // Some backends accept a configuration and only fail once running (e.g. a
        // fixed period size the server rejects). Give the stream a short window to
        // either call back or report an error so callers can fall back explicitly.
        let deadline = Instant::now() + std::time::Duration::from_millis(250);
        while Instant::now() < deadline {
            if out.is_failed() {
                return Err(StreamError::Lost(out.status.error_message().unwrap_or_else(|| "stream failed right after start".into())));
            }
            if out.status.callbacks.get() >= 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(out)
    }
}

pub(crate) fn buffer_range_of(b: &cpal::SupportedBufferSize) -> BufferRange {
    match b {
        cpal::SupportedBufferSize::Range { min, max } => BufferRange::from_bounds(Some(*min), Some(*max)),
        cpal::SupportedBufferSize::Unknown => BufferRange::Unknown,
    }
}

impl OutputStream {
    /// Resolve the device and negotiate its configuration without opening a stream. Non-RT.
    pub fn prepare(req: &StreamConfigRequest) -> Result<PreparedOutput, StreamError> {
        let (host, device) = find_device(req)?;
        let supported = negotiate(&device, req)?;
        let plan = plan_buffer(req.buffer_frames, buffer_range_of(supported.buffer_size()));
        Ok(PreparedOutput { host, device, supported, requested_buffer: req.buffer_frames, plan, system_default: req.device_id.is_none() })
    }

    /// Open and start an output stream. Non-RT. `make_source` receives the negotiated sample
    /// rate.
    pub fn open<S: RenderSource>(req: &StreamConfigRequest, make_source: impl FnOnce(u32) -> S) -> Result<Self, StreamError> {
        let prepared = Self::prepare(req)?;
        let source = make_source(prepared.sample_rate_hz());
        prepared.start(source)
    }

    /// Resolve the sample rate and channel count that `open` would use, without opening.
    pub fn negotiate_only(req: &StreamConfigRequest) -> Result<(u32, u16), StreamError> {
        let p = Self::prepare(req)?;
        Ok((p.sample_rate_hz(), p.channels()))
    }

    pub fn is_failed(&self) -> bool {
        self.status.failed.load(Ordering::SeqCst)
    }

    /// A stream with no device behind it, for deterministic tests only: nothing calls back,
    /// so whoever holds the render source renders it. `config` says what it is (its device
    /// name is shown where a device's would be).
    pub fn without_device(config: ActualConfig) -> Self {
        Self { _stream: None, status: Arc::new(StreamStatus::default()), config }
    }
}

fn build<T, S>(device: &cpal::Device, config: &cpal::StreamConfig, mut conv: Converter<S>, err_cb: impl FnMut(cpal::Error) + Send + 'static) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
    S: RenderSource,
{
    device.build_output_stream::<T, _, _>(*config, move |data: &mut [T], info: &cpal::OutputCallbackInfo| conv.fill(data, info), err_cb, None)
}

/// Convert an f32 sample with saturation (used by tests of the edge conversion).
pub fn to_i16_saturating(v: f32) -> i16 {
    i16::from_sample(v.clamp(-1.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_conversion_saturates() {
        assert_eq!(to_i16_saturating(2.0), i16::MAX);
        assert_eq!(to_i16_saturating(-2.0), i16::MIN);
        assert_eq!(to_i16_saturating(0.0), 0);
        assert!((to_i16_saturating(0.5) as i32 - 16384).abs() <= 1);
    }

    fn fake_device() -> Vec<ConfigRange> {
        vec![
            ConfigRange { channels: 1, min_rate_hz: 8000, max_rate_hz: 48_000, sample_format: cpal::SampleFormat::I16 },
            ConfigRange { channels: 2, min_rate_hz: 44_100, max_rate_hz: 96_000, sample_format: cpal::SampleFormat::I16 },
            ConfigRange { channels: 2, min_rate_hz: 44_100, max_rate_hz: 96_000, sample_format: cpal::SampleFormat::F32 },
            ConfigRange { channels: 6, min_rate_hz: 48_000, max_rate_hz: 192_000, sample_format: cpal::SampleFormat::F32 },
        ]
    }

    #[test]
    fn fake_device_negotiation_prefers_stereo_f32_and_reports_nearest() {
        let dev = fake_device();
        let c = choose_config(&dev, 48_000).unwrap();
        assert_eq!((c.channels, c.sample_format), (2, cpal::SampleFormat::F32));
        // 192 kHz only offered on the 6-channel range: pick it rather than fail
        let c = choose_config(&dev, 192_000).unwrap();
        assert_eq!(c.channels, 6);
        // 22.05 kHz only on mono i16
        let c = choose_config(&dev, 22_050).unwrap();
        assert_eq!((c.channels, c.sample_format), (1, cpal::SampleFormat::I16));
        // unsupported rate → explicit error listing what is offered
        let err = choose_config(&dev, 384_000).unwrap_err();
        assert!(err.iter().any(|s| s.contains("2ch 44100-96000 Hz F32")), "{err:?}");
        assert_eq!(offered_project_rates(&dev), vec![44_100, 48_000, 88_200, 96_000, 176_400, 192_000]);
        assert!(choose_config(&[], 48_000).is_err());
        // mono-only device still works (engine downmixes at the edge)
        let mono = vec![ConfigRange { channels: 1, min_rate_hz: 48_000, max_rate_hz: 48_000, sample_format: cpal::SampleFormat::U16 }];
        assert_eq!(choose_config(&mono, 48_000).unwrap().channels, 1);
    }

    const SR: u32 = 48_000;
    const MS: u64 = 1_000_000;

    fn meter() -> (Arc<StreamStatus>, CallbackMeter) {
        let st = Arc::new(StreamStatus::default());
        (st.clone(), CallbackMeter::new(st, SR))
    }

    #[test]
    fn a_steady_stream_has_no_late_callbacks_and_one_stall_is_one() {
        let (st, mut m) = meter();
        // 480 frames every 10 ms, with a millisecond of scheduling noise either way
        let mut t = 0u64;
        for k in 0..200u64 {
            m.begin(t, 480);
            m.end(2 * MS, 480);
            t += 10 * MS + (k % 3) * MS - MS;
        }
        assert_eq!(st.late_callbacks.get(), 0);
        assert_eq!(st.callbacks.get(), 200);
        assert_eq!(st.frames.load(Ordering::Relaxed), 200 * 480);
        // one callback arrives 40 ms after the previous one: four buffers' worth of gap
        m.begin(t + 30 * MS, 480);
        m.end(2 * MS, 480);
        assert_eq!(st.late_callbacks.get(), 1);
        // and the stream is steady again afterwards
        let mut t = t + 40 * MS;
        for _ in 0..50 {
            m.begin(t, 480);
            m.end(2 * MS, 480);
            t += 10 * MS;
        }
        assert_eq!(st.late_callbacks.get(), 1);
        assert_eq!(st.xruns.get(), 0, "late callbacks are a heuristic of their own, not reported xruns");
    }

    #[test]
    fn varying_callback_sizes_are_not_mistaken_for_late_callbacks() {
        // A device that asks for a large buffer and then tops it up with a small one: 960 frames,
        // 20 ms later 64 frames, 1.3 ms later 960 again. Every gap is exactly the audio that was
        // delivered before it. Judged by the size of the callback that just arrived (the old
        // heuristic), each 20 ms gap before a 64-frame callback looked like an xrun.
        let (st, mut m) = meter();
        let mut t = 0u64;
        for _ in 0..100 {
            m.begin(t, 960);
            m.end(MS, 960);
            t += 20 * MS;
            m.begin(t, 64);
            m.end(MS / 10, 64);
            t += 64 * 1_000_000_000 / u64::from(SR);
        }
        assert_eq!(st.late_callbacks.get(), 0);
        assert_eq!(st.callback_frames_range(), Some((64, 960)), "both sizes are reported");
        assert_eq!(st.last_callback_frames.load(Ordering::Relaxed), 64);
        // a real stall is still seen, measured against the audio the device held (960 frames)
        m.begin(t + 80 * MS, 960);
        assert_eq!(st.late_callbacks.get(), 1);
    }

    #[test]
    fn load_is_measured_against_each_callbacks_own_deadline() {
        let (st, mut m) = meter();
        // 480 frames are 10 ms: 2.5 ms of work is a quarter of the deadline
        m.begin(0, 480);
        m.end(2_500_000, 480);
        assert!((st.last_load.load() - 0.25).abs() < 1e-4, "{}", st.last_load.load());
        // 64 frames are 1.33 ms: the same 1 ms of work is three quarters of that deadline
        m.begin(10 * MS, 64);
        m.end(MS, 64);
        assert!((st.last_load.load() - 0.75).abs() < 1e-3, "{}", st.last_load.load());
        assert!((st.max_load.load() - 0.75).abs() < 1e-3);
        assert_eq!(st.last_callback_ns.load(Ordering::Relaxed), MS);
        assert_eq!(st.max_callback_ns.load(Ordering::Relaxed), 2_500_000, "the longest callback is not the highest load");
        // peaks can be cleared; the next callback records again
        st.reset_peaks();
        assert_eq!(st.callback_frames_range(), None);
        m.begin(12 * MS, 128);
        m.end(MS / 2, 128);
        assert_eq!(st.callback_frames_range(), Some((128, 128)));
        assert_eq!(st.max_callback_ns.load(Ordering::Relaxed), MS / 2);
        // an empty callback changes neither the sizes nor the load
        m.begin(14 * MS, 0);
        m.end(1000, 0);
        assert_eq!(st.callback_frames_range(), Some((128, 128)));
        assert_eq!(st.last_callback_frames.load(Ordering::Relaxed), 128);
    }

    #[test]
    fn a_reported_xrun_is_counted_and_never_ends_the_stream() {
        let st = StreamStatus::default();
        record_stream_error(&st, &cpal::Error::new(cpal::ErrorKind::Xrun));
        record_stream_error(&st, &cpal::Error::new(cpal::ErrorKind::Xrun));
        assert_eq!(st.xruns.get(), 2);
        assert!(!st.failed.load(Ordering::SeqCst), "an xrun is a glitch, not a lost stream");
        assert_eq!(st.errors.get(), 0);
        assert_eq!(st.error_message(), None);
        // notices keep the stream too
        record_stream_error(&st, &cpal::Error::new(cpal::ErrorKind::RealtimeDenied));
        record_stream_error(&st, &cpal::Error::new(cpal::ErrorKind::DeviceChanged));
        assert!(st.realtime_denied.load(Ordering::Relaxed));
        assert_eq!(st.device_changes.get(), 1);
        assert!(!st.failed.load(Ordering::SeqCst));
        // a lost device ends it, with its message kept
        record_stream_error(&st, &cpal::Error::with_message(cpal::ErrorKind::DeviceNotAvailable, "unplugged"));
        assert!(st.failed.load(Ordering::SeqCst));
        assert_eq!(st.errors.get(), 1);
        assert!(st.error_message().is_some_and(|m| m.contains("unplugged")), "{:?}", st.error_message());
        assert!(!st.invalidated.load(Ordering::SeqCst), "a lost device is not a moved default");
        assert!(st.device_gone.load(Ordering::SeqCst), "but it is gone");
        // the default output changed under a default-device stream (WASAPI): ended, and said
        // so, for the app to reopen the system default
        let moved = StreamStatus::default();
        record_stream_error(&moved, &cpal::Error::new(cpal::ErrorKind::StreamInvalidated));
        assert!(moved.failed.load(Ordering::SeqCst) && moved.invalidated.load(Ordering::SeqCst));
        for kind in [cpal::ErrorKind::StreamInvalidated, cpal::ErrorKind::HostUnavailable, cpal::ErrorKind::BackendError, cpal::ErrorKind::Other] {
            assert_eq!(classify_error(kind), ErrorClass::Fatal, "{kind:?}");
        }
    }

    #[test]
    fn an_unreported_latency_is_unknown_not_zero() {
        let st = StreamStatus::default();
        assert_eq!(st.output_latency_ms(), None, "nothing reported yet");
        st.output_latency_s.store(0.0042);
        st.output_latency_reported.store(true, Ordering::Relaxed);
        assert!((st.output_latency_ms().unwrap() - 4.2).abs() < 1e-9);
    }

    #[test]
    fn a_device_id_names_its_backend_and_is_looked_up_nowhere_else() {
        use crate::AudioBackend;
        assert_eq!(AudioBackend::of_device_id("asio:Focusrite USB ASIO"), Some(AudioBackend::Asio));
        assert_eq!(AudioBackend::of_device_id("wasapi:{0.0.0.00000000}.{abc}"), Some(AudioBackend::Wasapi));
        assert_eq!(AudioBackend::of_device_id("alsa:hw:0,0"), Some(AudioBackend::Alsa));
        assert_eq!(AudioBackend::of_device_id("no-colon"), None);
        // an id of a backend this build does not have says so, instead of "not found" (and
        // instead of opening the same hardware through another backend)
        let missing = [("asio:Some Driver", AudioBackend::Asio), ("wasapi:{x}", AudioBackend::Wasapi), ("alsa:hw:9,9", AudioBackend::Alsa)];
        for (id, backend) in missing {
            let err = OutputStream::prepare(&StreamConfigRequest { device_id: Some(id.into()), ..Default::default() }).err().expect("no such device here");
            if crate::compiled_backends().contains(&backend) {
                assert!(matches!(err, StreamError::DeviceNotFound(_) | StreamError::Build(_)), "{id}: {err}");
            } else {
                assert!(matches!(&err, StreamError::BackendUnavailable(label, _) if label == backend.label()), "{id}: {err}");
            }
        }
    }

    #[test]
    fn device_default_is_a_rate_the_device_offers() {
        let asio = |rates: &[u32]| rates.iter().map(|r| ConfigRange { channels: 2, min_rate_hz: *r, max_rate_hz: *r, sample_format: cpal::SampleFormat::I32 }).collect::<Vec<_>>();
        // the driver's current rate is the default
        assert_eq!(device_default_rate(&asio(&[44_100, 48_000, 96_000]), 96_000), 96_000);
        // a driver that reports 0 Hz until a stream runs: 48 kHz when offered, else what it has
        assert_eq!(device_default_rate(&asio(&[44_100, 48_000, 96_000]), 0), 48_000);
        assert_eq!(device_default_rate(&asio(&[88_200, 176_400]), 0), 88_200);
        // nothing known: the reported value goes on to the error that names what is offered
        assert_eq!(device_default_rate(&[], 0), 0);
        assert_eq!(device_default_rate(&fake_device(), 22_050), 22_050, "an unusual rate the device does offer stays");
    }

    #[test]
    fn negotiate_only_reports_no_device_or_a_rate() {
        // Works both on headless machines (NoDevice/Build) and with a device.
        match OutputStream::negotiate_only(&StreamConfigRequest::default()) {
            Ok((rate, ch)) => {
                assert!(rate >= 8000 && ch >= 1);
            }
            Err(StreamError::NoDevice) | Err(StreamError::Build(_)) | Err(StreamError::UnsupportedConfig(..)) => {}
            Err(e) => panic!("unexpected error {e}"),
        }
        assert!(matches!(
            OutputStream::negotiate_only(&StreamConfigRequest { device_id: Some("definitely-not-a-device".into()), ..Default::default() }),
            Err(StreamError::DeviceNotFound(_))
        ));
    }
}
