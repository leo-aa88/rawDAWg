//! Device and host enumeration into plain, serializable descriptions.

use crate::buffer::BufferRange;
use cpal::traits::{DeviceTrait, HostTrait};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioBackend {
    Alsa,
    Jack,
    PipeWire,
    Wasapi,
    Asio,
    Other,
}

impl AudioBackend {
    pub fn label(self) -> &'static str {
        match self {
            AudioBackend::Alsa => "ALSA",
            AudioBackend::Jack => "JACK",
            AudioBackend::PipeWire => "PipeWire",
            AudioBackend::Wasapi => "WASAPI",
            AudioBackend::Asio => "ASIO",
            AudioBackend::Other => "Other",
        }
    }

    /// What the backend is, for someone choosing between two entries of the same interface.
    pub fn hint(self) -> &'static str {
        match self {
            AudioBackend::Asio => "The interface maker's own driver: the lowest latency. One driver at a time, and it takes the interface for itself.",
            AudioBackend::Wasapi => "Windows audio, shared with other programs: always works, at a fixed 10 ms period and a higher latency.",
            AudioBackend::Alsa => "Linux audio, straight to the device.",
            AudioBackend::Jack => "The JACK sound server: its buffer is set in JACK.",
            AudioBackend::PipeWire => "The PipeWire sound server.",
            AudioBackend::Other => "",
        }
    }

    /// A backend that runs one driver at a time for the whole process (ASIO): its devices
    /// cannot be listed while one of them is open, and input and output must share the driver.
    pub fn single_driver(self) -> bool {
        self == AudioBackend::Asio
    }

    /// Whether the buffer size is the driver's business by default (set in its own control
    /// panel), so rawDAWg asks for a size only when the user chose one.
    pub fn owns_buffer_size(self) -> bool {
        matches!(self, AudioBackend::Asio | AudioBackend::Jack)
    }

    /// The backend a device id belongs to (`"asio:Focusrite USB ASIO"` → ASIO), known even
    /// when that backend is not part of this build or the device is gone.
    pub fn of_device_id(id: &str) -> Option<AudioBackend> {
        let (host, _) = id.split_once(':')?;
        Some(backend_of_name(host))
    }
}

fn backend_of_name(name: &str) -> AudioBackend {
    let name = name.to_ascii_lowercase();
    if name.contains("alsa") {
        AudioBackend::Alsa
    } else if name.contains("jack") {
        AudioBackend::Jack
    } else if name.contains("pipewire") {
        AudioBackend::PipeWire
    } else if name.contains("wasapi") {
        AudioBackend::Wasapi
    } else if name.contains("asio") {
        AudioBackend::Asio
    } else {
        AudioBackend::Other
    }
}

pub fn backend_of(id: cpal::HostId) -> AudioBackend {
    backend_of_name(&format!("{id:?}"))
}

/// The backends this build can open (ASIO only when built with the `asio` feature on Windows).
pub fn compiled_backends() -> Vec<AudioBackend> {
    let mut out: Vec<AudioBackend> = cpal::available_hosts().into_iter().map(backend_of).collect();
    out.dedup();
    out
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SupportedRange {
    pub channels: u16,
    pub min_rate_hz: u32,
    pub max_rate_hz: u32,
    pub sample_format: String,
    pub buffer_min: Option<u32>,
    pub buffer_max: Option<u32>,
    /// Preference of this format when a stream is opened (lower is preferred).
    #[serde(default)]
    pub format_rank: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub backend: AudioBackend,
    /// Stable id string (host + device identifier) for preferences.
    pub id: String,
    pub name: String,
    pub is_default_output: bool,
    pub is_default_input: bool,
    pub output: Vec<SupportedRange>,
    pub input: Vec<SupportedRange>,
    pub default_output_rate_hz: Option<u32>,
    pub default_output_channels: Option<u16>,
    pub default_input_rate_hz: Option<u32>,
    pub default_input_channels: Option<u16>,
}

impl DeviceInfo {
    pub fn supports_output(&self) -> bool {
        !self.output.is_empty()
    }
    pub fn supports_input(&self) -> bool {
        !self.input.is_empty()
    }
    pub fn supports_output_rate(&self, rate: u32, channels: u16) -> bool {
        self.output.iter().any(|r| r.channels >= channels && r.min_rate_hz <= rate && rate <= r.max_rate_hz)
    }
    /// Project rates offered by this output device.
    pub fn supported_project_rates(&self) -> Vec<u32> {
        rawdawg_types::SampleRate::SUPPORTED.iter().copied().filter(|r| self.supports_output_rate(*r, 1)).collect()
    }

    /// The rate "Device default" opens this output at: the rate it reports as its current one
    /// or, when that is not a rate it offers (some ASIO drivers report 0 Hz until a stream
    /// runs), 48 kHz if offered, else the first project rate it offers; `None` when unknown.
    /// The same choice as the stream's own ([`crate::stream::device_default_rate`]).
    pub fn default_output_rate(&self) -> Option<u32> {
        let reported = self.default_output_rate_hz?;
        if self.supports_output_rate(reported, 1) {
            return Some(reported);
        }
        let offered = self.supported_project_rates();
        if offered.contains(&48_000) { Some(48_000) } else { offered.first().copied() }
    }

    /// The buffer sizes this output offers at `rate` (its default rate when `None`), for the
    /// configuration a stream would be opened with (the same choice as the stream's own
    /// negotiation: stereo before more channels before mono, float before integers).
    pub fn output_buffer_range(&self, rate: Option<u32>) -> BufferRange {
        let Some(rate) = rate.or(self.default_output_rate()) else { return BufferRange::Unknown };
        self.output
            .iter()
            .filter(|r| r.channels >= 1 && r.min_rate_hz <= rate && rate <= r.max_rate_hz)
            .min_by_key(|r| {
                let ch_rank = match r.channels {
                    2 => 0,
                    n if n > 2 => 1,
                    _ => 2,
                };
                (ch_rank, r.format_rank)
            })
            .map_or(BufferRange::Unknown, |r| BufferRange::from_bounds(r.buffer_min, r.buffer_max))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    pub backend: AudioBackend,
    pub name: String,
    pub available: bool,
    pub error: Option<String>,
}

/// Everything the UI needs, captured at one moment off the RT thread.
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    pub hosts: Vec<HostInfo>,
    pub devices: Vec<DeviceInfo>,
    pub default_backend: Option<AudioBackend>,
    /// Audio systems of this build whose devices were not asked for yet (see
    /// [`enumerate_for`]): they can be chosen, and are scanned when they are.
    #[serde(default)]
    pub unscanned: Vec<AudioBackend>,
}

impl DeviceSnapshot {
    /// The output "System default" means: the default output of the system's own audio system
    /// ([`Self::default_backend`]), the one a stream without a device id opens
    /// (`cpal::default_host().default_output_device()`). Every host flags a default of its own
    /// (ASIO, which has none, its first driver, and CPAL lists ASIO before WASAPI), so the flag
    /// alone would name an ASIO driver as the system default on Windows. With no default audio
    /// system known, or its default output not listed, there is none here: what it can do is
    /// unknown, not another device's (review 6181404888).
    pub fn default_output(&self) -> Option<&DeviceInfo> {
        self.devices.iter().find(|d| self.default_backend == Some(d.backend) && d.is_default_output && d.supports_output())
    }
    /// The input "System default" means, as [`Self::default_output`]: the default audio
    /// system's default input, which the input opener opens, or none.
    pub fn default_input(&self) -> Option<&DeviceInfo> {
        self.devices.iter().find(|d| self.default_backend == Some(d.backend) && d.is_default_input && d.supports_input())
    }
    pub fn find(&self, id: &str) -> Option<&DeviceInfo> {
        self.devices.iter().find(|d| d.id == id)
    }
    pub fn has_output(&self) -> bool {
        self.devices.iter().any(|d| d.supports_output())
    }

    /// The backends that have an output device, the system's default backend first.
    pub fn output_backends(&self) -> Vec<AudioBackend> {
        let mut out: Vec<AudioBackend> = Vec::new();
        for b in self.default_backend.into_iter().chain(self.devices.iter().filter(|d| d.supports_output()).map(|d| d.backend)) {
            if !out.contains(&b) && self.devices.iter().any(|d| d.backend == b && d.supports_output()) {
                out.push(b);
            }
        }
        out
    }

    /// The output a backend would start with: its default device, else its first.
    pub fn first_output_of(&self, backend: AudioBackend) -> Option<&DeviceInfo> {
        let mut outs = self.devices.iter().filter(|d| d.backend == backend && d.supports_output());
        let first = outs.clone().next();
        outs.find(|d| d.is_default_output).or(first)
    }

    /// A fresh snapshot in which the hosts and devices of the `busy` backends are carried
    /// over from this one instead of being asked again. A single-driver backend (ASIO) cannot
    /// list its drivers while one of them is open: asking would return none of the others.
    pub fn refreshed(&self, busy: &[AudioBackend]) -> DeviceSnapshot {
        let mut fresh = enumerate_except(busy);
        fresh.unscanned.clear();
        fresh.hosts.extend(self.hosts.iter().filter(|h| busy.contains(&h.backend)).cloned());
        fresh.devices.extend(self.devices.iter().filter(|d| busy.contains(&d.backend)).cloned());
        fresh
    }

    /// The audio systems to offer for output: those with an output device, the system's
    /// default first, then those not scanned yet.
    pub fn selectable_backends(&self) -> Vec<AudioBackend> {
        let mut out = self.output_backends();
        for b in &self.unscanned {
            if !out.contains(b) {
                out.push(*b);
            }
        }
        out
    }

    /// This snapshot with the devices of `backend` asked for now (replacing what it held of
    /// that backend). A backend that turns out to have no output device stays unscanned, so
    /// choosing it again looks again (the interface may have been plugged in meanwhile).
    pub fn with_scanned(&self, backend: AudioBackend) -> DeviceSnapshot {
        let others: Vec<AudioBackend> = compiled_backends().into_iter().filter(|b| *b != backend).collect();
        let only = enumerate_except(&others);
        self.with_backend_entries(backend, only.hosts, only.devices)
    }

    /// [`Self::with_scanned`] with the scan's result given (the part without devices).
    pub fn with_backend_entries(&self, backend: AudioBackend, hosts: Vec<HostInfo>, devices: Vec<DeviceInfo>) -> DeviceSnapshot {
        let mut out = self.clone();
        out.hosts.retain(|h| h.backend != backend);
        out.devices.retain(|d| d.backend != backend);
        out.hosts.extend(hosts.into_iter().filter(|h| h.backend == backend));
        out.devices.extend(devices.into_iter().filter(|d| d.backend == backend));
        let found = out.devices.iter().any(|d| d.backend == backend && d.supports_output());
        out.unscanned.retain(|b| *b != backend);
        if !found {
            out.unscanned.push(backend);
        }
        out
    }
}

fn range_of(r: &cpal::SupportedStreamConfigRange) -> SupportedRange {
    let (bmin, bmax) = match r.buffer_size() {
        cpal::SupportedBufferSize::Range { min, max } => (Some(*min), Some(*max)),
        cpal::SupportedBufferSize::Unknown => (None, None),
    };
    SupportedRange {
        channels: r.channels(),
        min_rate_hz: r.min_sample_rate(),
        max_rate_hz: r.max_sample_rate(),
        sample_format: format!("{:?}", r.sample_format()),
        buffer_min: bmin,
        buffer_max: bmax,
        format_rank: crate::stream::format_rank(r.sample_format()),
    }
}

/// Enumerate all hosts and devices. Never panics; errors are recorded per host.
///
/// Call it while no ASIO stream is open (see [`DeviceSnapshot::refreshed`]): on ASIO this loads
/// every installed driver in turn to read its channels, rates and buffer sizes.
pub fn enumerate() -> DeviceSnapshot {
    enumerate_except(&[])
}

/// The audio systems a start-up scan leaves alone: single-driver ones (ASIO) that none of
/// the devices in use belongs to. Listing ASIO devices loads every installed ASIO driver, third
/// party code, into the process; someone who plays through WASAPI never needs that to happen.
pub fn lazy_backends(compiled: &[AudioBackend], in_use: &[Option<&str>]) -> Vec<AudioBackend> {
    let used: Vec<AudioBackend> = in_use.iter().flatten().filter_map(|id| AudioBackend::of_device_id(id)).collect();
    compiled.iter().copied().filter(|b| b.single_driver() && !used.contains(b)).collect()
}

/// The start-up scan: every host except the [`lazy_backends`], which are recorded as
/// [`DeviceSnapshot::unscanned`] and scanned when the user chooses one or presses Rescan.
/// `in_use` are the stored output and input device ids.
pub fn enumerate_for(in_use: &[Option<&str>]) -> DeviceSnapshot {
    enumerate_except(&lazy_backends(&compiled_backends(), in_use))
}

/// [`enumerate`] without asking the hosts of the `skip` backends (recorded as unscanned).
pub fn enumerate_except(skip: &[AudioBackend]) -> DeviceSnapshot {
    let mut snap = DeviceSnapshot { default_backend: Some(backend_of(cpal::default_host().id())), ..Default::default() };
    for host_id in cpal::available_hosts() {
        let backend = backend_of(host_id);
        if skip.contains(&backend) {
            if !snap.unscanned.contains(&backend) {
                snap.unscanned.push(backend);
            }
            continue;
        }
        let host = match cpal::host_from_id(host_id) {
            Ok(h) => h,
            Err(e) => {
                snap.hosts.push(HostInfo { backend, name: format!("{host_id:?}"), available: false, error: Some(e.to_string()) });
                continue;
            }
        };
        snap.hosts.push(HostInfo { backend, name: format!("{host_id:?}"), available: true, error: None });
        let default_out = host.default_output_device().and_then(|d| d.id().ok());
        let default_in = host.default_input_device().and_then(|d| d.id().ok());
        let devices = match host.devices() {
            Ok(d) => d,
            Err(e) => {
                log::warn!("device enumeration failed on {host_id:?}: {e}");
                continue;
            }
        };
        for dev in devices {
            let Ok(id) = dev.id() else { continue };
            let name = dev.description().map(|d| d.name().to_owned()).unwrap_or_else(|_| id.to_string());
            let output: Vec<SupportedRange> = dev.supported_output_configs().map(|c| c.map(|r| range_of(&r)).collect()).unwrap_or_default();
            let input: Vec<SupportedRange> = dev.supported_input_configs().map(|c| c.map(|r| range_of(&r)).collect()).unwrap_or_default();
            if output.is_empty() && input.is_empty() {
                continue;
            }
            let dout = dev.default_output_config().ok();
            let din = dev.default_input_config().ok();
            snap.devices.push(DeviceInfo {
                backend,
                id: id.to_string(),
                name,
                is_default_output: default_out.as_ref() == Some(&id),
                is_default_input: default_in.as_ref() == Some(&id),
                output,
                input,
                default_output_rate_hz: dout.as_ref().map(|c| c.sample_rate()),
                default_output_channels: dout.as_ref().map(|c| c.channels()),
                default_input_rate_hz: din.as_ref().map(|c| c.sample_rate()),
                default_input_channels: din.as_ref().map(|c| c.channels()),
            });
        }
    }
    snap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumeration_never_panics_and_is_serializable() {
        // Headless CI has no devices: the snapshot must still be well-formed.
        let snap = enumerate();
        let json = serde_json::to_string(&snap).unwrap();
        let back: DeviceSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back, snap);
        for d in &snap.devices {
            assert!(!d.id.is_empty());
            assert!(!d.name.is_empty());
        }
    }

    fn device(backend: AudioBackend, id: &str, default: bool, rate: Option<u32>, buffer: (u32, u32)) -> DeviceInfo {
        let range = SupportedRange {
            channels: 2,
            min_rate_hz: 44_100,
            max_rate_hz: 96_000,
            sample_format: "F32".into(),
            buffer_min: Some(buffer.0),
            buffer_max: Some(buffer.1),
            format_rank: 0,
        };
        DeviceInfo {
            backend,
            id: id.into(),
            name: id.into(),
            is_default_output: default,
            is_default_input: default,
            output: vec![range.clone()],
            input: vec![range],
            default_output_rate_hz: rate,
            default_output_channels: Some(2),
            default_input_rate_hz: rate,
            default_input_channels: Some(2),
        }
    }

    #[test]
    fn the_system_default_is_the_default_audio_systems_device_not_the_first_asio_driver() {
        // what Windows enumerates with an ASIO driver installed: CPAL lists the ASIO host
        // before WASAPI, and ASIO, which has no default device, flags its first driver. The
        // flag alone made "System default" in Settings show that driver's rates and buffer
        // sizes while the stream it opens is the WASAPI default
        let snap = DeviceSnapshot {
            hosts: vec![],
            devices: vec![
                device(AudioBackend::Asio, "asio:Focusrite USB ASIO", true, Some(48_000), (128, 128)),
                device(AudioBackend::Wasapi, "wasapi:speakers", false, Some(48_000), (480, 480)),
                device(AudioBackend::Wasapi, "wasapi:scarlett", true, Some(48_000), (480, 480)),
            ],
            default_backend: Some(AudioBackend::Wasapi),
            unscanned: vec![],
        };
        assert_eq!(snap.default_output().map(|d| d.id.as_str()), Some("wasapi:scarlett"));
        assert_eq!(snap.default_input().map(|d| d.id.as_str()), Some("wasapi:scarlett"));
        // review 6181404888: a stream without a device id opens the default audio system's
        // default device or nothing, so with no default audio system known, with none of its
        // devices listed, or with its default missing (unplugged), "System default" describes
        // no other device: its rates and buffer sizes are unknown
        let unknown = DeviceSnapshot { default_backend: None, ..snap.clone() };
        assert_eq!((unknown.default_output(), unknown.default_input()), (None, None), "no default audio system");
        let only_asio = DeviceSnapshot { devices: snap.devices[..1].to_vec(), ..snap.clone() };
        assert_eq!((only_asio.default_output(), only_asio.default_input()), (None, None), "only another system's driver");
        let unplugged = DeviceSnapshot { devices: snap.devices[..2].to_vec(), ..snap.clone() };
        assert_eq!((unplugged.default_output(), unplugged.default_input()), (None, None), "its default unplugged, another of its devices left");
        // a backend chosen explicitly still starts with its first device when it flags none
        assert_eq!(unplugged.first_output_of(AudioBackend::Wasapi).map(|d| d.id.as_str()), Some("wasapi:speakers"));
    }

    #[test]
    fn a_driver_that_reports_no_rate_while_idle_has_the_default_rate_a_stream_would_open_at() {
        // some ASIO drivers report 0 Hz until a stream runs (CPAL keeps the 0): the rate is not
        // one the device offers, so "Device default" is 48 kHz where offered, as the stream's
        // own negotiation chooses, and the buffer sizes are the device's at that rate
        let idle = device(AudioBackend::Asio, "asio:Realtek ASIO", true, Some(0), (64, 2048));
        assert_eq!(idle.default_output_rate(), Some(48_000));
        assert_eq!(idle.output_buffer_range(None), BufferRange::Range { min: 64, max: 2048 });
        let running = device(AudioBackend::Asio, "asio:x", true, Some(44_100), (64, 2048));
        assert_eq!(running.default_output_rate(), Some(44_100), "a rate the device offers is kept");
        let unknown = device(AudioBackend::Asio, "asio:y", true, None, (64, 2048));
        assert_eq!((unknown.default_output_rate(), unknown.output_buffer_range(None)), (None, BufferRange::Unknown));
    }

    #[test]
    fn device_rate_support_logic() {
        let d = DeviceInfo {
            backend: AudioBackend::Alsa,
            id: "x".into(),
            name: "x".into(),
            is_default_output: true,
            is_default_input: false,
            output: vec![SupportedRange {
                channels: 2,
                min_rate_hz: 44_100,
                max_rate_hz: 96_000,
                sample_format: "F32".into(),
                buffer_min: Some(32),
                buffer_max: Some(4096),
                format_rank: 0,
            }],
            input: vec![],
            default_output_rate_hz: Some(48_000),
            default_output_channels: Some(2),
            default_input_rate_hz: None,
            default_input_channels: None,
        };
        assert!(d.supports_output_rate(48_000, 2));
        assert!(!d.supports_output_rate(192_000, 2));
        assert!(!d.supports_output_rate(48_000, 4));
        assert_eq!(d.supported_project_rates(), vec![44_100, 48_000, 88_200, 96_000]);
        assert!(!d.supports_input());
    }

    fn out(backend: AudioBackend, id: &str, default: bool, ranges: Vec<SupportedRange>) -> DeviceInfo {
        DeviceInfo {
            backend,
            id: id.into(),
            name: id.into(),
            is_default_output: default,
            is_default_input: false,
            output: ranges,
            input: vec![],
            default_output_rate_hz: Some(48_000),
            default_output_channels: Some(2),
            default_input_rate_hz: None,
            default_input_channels: None,
        }
    }

    fn range(channels: u16, rate: u32, format: &str, rank: u8, buffer: Option<(u32, u32)>) -> SupportedRange {
        SupportedRange {
            channels,
            min_rate_hz: rate,
            max_rate_hz: rate,
            sample_format: format.into(),
            buffer_min: buffer.map(|b| b.0),
            buffer_max: buffer.map(|b| b.1),
            format_rank: rank,
        }
    }

    #[test]
    fn the_buffer_range_is_the_one_of_the_configuration_a_stream_would_open() {
        // an interface under WASAPI: mono and stereo at each rate, the period in frames differs by rate
        let d = out(
            AudioBackend::Wasapi,
            "wasapi:x",
            true,
            vec![
                range(1, 48_000, "I16", 3, Some((1, 9999))),
                range(2, 48_000, "I16", 3, Some((2, 9999))),
                range(2, 48_000, "F32", 0, Some((480, 480))),
                range(2, 44_100, "F32", 0, Some((441, 441))),
                range(8, 96_000, "F32", 0, Some((960, 960))),
            ],
        );
        assert_eq!(d.output_buffer_range(Some(48_000)), BufferRange::Range { min: 480, max: 480 }, "stereo float is what a stream opens");
        assert_eq!(d.output_buffer_range(Some(44_100)), BufferRange::Range { min: 441, max: 441 });
        assert_eq!(d.output_buffer_range(Some(96_000)), BufferRange::Range { min: 960, max: 960 }, "more than two channels when stereo is not offered");
        assert_eq!(d.output_buffer_range(None), BufferRange::Range { min: 480, max: 480 }, "the device's default rate");
        assert_eq!(d.output_buffer_range(Some(192_000)), BufferRange::Unknown, "a rate the device does not offer");
        let unknown = out(AudioBackend::Alsa, "alsa:x", true, vec![range(2, 48_000, "F32", 0, None)]);
        assert_eq!(unknown.output_buffer_range(Some(48_000)), BufferRange::Unknown);
    }

    #[test]
    fn the_same_interface_under_two_backends_stays_two_devices() {
        let snap = DeviceSnapshot {
            hosts: vec![],
            devices: vec![
                out(AudioBackend::Wasapi, "wasapi:{speakers}", false, vec![range(2, 48_000, "F32", 0, Some((480, 480)))]),
                out(AudioBackend::Wasapi, "wasapi:{scarlett}", true, vec![range(2, 48_000, "F32", 0, Some((480, 480)))]),
                out(AudioBackend::Asio, "asio:Focusrite USB ASIO", false, vec![range(2, 48_000, "I32", 1, Some((64, 64)))]),
            ],
            default_backend: Some(AudioBackend::Wasapi),
            unscanned: vec![],
        };
        assert_eq!(snap.output_backends(), vec![AudioBackend::Wasapi, AudioBackend::Asio], "the system's default backend first");
        assert_eq!(snap.first_output_of(AudioBackend::Wasapi).unwrap().id, "wasapi:{scarlett}", "the backend's default device");
        assert_eq!(snap.first_output_of(AudioBackend::Asio).unwrap().id, "asio:Focusrite USB ASIO", "ASIO has no default: its first driver");
        assert!(snap.first_output_of(AudioBackend::Jack).is_none());
        // while an ASIO stream is open its drivers cannot be listed: a refresh keeps them
        let kept = snap.refreshed(&[AudioBackend::Asio, AudioBackend::Wasapi]);
        assert_eq!(kept.devices.iter().filter(|d| d.backend == AudioBackend::Asio).count(), 1);
        assert!(kept.find("asio:Focusrite USB ASIO").is_some() && kept.find("wasapi:{scarlett}").is_some());
        assert!(AudioBackend::Asio.single_driver() && !AudioBackend::Wasapi.single_driver());
    }

    #[test]
    fn asio_drivers_are_not_loaded_at_startup_unless_asio_is_in_use() {
        use AudioBackend::{Alsa, Asio, Wasapi};
        let windows = [Wasapi, Asio];
        // someone on WASAPI (or on nothing yet): starting rawDAWg loads no ASIO driver
        assert_eq!(lazy_backends(&windows, &[None, None]), vec![Asio]);
        assert_eq!(lazy_backends(&windows, &[Some("wasapi:{scarlett}"), None]), vec![Asio]);
        // ASIO is the saved output (or input): its drivers are listed at startup
        assert_eq!(lazy_backends(&windows, &[Some("asio:Focusrite USB ASIO"), None]), vec![]);
        assert_eq!(lazy_backends(&windows, &[None, Some("asio:Focusrite USB ASIO")]), vec![]);
        // nothing is lazy where no audio system is single-driver
        assert_eq!(lazy_backends(&[Alsa], &[None]), vec![]);
        // an unscanned system is still offered, after those that have devices
        let snap = DeviceSnapshot {
            hosts: vec![],
            devices: vec![out(Wasapi, "wasapi:{scarlett}", true, vec![range(2, 48_000, "F32", 0, Some((480, 480)))])],
            default_backend: Some(Wasapi),
            unscanned: vec![Asio],
        };
        assert_eq!(snap.output_backends(), vec![Wasapi]);
        assert_eq!(snap.selectable_backends(), vec![Wasapi, Asio]);
        // scanned and found: listed like any other, no longer "unscanned"
        let driver = out(Asio, "asio:Focusrite USB ASIO", false, vec![range(2, 48_000, "I32", 1, Some((64, 64)))]);
        let found = snap.with_backend_entries(Asio, vec![], vec![driver]);
        assert!(found.unscanned.is_empty());
        assert_eq!(found.output_backends(), vec![Wasapi, Asio]);
        assert!(found.find("wasapi:{scarlett}").is_some(), "the other systems' devices are kept");
        // scanned and nothing found (driver not installed, interface unplugged): still offered,
        // so choosing it again looks again
        let none = snap.with_backend_entries(Asio, vec![], vec![]);
        assert_eq!(none.unscanned, vec![Asio]);
        assert_eq!(none.selectable_backends(), vec![Wasapi, Asio]);
        // a full rescan leaves nothing unscanned
        assert!(snap.refreshed(&[]).unscanned.is_empty());
    }

    #[test]
    fn stored_ranges_and_stream_negotiation_rank_formats_alike() {
        use cpal::SampleFormat::*;
        let order = [F32, I32, I24, I16, F64, U16];
        for w in order.windows(2) {
            assert!(crate::stream::format_rank(w[0]) < crate::stream::format_rank(w[1]), "{:?} before {:?}", w[0], w[1]);
        }
    }
}
