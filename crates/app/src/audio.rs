//! Audio device wiring for the app: owns the output stream and the engine handle.

use anyhow::Context;
use rawdawg_audio_engine::engine::{Engine, EngineHandle};
use rawdawg_audio_io::capture::{CaptureBlock, InputConfigRequest, InputStream};
use rawdawg_audio_io::stream::{CallbackInfo, OutputStream, RenderSource, StreamConfigRequest};
use rawdawg_audio_io::{AudioBackend, DeviceSnapshot};
use rawdawg_rt::QueueConsumer;
use rawdawg_rt::alloc_guard::RtScope;
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::SampleRate;

/// The engine runs inside the CPAL callback through this adapter.
pub struct EngineSource {
    engine: Engine,
}

impl RenderSource for EngineSource {
    fn render(&mut self, left: &mut [f32], right: &mut [f32], _info: &CallbackInfo) {
        let _rt = RtScope::enter();
        self.engine.render_block(left, right);
    }
}

/// A running audio input: its stream and the writer end of its capture queue (taken by a
/// take's disk writer while recording, handed back afterwards).
pub struct InputSystem {
    pub stream: InputStream,
    pub writer_queue: Option<QueueConsumer<CaptureBlock>>,
}

/// A running audio output with its engine handle.
pub struct AudioSystem {
    pub stream: OutputStream,
    pub handle: EngineHandle,
    pub sample_rate: SampleRate,
    /// Input device, when enabled and opened.
    pub input: Option<InputSystem>,
    pub input_error: Option<String>,
}

/// What an engine left when it stopped, all read after it stopped: where the playhead was
/// (to restart from), its transport clock (where a take ends: the playhead's frame jumps back
/// at a loop wrap, the clock does not), what it recorded that the recorder had not taken yet
/// (events and ends of recordings, in its order) and
pub struct EngineEnd {
    pub playhead_tick: i64,
    pub clock: i64,
    pub recorded: Vec<rawdawg_audio_engine::Recorded>,
}

/// Stop what renders the engine (`renderer`, dropped first), then read what the engine left
/// through its handle. The order is the recording cutoff: the engine echoes a block's events
/// to the recorder before it publishes the block's end, so read while it still renders, the
/// last frame could come before an echoed event, or an event could follow the drain and be
/// lost. Dropping a CPAL stream waits for a callback in progress (ALSA and WASAPI join their
/// thread; ASIO's driver takes the callback lock the running callback holds), and no
/// callback follows: what is read is the engine's last whole block.
pub fn stop_and_read<R>(renderer: R, handle: &mut EngineHandle) -> EngineEnd {
    drop(renderer);
    let status = &handle.status;
    let playhead_tick = status.position_tick.load(std::sync::atomic::Ordering::Acquire).max(0);
    let clock = status.transport_clock.load(std::sync::atomic::Ordering::Acquire);
    let recorded = handle.poll_record_after_stop();
    EngineEnd { playhead_tick, clock, recorded }
}

impl AudioSystem {
    /// Stop this audio system (output and input streams) and read what its engine left
    /// ([`stop_and_read`]); also the configuration the stream ran with and its status.
    pub fn retire(self) -> (rawdawg_audio_io::stream::ActualConfig, std::sync::Arc<rawdawg_audio_io::StreamStatus>, EngineEnd) {
        let AudioSystem { stream, mut handle, input, .. } = self;
        let (applied, status) = (stream.config.clone(), stream.status.clone());
        let end = stop_and_read((stream, input), &mut handle);
        (applied, status, end)
    }

    /// Drop captured blocks while no take is recording so the queue never sits full.
    pub fn drain_idle_capture(&mut self) {
        if let Some(input) = self.input.as_mut()
            && let Some(q) = input.writer_queue.as_mut()
        {
            while q.pop().is_some() {}
        }
    }

    /// Why the stream does not run at the requested buffer size, when it does not.
    pub fn note(&self) -> Option<&str> {
        self.stream.config.buffer.note.as_deref()
    }
}

/// Why an input cannot be opened next to this output, before trying: a single-driver backend
/// (ASIO) runs one driver for the whole process, so an input on another ASIO driver would
/// take the output's driver away (or fail it).
pub fn single_driver_conflict(output_backend: AudioBackend, output_id: &str, input_id: Option<&str>) -> Option<String> {
    let input_id = input_id?;
    let input_backend = AudioBackend::of_device_id(input_id)?;
    (output_backend.single_driver() && input_backend == output_backend && input_id != output_id).then(|| {
        format!(
            "input unavailable: {0} runs one driver at a time, and the output uses another {0} driver. Choose the same {0} driver for the input, or an input of another audio system",
            output_backend.label()
        )
    })
}

/// The buffer rawDAWg asks for when the user chose none: 256 frames where the device lets a
/// size be chosen, moved into its range; the device's own size where the device has only one
/// (WASAPI shared mode) or the driver owns the setting (ASIO, JACK: set in its control panel).
pub fn default_buffer_request(devices: &DeviceSnapshot, device_id: Option<&str>, rate: Option<u32>) -> Option<u32> {
    let preferred = EngineLimits::PREFERRED_BLOCK;
    let info = match device_id {
        Some(id) => devices.find(id),
        None => devices.default_output(),
    };
    let Some(info) = info else {
        // a device we know nothing about: an ASIO id still names its backend
        return (!device_id.and_then(AudioBackend::of_device_id).is_some_and(AudioBackend::owns_buffer_size)).then_some(preferred);
    };
    let range = info.output_buffer_range(rate);
    if info.backend.owns_buffer_size() || range.only().is_some() {
        return None;
    }
    rawdawg_audio_io::plan_buffer(Some(preferred), range).ask
}

enum OpenError {
    /// The device or its format could not be resolved: another buffer size changes nothing.
    Prepare(anyhow::Error),
    /// The stream of the resolved device was refused or failed as it started.
    Open(anyhow::Error, Attempt),
}

/// What an open that got as far as starting the stream had resolved: the device (by its id,
/// which names its audio system), the rate, and the fixed buffer size the backend was asked for
/// (`None`: its own).
#[derive(Clone, Debug, PartialEq)]
struct Attempt {
    device_id: String,
    /// No device was chosen: the system's default output (`device_id` is the one it was).
    system_default: bool,
    rate_hz: u32,
    asked_frames: Option<u32>,
}

/// The open to try after `attempt` of `req` failed, when a fixed size was asked for: the same
/// choice with the device's own buffer. A chosen device is pinned (its id, which names its
/// audio system, and the rate it resolved); "System default" stays the system default, the
/// output the system has then (on WASAPI it follows Windows' default device), at the rate
/// asked for. `None` for a chosen device without an id to open it by again.
fn fallback_request(req: &StreamConfigRequest, attempt: &Attempt) -> Option<StreamConfigRequest> {
    attempt.asked_frames?;
    if attempt.system_default {
        return Some(StreamConfigRequest { buffer_frames: None, ..req.clone() });
    }
    (!attempt.device_id.is_empty()).then(|| StreamConfigRequest { device_id: Some(attempt.device_id.clone()), sample_rate_hz: Some(attempt.rate_hz), buffer_frames: None })
}

/// After a fallback: the size the backend was asked for, the first error, and whether it was
/// the system default (then the output reopened is the system's default at that moment).
type Fallback = (u32, anyhow::Error, bool);

/// Open with `open`; when the stream fails with a fixed buffer, open the same choice once more
/// with its own buffer ([`fallback_request`]). Returns what opened and, after a fallback,
/// what was refused.
fn open_with_fallback<T>(req: &StreamConfigRequest, mut open: impl FnMut(&StreamConfigRequest) -> Result<T, OpenError>) -> anyhow::Result<(T, Option<Fallback>)> {
    match open(req) {
        Ok(s) => Ok((s, None)),
        Err(OpenError::Prepare(e)) => Err(e),
        Err(OpenError::Open(first, attempt)) => {
            let (Some(fallback), Some(refused)) = (fallback_request(req, &attempt), attempt.asked_frames) else { return Err(first) };
            match open(&fallback) {
                Ok(s) => Ok((s, Some((refused, first, attempt.system_default)))),
                Err(OpenError::Prepare(second) | OpenError::Open(second, _)) => {
                    let what = if attempt.system_default { "the system default output".to_owned() } else { attempt.device_id.clone() };
                    Err(anyhow::anyhow!("{first:#}; opening {what} with its own buffer also failed: {second:#}"))
                }
            }
        }
    }
}

impl AudioSystem {
    fn open_once(req: &StreamConfigRequest, input_req: Option<&InputConfigRequest>, limits: &EngineLimits) -> Result<Self, OpenError> {
        // the output device is resolved before any stream exists (an ASIO driver cannot be
        // looked up once another one is open), then the input opens (not yet capturing), the
        // output starts, and the input starts capturing
        let prepared = OutputStream::prepare(req).context("negotiating audio format").map_err(OpenError::Prepare)?;
        let rate_hz = prepared.sample_rate_hz();
        let attempt = Attempt { device_id: prepared.device_id(), system_default: prepared.system_default(), rate_hz, asked_frames: prepared.asked_buffer_frames() };
        let rate = SampleRate::new(rate_hz).context("device reported a zero sample rate").map_err(OpenError::Prepare)?;
        let max_frames = rawdawg_audio_io::stream::MAX_CHUNK_FRAMES;
        let (mut engine, handle) = Engine::new(rate, max_frames, limits);
        // the input (if any) is opened at the output's rate and buffer; failure never blocks the output
        let (input, input_error) = match input_req {
            Some(ir) => {
                let ir = InputConfigRequest { sample_rate_hz: Some(rate_hz), buffer_frames: prepared.asked_buffer_frames(), ..ir.clone() };
                match single_driver_conflict(prepared.backend(), &prepared.device_id(), ir.device_id.as_deref()) {
                    Some(conflict) => (None, Some(conflict)),
                    None => match InputStream::open(&ir) {
                        Ok((stream, queues)) => {
                            engine.set_monitor_queue(Some(queues.monitor));
                            (Some(InputSystem { stream, writer_queue: Some(queues.writer) }), None)
                        }
                        Err(e) => (None, Some(format!("input unavailable: {e}"))),
                    },
                }
            }
            None => (None, None),
        };
        let stream = prepared.start(EngineSource { engine }).context("opening audio stream").map_err(|e| OpenError::Open(e, attempt))?;
        // the input starts capturing once the output runs (see `InputStream::open`); one that
        // does not start is given up, with the reason, as one that did not open
        let (input, input_error) = match input {
            Some(i) => match i.stream.start() {
                Ok(()) => (Some(i), None),
                Err(e) => (None, Some(format!("input unavailable: {e}"))),
            },
            None => (None, input_error),
        };
        Ok(Self { stream, handle, sample_rate: rate, input, input_error })
    }

    /// Open the requested device and start the engine with an empty plan.
    ///
    /// A buffer size outside the device's range has already been moved to the nearest one it
    /// offers, with the reason in the stream's buffer report. If the device then refuses the
    /// size as the stream opens (an ASIO driver's step between sizes, a fixed period an ALSA
    /// bridge rejects once running), the device the first attempt resolved is opened once more,
    /// at the same rate, with its own buffer, and the report says which size the backend was
    /// asked for and why it failed. The device and its backend are never changed here (also
    /// not when the system default moved to another device in between), and stored
    /// preferences are never changed here.
    pub fn start(req: &StreamConfigRequest, input_req: Option<&InputConfigRequest>, limits: &EngineLimits) -> anyhow::Result<Self> {
        let (mut s, fallback) = open_with_fallback(req, |r| Self::open_once(r, input_req, limits))?;
        if let Some((refused, first, system_default)) = fallback {
            s.stream.config.buffer.requested_frames = req.buffer_frames;
            s.stream.config.buffer.note = Some(if system_default {
                refused_default_buffer_note(refused, &format!("{first:#}"), &s.stream.config.device_name)
            } else {
                refused_buffer_note(refused, &format!("{first:#}"))
            });
        }
        Ok(s)
    }
}

/// The note shown when a device refused a buffer size and its own was used instead.
pub fn refused_buffer_note(frames: u32, reason: &str) -> String {
    format!("The device refused a buffer of {frames} frames ({reason}); running with the device's own buffer")
}

/// The same for "System default": the output reopened is the system's default at that moment
/// (`now`), which may not be the one that refused.
pub fn refused_default_buffer_note(frames: u32, reason: &str, now: &str) -> String {
    format!("A buffer of {frames} frames failed on the system default output ({reason}); reopened the system default, now {now}, with its own buffer")
}

/// What rawDAWg reopens by itself after a stream with a fixed buffer failed while running:
/// the device, audio system and sample rate that stream ran with (its applied configuration,
/// never the Settings draft, which only Apply turns into a stream), with the device's own
/// buffer; for a stream applied as "System default", the system default again (on WASAPI
/// Windows' default device at that moment). `None` when a chosen device has no id to open it
/// by again: then nothing is opened in its place.
pub fn automatic_recovery(applied: &rawdawg_audio_io::stream::ActualConfig) -> Option<StreamConfigRequest> {
    // "System default" was applied: it stays the system default (the system's audio system,
    // its default output then)
    if applied.system_default {
        return Some(StreamConfigRequest { device_id: None, sample_rate_hz: Some(applied.sample_rate_hz), buffer_frames: None });
    }
    if applied.device_id.is_empty() || AudioBackend::of_device_id(&applied.device_id) != Some(applied.backend) {
        return None;
    }
    Some(StreamConfigRequest { device_id: Some(applied.device_id.clone()), sample_rate_hz: Some(applied.sample_rate_hz), buffer_frames: None })
}

/// The note shown after that reopening: a stream that failed while running does not show that
/// the driver refused its buffer size, so this says what was tried and keeps the backend's
/// own error.
pub fn retried_buffer_note(frames: u32, reason: &str, system_default: bool) -> String {
    let what = if system_default { "the system default output" } else { "the same device" };
    format!("Audio stopped while running with a buffer of {frames} frames ({reason}); reopened {what} with its own buffer, in case the size was the cause")
}

#[cfg(test)]
impl AudioSystem {
    /// The real engine behind a stream with no device (UI tests): the caller renders the
    /// returned engine as a device would, so tests hear exactly what the app plays.
    pub fn without_device(rate: SampleRate, limits: &EngineLimits) -> (Self, Engine) {
        let (engine, handle) = Engine::new(rate, rawdawg_audio_io::stream::MAX_CHUNK_FRAMES, limits);
        let config = rawdawg_audio_io::stream::ActualConfig {
            device_id: "test".into(),
            device_name: "Test engine (no device)".into(),
            backend: rawdawg_audio_io::AudioBackend::Other,
            sample_rate_hz: rate.0,
            channels: 2,
            sample_format: "F32".into(),
            buffer: rawdawg_audio_io::buffer::BufferReport { requested_frames: Some(256), asked_frames: Some(256), negotiated_frames: Some(256), note: None },
            system_default: false,
        };
        (Self { stream: OutputStream::without_device(config), handle, sample_rate: rate, input: None, input_error: None }, engine)
    }
}

/// `--audio-smoke`: play a 1 s A4 tone from the default synth through the real device.
pub fn smoke_test(device: Option<String>, buffer: Option<u32>) -> anyhow::Result<i32> {
    use rawdawg_audio_engine::commands::EngineCommand;
    use rawdawg_types::events::{EventSource, TimedEvent};
    let req = StreamConfigRequest { device_id: device, sample_rate_hz: None, buffer_frames: buffer };
    let limits = EngineLimits::DEFAULT;
    let mut sys = match AudioSystem::start(&req, None, &limits) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("audio smoke: no usable output device: {e:#}");
            return Ok(4);
        }
    };
    let c = &sys.stream.config;
    println!(
        "opened {} ({}) at {} Hz, {} ch, {}; buffer requested {:?}, asked {:?}, negotiated {:?}",
        c.device_name,
        c.backend.label(),
        c.sample_rate_hz,
        c.channels,
        c.sample_format,
        c.buffer.requested_frames,
        c.buffer.asked_frames,
        c.buffer.negotiated_frames
    );
    if let Some(note) = &c.buffer.note {
        println!("buffer: {note}");
    }
    let mut project = rawdawg_project::Project::new_default("smoke", serde_json::json!({}));
    project.sample_rate_hz = sys.sample_rate;
    let plan =
        rawdawg_audio_engine::plan::compile(&project, 1, rawdawg_audio_io::stream::MAX_CHUNK_FRAMES, &limits, &std::collections::HashMap::new(), &rawdawg_audio_engine::NoAssets)
            .context("compile")?
            .plan;
    let channel = project.channels[0].id;
    sys.handle.publish_plan(plan).map_err(|_| anyhow::anyhow!("plan handoff full"))?;
    sys.handle.send(EngineCommand::Live { channel, event: TimedEvent::note_on(0, EventSource::Preview, 0, 1, 69, 0.8) }).ok();
    std::thread::sleep(std::time::Duration::from_millis(1000));
    sys.handle.send(EngineCommand::Live { channel, event: TimedEvent::note_off(0, EventSource::Preview, 0, 1, 69) }).ok();
    std::thread::sleep(std::time::Duration::from_millis(400));
    let st = &sys.stream.status;
    let est = &sys.handle.status;
    let sizes = st.callback_frames_range().map_or_else(|| "none".to_owned(), |(lo, hi)| if lo == hi { format!("{lo}") } else { format!("{lo}-{hi}") });
    let latency = st.output_latency_ms().map_or_else(|| "not reported".to_owned(), |ms| format!("{ms:.1} ms"));
    println!(
        "callbacks {} frames {} callback size {} frames, output latency {}, xruns reported {} late callbacks {} max callback {:.3} ms max load {:.0}%, engine blocks {} peak L {:.3} R {:.3} nonfinite {} failed {}",
        st.callbacks.get(),
        st.frames.load(std::sync::atomic::Ordering::Relaxed),
        sizes,
        latency,
        st.xruns.get(),
        st.late_callbacks.get(),
        st.max_callback_ns.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6,
        st.max_load.load() * 100.0,
        est.blocks.get(),
        est.master_peak_l.load(),
        est.master_peak_r.load(),
        est.nonfinite_blocks.get(),
        sys.stream.is_failed()
    );
    if let Some(e) = st.error_message() {
        eprintln!("stream error: {e}");
        return Ok(5);
    }
    if st.callbacks.get() == 0 {
        eprintln!("the device never called back; audio is not flowing");
        return Ok(5);
    }
    if est.master_peak_l.load() <= 0.0 {
        eprintln!("engine produced silence; the tone did not render");
        return Ok(5);
    }
    Ok(0)
}

/// `--capture-smoke`: open the default (or chosen) input for one second and report what
/// arrived: callbacks, frames, peaks, dropped blocks, reported latency. Hardware evidence
/// for HW-01 (recording); exits non-zero when no input opens.
pub fn capture_smoke(device: Option<String>, channels: rawdawg_audio_io::capture::InputChannels) -> anyhow::Result<i32> {
    let req = InputConfigRequest { device_id: device, sample_rate_hz: None, buffer_frames: None, channels };
    let (stream, mut queues) = match InputStream::open(&req).and_then(|(stream, queues)| stream.start().map(|()| (stream, queues))) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("capture smoke: no input stream: {e}");
            return Ok(2);
        }
    };
    let start = std::time::Instant::now();
    let mut blocks = 0u64;
    while start.elapsed() < std::time::Duration::from_secs(1) {
        while queues.writer.pop().is_some() {
            blocks += 1;
        }
        while queues.monitor.pop().is_some() {}
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let st = &stream.status;
    println!(
        "capture smoke: {} ({} ch) at {} Hz: {} callbacks, {} frames, {} blocks received, {} dropped, peak L {:.3} R {:.3}, reported input latency {:.1} ms, failed: {}",
        stream.device_name,
        stream.device_channels,
        stream.sample_rate_hz,
        st.callbacks.get(),
        st.frames.load(std::sync::atomic::Ordering::Relaxed),
        blocks,
        st.dropped_blocks.get(),
        st.peak_l.load(),
        st.peak_r.load(),
        st.input_latency_s.load() * 1000.0,
        stream.is_failed()
    );
    Ok(if stream.is_failed() || st.frames.load(std::sync::atomic::Ordering::Relaxed) == 0 { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_held_across_a_real_loop_wrap_keeps_its_length_when_audio_stops_after_it() {
        use rawdawg_audio_engine::commands::EngineCommand;
        use rawdawg_types::events::{EventSource, TimedEvent};
        // the review's case on a real engine: a one-bar pattern at 120 BPM (96 000 frames), a
        // note held from frame 90 112 across the wrap, audio stopped 4 096 frames into the next
        // pass. The playhead's last frame is 4 096: the take ended there and kept one tick
        let p = rawdawg_project::Project::new_default("wrap", serde_json::json!({}));
        let (ch, pattern, len) = (p.channels[0].id, p.patterns[0].id, p.patterns[0].length_ticks.0);
        assert_eq!(len, 3840, "one bar");
        let limits = EngineLimits::DEFAULT;
        let plan = rawdawg_audio_engine::plan::compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(plan);
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut take =
            rawdawg_audio_engine::Take::new(pattern, ch, len, 0, true, rawdawg_transport::TempoMap::constant(rawdawg_types::units::UsPerQuarter(500_000)), SampleRate(48_000), 0.0);
        // 352 blocks: the playhead at 90 112
        for _ in 0..352 {
            engine.render_block(&mut l, &mut r);
        }
        assert_eq!(handle.status.position_frame.load(std::sync::atomic::Ordering::Relaxed), 90_112);
        handle.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 60, 0.9) }).unwrap();
        // across the wrap at 96 000, to 4 096 frames into the next pass
        for _ in 0..39 {
            engine.render_block(&mut l, &mut r);
        }
        let end = stop_and_read(engine, &mut handle);
        assert!(handle.status.position_frame.load(std::sync::atomic::Ordering::Relaxed) < 8_000, "the playhead wrapped");
        for r in end.recorded {
            if let rawdawg_audio_engine::Recorded::Event(ev) = r {
                take.push(ev);
            }
        }
        take.finish(end.clock);
        let note = take.notes.iter().find(|n| n.pitch == 60).expect("the held note");
        assert_eq!(note.tick.0, 3604, "pressed at frame 90 112");
        assert_eq!(note.duration_ticks.0, len - 3604, "held to the pattern end (not one tick)");
    }

    /// An engine rendering on its own thread, block after block, with one live note-on per
    /// block (echoed to the recorder), until it is dropped: dropping stops it after the block
    /// in progress and joins it, as dropping a CPAL stream does.
    struct Renderer {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for Renderer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(t) = self.thread.take() {
                t.join().unwrap();
            }
        }
    }

    #[test]
    fn the_recorder_is_read_after_the_engine_stopped_so_its_last_frame_covers_every_event() {
        use rawdawg_audio_engine::commands::EngineCommand;
        use rawdawg_types::events::{EventSource, TimedEvent};
        // the review's case: read while the engine still renders, a block's echoed note can
        // come after the last frame read (the engine publishes a block's end after its echo),
        // or follow the drain and be lost
        let p = rawdawg_project::Project::new_default("cutoff", serde_json::json!({}));
        let ch = p.channels[0].id;
        let limits = EngineLimits::DEFAULT;
        for _ in 0..20 {
            let plan = rawdawg_audio_engine::plan::compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
            let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
            engine.install_plan(plan);
            handle.send(EngineCommand::SetRecording(true)).unwrap();
            handle.send(EngineCommand::Play).unwrap();
            let mut live = handle.take_live_input().unwrap();
            // one block first: recording and playback are on from the next one
            let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
            engine.render_block(&mut l, &mut r);
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let blocks = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let (s, b) = (stop.clone(), blocks.clone());
            let thread = std::thread::spawn(move || {
                let mut k = 1u64;
                while !s.load(std::sync::atomic::Ordering::SeqCst) {
                    // a note due in this very block (it starts at frame k * 256)
                    assert!(live.send_event(ch, TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, k as u32 + 1, 60, 0.9), k * 256));
                    engine.render_block(&mut l, &mut r);
                    b.store(k, std::sync::atomic::Ordering::SeqCst);
                    k += 1;
                    // keep the record queue from filling while the test waits
                    if k >= 1000 {
                        break;
                    }
                }
            });
            let renderer = Renderer { stop, thread: Some(thread) };
            std::thread::sleep(std::time::Duration::from_millis(5));
            let end = stop_and_read(renderer, &mut handle);
            let rendered = blocks.load(std::sync::atomic::Ordering::SeqCst);
            // the recording's start (with the primed first block), then one note per block
            let (start, events) = end.recorded.split_first().expect("recorded");
            assert_eq!(*start, rawdawg_audio_engine::Recorded::Start { frame: 0, clock: 0, mode: rawdawg_audio_engine::TransportMode::Pattern, revision: 1 });
            assert_eq!(events.len() as u64, rendered, "every block's note read, none after the drain");
            assert_eq!(end.clock, (rendered as i64 + 1) * 256, "the last clock is the end of the last block");
            assert!(events.iter().all(|r| matches!(r, rawdawg_audio_engine::Recorded::Event(e) if e.clock < end.clock)), "no event after it");
        }
    }

    #[test]
    fn the_open_time_fallback_pins_a_chosen_device_and_follows_the_system_default() {
        let failed = |device_id: &str, system_default: bool, asked: Option<u32>| Attempt { device_id: device_id.into(), system_default, rate_hz: 44_100, asked_frames: asked };
        // a chosen device that failed as it started with a fixed buffer (negotiation moved the
        // requested 100 to 96, the size the backend was asked for): that device, at the rate
        // it resolved, with its own buffer; if it is gone, both errors and nothing else opened
        let chosen = StreamConfigRequest { device_id: Some("alsa:A".into()), sample_rate_hz: None, buffer_frames: Some(100) };
        let mut opened = Vec::new();
        let result = open_with_fallback(&chosen, |r| -> Result<(), OpenError> {
            opened.push(r.clone());
            match r.buffer_frames {
                Some(_) => Err(OpenError::Open(anyhow::anyhow!("A went away"), failed("alsa:A", false, Some(96)))),
                None => Err(OpenError::Prepare(anyhow::anyhow!("audio device alsa:A was not found"))),
            }
        });
        assert_eq!(
            opened[1],
            StreamConfigRequest { device_id: Some("alsa:A".into()), sample_rate_hz: Some(44_100), buffer_frames: None },
            "the same device and rate, its own buffer"
        );
        let err = format!("{:#}", result.expect_err("A is gone: nothing else is opened in its place"));
        assert!(err.contains("A went away") && err.contains("alsa:A was not found"), "both errors kept: {err}");
        // A still there: the note names the size the backend was asked for
        let (what, fallback) = open_with_fallback(&chosen, |r| match r.buffer_frames {
            Some(_) => Err(OpenError::Open(anyhow::anyhow!("size refused"), failed("alsa:A", false, Some(96)))),
            None => Ok(r.device_id.clone()),
        })
        .unwrap();
        assert_eq!(what.as_deref(), Some("alsa:A"));
        assert_eq!(fallback.map(|(refused, _, default)| (refused, default)), Some((96, false)), "the size the backend saw, not the 100 requested");
        // "System default" (owner decision 2026-12-01): it stays the system default, the
        // output the system has at the second attempt (B, after Windows moved its default
        // there), at the rate asked for; the note says it is the system default
        let default = StreamConfigRequest { device_id: None, sample_rate_hz: Some(48_000), buffer_frames: Some(100) };
        let mut opened = Vec::new();
        let (what, fallback) = open_with_fallback(&default, |r| {
            opened.push(r.clone());
            match r.buffer_frames {
                Some(_) => Err(OpenError::Open(anyhow::anyhow!("A refused the size"), failed("wasapi:A", true, Some(96)))),
                None => Ok(r.device_id.clone().unwrap_or_else(|| "B, the default now".into())),
            }
        })
        .unwrap();
        assert_eq!(opened[1], StreamConfigRequest { device_id: None, sample_rate_hz: Some(48_000), buffer_frames: None }, "the system default again, not A pinned");
        assert_eq!(what, "B, the default now");
        assert_eq!(fallback.map(|(refused, _, default)| (refused, default)), Some((96, true)));
        assert!(refused_default_buffer_note(96, "A refused the size", "B").contains("system default"));
        // no fixed size was asked for, or a chosen device has no id: no second attempt
        for attempt in [failed("alsa:A", false, None), failed("", false, Some(64)), failed("wasapi:A", true, None)] {
            let mut calls = 0;
            let r = open_with_fallback(&chosen, |_| -> Result<(), OpenError> {
                calls += 1;
                Err(OpenError::Open(anyhow::anyhow!("failed"), attempt.clone()))
            });
            assert!(r.is_err());
            assert_eq!(calls, 1, "{attempt:?}");
        }
    }
    use rawdawg_audio_io::{DeviceInfo, SupportedRange};

    fn device(backend: AudioBackend, id: &str, default: bool, buffer: Option<(u32, u32)>) -> DeviceInfo {
        DeviceInfo {
            backend,
            id: id.into(),
            name: id.into(),
            is_default_output: default,
            is_default_input: false,
            output: vec![SupportedRange {
                channels: 2,
                min_rate_hz: 44_100,
                max_rate_hz: 96_000,
                sample_format: "F32".into(),
                buffer_min: buffer.map(|b| b.0),
                buffer_max: buffer.map(|b| b.1),
                format_rank: 0,
            }],
            input: vec![],
            default_output_rate_hz: Some(48_000),
            default_output_channels: Some(2),
            default_input_rate_hz: None,
            default_input_channels: None,
        }
    }

    fn snapshot(devices: Vec<DeviceInfo>) -> DeviceSnapshot {
        DeviceSnapshot { hosts: vec![], default_backend: devices.first().map(|d| d.backend), devices, unscanned: vec![] }
    }

    #[test]
    fn with_no_size_chosen_the_request_is_one_the_device_offers() {
        // a device that lets the size be chosen gets the preferred 256 frames
        let alsa = snapshot(vec![device(AudioBackend::Alsa, "alsa:hw:0", true, Some((32, 8192)))]);
        assert_eq!(default_buffer_request(&alsa, None, None), Some(256));
        assert_eq!(default_buffer_request(&alsa, Some("alsa:hw:0"), Some(48_000)), Some(256));
        // ...moved into its range when 256 is outside it (never a request it has to refuse)
        let coarse = snapshot(vec![device(AudioBackend::Alsa, "alsa:hw:0", true, Some((512, 8192)))]);
        assert_eq!(default_buffer_request(&coarse, None, None), Some(512));
        // a range the backend does not report can only be tried
        let unknown = snapshot(vec![device(AudioBackend::Alsa, "alsa:pulse", true, None)]);
        assert_eq!(default_buffer_request(&unknown, None, None), Some(256));
        // WASAPI shared mode has one size: nothing to ask for (asking for 256 is what used to
        // be dropped without a word)
        let wasapi = snapshot(vec![device(AudioBackend::Wasapi, "wasapi:{a}", true, Some((480, 480)))]);
        assert_eq!(default_buffer_request(&wasapi, None, None), None);
        // an ASIO driver's size is set in its control panel: rawDAWg does not override it unasked
        let asio =
            snapshot(vec![device(AudioBackend::Wasapi, "wasapi:{a}", true, Some((480, 480))), device(AudioBackend::Asio, "asio:Focusrite USB ASIO", false, Some((16, 1024)))]);
        assert_eq!(default_buffer_request(&asio, Some("asio:Focusrite USB ASIO"), None), None);
        // a saved device that is not there now: its id still says whose buffer it is
        assert_eq!(default_buffer_request(&wasapi, Some("asio:Focusrite USB ASIO"), None), None);
        assert_eq!(default_buffer_request(&wasapi, Some("wasapi:{gone}"), None), Some(256));
        assert_eq!(default_buffer_request(&DeviceSnapshot::default(), None, None), Some(256), "no device known: the stream reports what happens");
    }

    #[test]
    fn an_input_on_another_asio_driver_is_refused_with_the_reason_before_it_can_take_the_output_down() {
        let focusrite = "asio:Focusrite USB ASIO";
        // the same driver for both directions is the normal ASIO duplex
        assert_eq!(single_driver_conflict(AudioBackend::Asio, focusrite, Some(focusrite)), None);
        // the system default input, or one of another audio system, runs next to an ASIO output
        assert_eq!(single_driver_conflict(AudioBackend::Asio, focusrite, None), None);
        assert_eq!(single_driver_conflict(AudioBackend::Asio, focusrite, Some("wasapi:{mic}")), None);
        // another ASIO driver cannot: ASIO runs one driver per process
        let why = single_driver_conflict(AudioBackend::Asio, focusrite, Some("asio:ASIO4ALL v2")).expect("refused");
        assert!(why.contains("one driver at a time") && why.contains("ASIO"), "{why}");
        // other audio systems open as many devices as they like
        assert_eq!(single_driver_conflict(AudioBackend::Wasapi, "wasapi:{a}", Some("wasapi:{b}")), None);
        assert_eq!(single_driver_conflict(AudioBackend::Wasapi, "wasapi:{a}", Some("asio:ASIO4ALL v2")), None);
        assert_eq!(single_driver_conflict(AudioBackend::Alsa, "alsa:hw:0", Some("alsa:hw:1")), None);
    }

    #[test]
    fn a_refused_buffer_says_which_size_why_and_what_runs_instead() {
        let note = refused_buffer_note(96, "Buffer size 96 is not valid; sizes must start at 64 and increment by 64");
        assert!(note.contains("96 frames"), "{note}");
        assert!(note.contains("increment by 64"), "the driver's own reason is kept: {note}");
        assert!(note.contains("device's own buffer"), "{note}");
    }

    #[test]
    fn a_device_of_an_absent_audio_system_fails_by_name_and_nothing_else_is_opened() {
        // a saved ASIO device on a machine (or a build) without it: the start fails and says so;
        // it does not come back running on the default device of another audio system
        let req = StreamConfigRequest { device_id: Some("asio:No Such Driver".into()), sample_rate_hz: None, buffer_frames: Some(64) };
        let err = match AudioSystem::start(&req, None, &EngineLimits::DEFAULT) {
            Ok(sys) => panic!("opened {} ({}) instead", sys.stream.config.device_name, sys.stream.config.backend.label()),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.to_ascii_lowercase().contains("asio"), "{err}");
        assert!(!err.contains("also failed"), "the buffer is not retried for a device that does not exist: {err}");
    }
}
