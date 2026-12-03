//! Control messages from UI/MIDI threads to the real-time engine.

use rawdawg_types::ChannelId;
use rawdawg_types::events::{EventSource, TimedEvent};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransportMode {
    #[default]
    Pattern,
    Song,
}

/// Bounded-size commands; none allocate when handled on the RT thread.
#[derive(Clone, Debug, PartialEq)]
pub enum EngineCommand {
    Play,
    Stop,
    Pause,
    /// Seek to an absolute project tick (applied at the next block boundary).
    SeekTick(i64),
    SetMode(TransportMode),
    SetLoopEnabled(bool),
    /// Route the live audio input (monitor queue) into a mixer channel by plan index;
    /// `None` switches monitoring off (the default).
    SetMonitor(Option<usize>),
    /// Audition a decoded asset through the master (browser preview) at a linear gain;
    /// replaces any running preview. The sender keeps its own `Arc` until the preview
    /// ended so the RT thread never drops the last reference.
    PreviewSample {
        asset: std::sync::Arc<rawdawg_sampler::SampleAsset>,
        gain: f32,
    },
    StopPreview,
    /// Live event (typing keyboard, MIDI, mouse) routed to a channel's instrument.
    /// `frame` is ignored and replaced by the block offset derived from the timestamp.
    Live {
        channel: ChannelId,
        event: TimedEvent,
    },
    /// A live event placed at a frame of the audio stream (`EngineStatus::block_start_frame`
    /// clock): sample-accurate inside its block, held when it is due later, played at once and
    /// counted as late when its frame has passed. Used for timestamped MIDI input.
    LiveAt {
        channel: ChannelId,
        event: TimedEvent,
        stream_frame: u64,
    },
    /// Release everything from a source (focus loss, device disconnect) or all: its notes
    /// sounding on every channel, its events held for later blocks and those already staged in
    /// the current one (so no note of the source starts after the panic).
    /// `EngineHandle::send` turns `Panic { source: None }` into [`Self::GlobalPanic`].
    Panic {
        source: Option<rawdawg_types::events::EventSource>,
    },
    /// A panic of every source, numbered: what [`crate::engine::EngineHandle::send`] makes of
    /// `Panic { source: None }`. Only the handle can number one ([`PanicEpoch`] has no public
    /// constructor); live input sent after it carries its number, so the engine orders the
    /// panic against the live input queue as well as against the commands queued before it,
    /// and applies each number once.
    GlobalPanic(PanicEpoch),
    /// Enable/disable the master protection limiter (explicit user choice).
    SetMasterProtection(bool),
    SetMetronome(bool),
    /// Start playing after `beats` metronome clicks (count-in); no-op while playing.
    PlayWithCountIn {
        beats: u32,
    },
    /// Start playing after `bars` bars of metronome clicks, in the meter at the playhead when
    /// the engine applies it (after any seek queued before it): one bar of 4/4 is four beats,
    /// one of 7/8 seven eighths. No-op while playing.
    PlayWithCountInBars {
        bars: u32,
    },
    /// Echo applied live events with their project frame to the record queue.
    SetRecording(bool),
    /// Parameter change for any processor instance (instruments or inserts).
    Param {
        instance: rawdawg_types::InstanceId,
        id: rawdawg_types::ParamId,
        value: f32,
    },
}

/// The number of a panic of every source ([`EngineCommand::GlobalPanic`]). Made only by
/// [`crate::engine::EngineHandle::send`], so a number on the command queue always matches the
/// numbers live input was sent under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PanicEpoch(pub(crate) u64);

/// What travels on the engine's live input queue ([`crate::engine::LiveInputSender`]). One
/// queue carries a source's events and its cancellation, so a cancellation can never overtake
/// the events sent before it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LiveInput {
    /// A timed live event: the same placement as [`EngineCommand::LiveAt`].
    Event { channel: ChannelId, event: TimedEvent, stream_frame: u64 },
    /// End everything from `source` on every channel: notes sounding, events held for a later
    /// block and events already staged in this one (see [`EngineCommand::Panic`]).
    Cancel { source: EventSource },
}

/// A live event as the engine applied it, with the project frame it landed on and the
/// transport clock at that moment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordedEvent {
    /// The playhead's project frame: where the event goes. It jumps back at a loop wrap (and a
    /// seek), so two of them do not measure a duration.
    pub frame: i64,
    /// Frames the transport has played, never set back ([`crate::EngineStatus::transport_clock`]):
    /// durations are measured on it, also across loop wraps.
    pub clock: i64,
    pub event: TimedEvent,
}

/// Rack channels whose live sustain pedals the engine follows at once (one with a pedal down
/// takes a place; more at once are not followed).
pub const LIVE_PEDAL_RACKS: usize = 32;

/// The sustain pedals live input holds down, per rack channel: per MIDI channel, the source
/// that pressed it (`None` while up).
pub type LivePedals = [Option<(rawdawg_types::ChannelId, [Option<rawdawg_types::events::EventSource>; 16])>; LIVE_PEDAL_RACKS];

/// What travels on the engine's record queue, in the order the engine made it. A recording is
/// a `Start`, its events, then an `End`: the reader opens and closes a take on these, so a take
/// is exactly what the engine recorded, whatever the reader's own Rec switch says meanwhile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Recorded {
    /// Recording started with the block that begins at this project frame and transport clock,
    /// played in this transport mode with the plan of this revision (its tempo map): the first
    /// block recorded after Rec on and Play (a count-in records nothing). The take is of this
    /// mode and tempo, whatever the toolbar and the project say by the time the reader takes it.
    ///
    Start { frame: i64, clock: i64, mode: TransportMode, revision: u64 },
    /// Right after a `Start`, one per sustain pedal held down before that block, on `rack` and
    /// MIDI `channel`, pressed by `source` (ADR 0012: one per channel; the engine follows up to
    /// [`LIVE_PEDAL_RACKS`] racks): a pedal live input holds down on the take's rack when
    /// recording starts (pressed during the count-in) is part of the take, at `frame`, the
    /// start; one the pattern holds (`EventSource::Transport`) is in the pattern, and tells the
    /// take only that the pedal was not up.
    StartPedal { frame: i64, rack: rawdawg_types::ChannelId, channel: u8, source: rawdawg_types::events::EventSource },
    /// At the recording's first loop wrap, after the events before it, one per sustain pedal
    /// live input holds down there (as the instrument keeps it: a pattern's lift counts), on
    /// `rack` and MIDI `channel`, pressed by `source`: the loop start, project `frame`, where the
    /// next pass of the take begins, and `start`, the frame the recording started at (its
    /// `Start`). A pattern replayed from its start has no pedal from the pass before (review
    /// 6178768739).
    WrapPedal { frame: i64, start: i64, rack: rawdawg_types::ChannelId, channel: u8, source: rawdawg_types::events::EventSource },
    /// A live event the engine applied while recording.
    Event(RecordedEvent),
    /// Recording stopped (Rec switched off, Stop or Pause) at this transport clock: no event
    /// before it in the queue is later, none after it belongs to the take it ends. A take ends
    /// here, where the engine stopped recording, not where the UI last looked.
    End { clock: i64 },
}
