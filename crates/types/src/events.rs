//! Immutable timed events exchanged between sequencer, input adapters and processors.
//!
//! Ordering within a block follows ARCHITECTURE.md §4: frame offset first,
//! then kind rank (reset/all-notes-off, note-off, controller/parameter,
//! note-on), then deterministic source/ID order.

use crate::params::ParamId;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Identifies where an event came from so that releases never cross sources.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub enum EventSource {
    /// Scheduled from the transport (pattern/song playback).
    Transport,
    /// Live typing keyboard.
    TypingKeyboard,
    /// Live mouse audition (piano ruler, on-screen keyboard).
    Mouse,
    /// Physical MIDI input device, identified by a small stable index.
    MidiDevice(u16),
    /// Internal preview (browser/evolution audition).
    Preview,
    /// Plugin host adapter (events supplied by an external host).
    Host,
}

/// Kinds of timed events.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum EventKind {
    /// Hard reset of the receiving processor (all voices off immediately).
    Reset,
    /// Release every voice belonging to the given source (or all when `None`).
    AllNotesOff {
        source: Option<EventSource>,
    },
    NoteOff {
        note_id: u32,
        pitch: u8,
    },
    /// Controller change, value normalized to [0,1] (MIDI 0..127 maps linearly).
    Control {
        cc: u8,
        value: f32,
    },
    /// Pitch bend in [-1, 1].
    PitchBend {
        value: f32,
    },
    /// Channel pressure (aftertouch) in [0, 1].
    ChannelPressure {
        value: f32,
    },
    /// Polyphonic pressure for one note in [0, 1].
    NotePressure {
        note_id: u32,
        value: f32,
    },
    /// Per-note expression (CLAP-style) in the given expression's documented range.
    NoteExpression {
        note_id: u32,
        expression: NoteExpression,
        value: f32,
    },
    /// Normalized parameter change ([0,1]) for a processor parameter.
    Param {
        id: ParamId,
        value: f32,
    },
    /// Parameter modulation offset added to the base value (normalized).
    ParamMod {
        id: ParamId,
        amount: f32,
    },
    NoteOn {
        note_id: u32,
        pitch: u8,
        velocity: f32,
    },
}

/// Per-note expressions with CLAP's value ranges.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum NoteExpression {
    /// Linear gain 0..4 (1 = unchanged).
    Volume,
    /// 0 = left, 0.5 = centre, 1 = right.
    Pan,
    /// Semitones, −120..120.
    Tuning,
    /// Vibrato depth 0..1.
    Vibrato,
    /// Gain 0..1 (like MIDI CC 11).
    Expression,
    /// Brightness 0..1 (0.5 neutral; like MIDI CC 74).
    Brightness,
    /// Pressure 0..1.
    Pressure,
}

impl NoteExpression {
    pub const ALL: [NoteExpression; 7] = [
        NoteExpression::Volume,
        NoteExpression::Pan,
        NoteExpression::Tuning,
        NoteExpression::Vibrato,
        NoteExpression::Expression,
        NoteExpression::Brightness,
        NoteExpression::Pressure,
    ];
}

/// Flag on a note id that means "the note at this pitch", for hosts and MIDI streams that send
/// no note ids; the low 7 bits hold the pitch.
pub const PITCH_NOTE_ID: u32 = 0x8000_0000;

/// The note id for a note known only by its pitch.
pub fn pitch_note_id(pitch: u8) -> u32 {
    u32::from(pitch & 0x7F) | PITCH_NOTE_ID
}

impl EventKind {
    /// Rank used for deterministic tie-breaking at equal frame offsets.
    pub fn rank(&self) -> u8 {
        match self {
            EventKind::Reset => 0,
            EventKind::AllNotesOff { .. } => 1,
            EventKind::NoteOff { .. } => 2,
            EventKind::Control { .. }
            | EventKind::PitchBend { .. }
            | EventKind::ChannelPressure { .. }
            | EventKind::NotePressure { .. }
            | EventKind::NoteExpression { .. }
            | EventKind::Param { .. }
            | EventKind::ParamMod { .. } => 3,
            EventKind::NoteOn { .. } => 4,
        }
    }

    pub fn is_note_on(&self) -> bool {
        matches!(self, EventKind::NoteOn { .. })
    }
    pub fn is_note_off(&self) -> bool {
        matches!(self, EventKind::NoteOff { .. })
    }
    /// Validate value ranges and finiteness.
    pub fn is_valid(&self) -> bool {
        fn unit(v: f32) -> bool {
            v.is_finite() && (0.0..=1.0).contains(&v)
        }
        match self {
            EventKind::Reset | EventKind::AllNotesOff { .. } => true,
            EventKind::NoteOff { pitch, .. } => *pitch <= 127,
            EventKind::NoteOn { pitch, velocity, .. } => *pitch <= 127 && velocity.is_finite() && *velocity > 0.0 && *velocity <= 1.0,
            EventKind::Control { cc, value } => *cc <= 127 && unit(*value),
            EventKind::PitchBend { value } => value.is_finite() && (-1.0..=1.0).contains(value),
            EventKind::ChannelPressure { value } => unit(*value),
            EventKind::NotePressure { value, .. } => unit(*value),
            EventKind::NoteExpression { value, .. } => value.is_finite(),
            EventKind::Param { value, .. } => unit(*value),
            EventKind::ParamMod { amount, .. } => amount.is_finite() && (-1.0..=1.0).contains(amount),
        }
    }
}

/// An event scheduled at a sample offset inside the current processing block.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct TimedEvent {
    /// Offset in frames from the block start; always `< frames`.
    pub frame: u32,
    pub source: EventSource,
    /// MIDI channel 0..=15.
    pub channel: u8,
    pub kind: EventKind,
}

impl TimedEvent {
    pub fn new(frame: u32, source: EventSource, channel: u8, kind: EventKind) -> Self {
        Self { frame, source, channel, kind }
    }

    pub fn note_on(frame: u32, source: EventSource, channel: u8, note_id: u32, pitch: u8, velocity: f32) -> Self {
        Self::new(frame, source, channel, EventKind::NoteOn { note_id, pitch, velocity })
    }

    pub fn note_off(frame: u32, source: EventSource, channel: u8, note_id: u32, pitch: u8) -> Self {
        Self::new(frame, source, channel, EventKind::NoteOff { note_id, pitch })
    }

    /// Deterministic total order: frame, then kind rank, then source, channel and note/param id,
    /// then (only to tell otherwise equal events apart) the kind and its values. Two events that
    /// compare equal are identical in every field.
    pub fn schedule_cmp(&self, other: &Self) -> Ordering {
        self.frame
            .cmp(&other.frame)
            .then_with(|| self.kind.rank().cmp(&other.kind.rank()))
            .then_with(|| self.source.cmp(&other.source))
            .then_with(|| self.channel.cmp(&other.channel))
            .then_with(|| self.secondary_key().cmp(&other.secondary_key()))
            .then_with(|| self.tie_key().cmp(&other.tie_key()))
    }

    /// Everything `secondary_key` leaves out: which kind it is and the bits of its values.
    fn tie_key(&self) -> (u8, u64) {
        let bits = |v: f32| u64::from(v.to_bits());
        match self.kind {
            EventKind::Reset => (0, 0),
            EventKind::AllNotesOff { source: None } => (1, 0),
            EventKind::AllNotesOff { source: Some(s) } => (
                2,
                match s {
                    EventSource::Transport => 0,
                    EventSource::TypingKeyboard => 1,
                    EventSource::Mouse => 2,
                    EventSource::MidiDevice(i) => 0x1_0000 | u64::from(i),
                    EventSource::Preview => 0x2_0000,
                    EventSource::Host => 0x3_0000,
                },
            ),
            EventKind::NoteOff { .. } => (3, 0),
            EventKind::Control { value, .. } => (4, bits(value)),
            EventKind::PitchBend { value } => (5, bits(value)),
            EventKind::ChannelPressure { value } => (6, bits(value)),
            EventKind::NotePressure { value, .. } => (7, bits(value)),
            EventKind::NoteExpression { expression, value, .. } => (8, ((expression as u64) << 32) | bits(value)),
            EventKind::Param { value, .. } => (9, bits(value)),
            EventKind::ParamMod { amount, .. } => (10, bits(amount)),
            EventKind::NoteOn { velocity, .. } => (11, bits(velocity)),
        }
    }

    fn secondary_key(&self) -> u64 {
        match self.kind {
            EventKind::NoteOn { note_id, pitch, .. } | EventKind::NoteOff { note_id, pitch } => (u64::from(pitch) << 32) | u64::from(note_id),
            EventKind::NotePressure { note_id, .. } | EventKind::NoteExpression { note_id, .. } => u64::from(note_id),
            EventKind::Control { cc, .. } => u64::from(cc),
            EventKind::Param { id, .. } | EventKind::ParamMod { id, .. } => u64::from(id.0),
            _ => 0,
        }
    }

    pub fn is_valid(&self, frames: u32) -> bool {
        self.frame < frames && self.channel <= 15 && self.kind.is_valid()
    }
}

/// Sort a block of events into schedule order (deterministic, in place).
///
/// Real-time safe: no allocation. `schedule_cmp` is a total order over every field of an event,
/// so two events it calls equal are identical, and the in-place (unstable) sort gives exactly
/// the result a stable sort would. (The standard stable sort allocates scratch space once a
/// block holds more than a handful of events.)
pub fn sort_events(events: &mut [TimedEvent]) {
    events.sort_unstable_by(TimedEvent::schedule_cmp);
}

/// Normalize a MIDI 1.0 byte triple into an [`EventKind`] (velocity-0 note-on → note-off).
/// `note_id` is assigned by the caller's note registry.
pub fn midi_message_to_kind(status: u8, data1: u8, data2: u8, note_id: u32) -> Option<EventKind> {
    // data bytes are 7-bit: mask before interpreting, so a malformed 0x80 velocity byte is a
    // note-off (velocity 0) and never a silent note-on
    let (data1, data2) = (data1 & 0x7F, data2 & 0x7F);
    match status & 0xF0 {
        0x90 if data2 == 0 => Some(EventKind::NoteOff { note_id, pitch: data1 }),
        0x90 => Some(EventKind::NoteOn { note_id, pitch: data1, velocity: f32::from(data2) / 127.0 }),
        0x80 => Some(EventKind::NoteOff { note_id, pitch: data1 & 0x7F }),
        0xB0 => Some(EventKind::Control { cc: data1 & 0x7F, value: f32::from(data2 & 0x7F) / 127.0 }),
        0xE0 => {
            let raw = (u16::from(data2 & 0x7F) << 7) | u16::from(data1 & 0x7F);
            let v = (f32::from(raw) - 8192.0) / 8192.0;
            Some(EventKind::PitchBend { value: v.clamp(-1.0, 1.0) })
        }
        0xD0 => Some(EventKind::ChannelPressure { value: f32::from(data1 & 0x7F) / 127.0 }),
        0xA0 => Some(EventKind::NotePressure { note_id, value: f32::from(data2 & 0x7F) / 127.0 }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_in_place_sort_orders_exactly_like_a_stable_sort() {
        // events that differ only in what the schedule keys leave out: the kind within a rank
        // and the values. With a stable sort their order came from their arrival; now the
        // order itself decides, and every field takes part in it.
        let src = EventSource::MidiDevice(1);
        let mut evs = Vec::new();
        for k in 0..200u32 {
            let frame = k % 7;
            evs.push(TimedEvent::new(frame, src, 0, EventKind::Control { cc: 1, value: (k % 5) as f32 / 4.0 }));
            evs.push(TimedEvent::new(frame, src, 0, EventKind::Param { id: ParamId(1), value: (k % 3) as f32 / 2.0 }));
            evs.push(TimedEvent::new(frame, src, 0, EventKind::PitchBend { value: 0.0 }));
            evs.push(TimedEvent::note_on(frame, src, 0, 3, 60, 0.25 + (k % 4) as f32 / 8.0));
            evs.push(TimedEvent::new(frame, src, 0, EventKind::AllNotesOff { source: if k % 2 == 0 { None } else { Some(src) } }));
        }
        let mut stable = evs.clone();
        stable.sort_by(TimedEvent::schedule_cmp);
        let mut reversed: Vec<TimedEvent> = evs.iter().rev().copied().collect();
        sort_events(&mut evs);
        sort_events(&mut reversed);
        assert_eq!(evs, stable, "the same order as the stable sort");
        assert_eq!(reversed, stable, "whatever the arrival order");
        for w in evs.windows(2) {
            assert!(w[0].schedule_cmp(&w[1]) != Ordering::Greater);
            if w[0].schedule_cmp(&w[1]) == Ordering::Equal {
                assert_eq!(w[0], w[1], "only identical events compare equal");
            }
        }
    }

    #[test]
    fn schedule_order_puts_offs_before_ons_at_same_frame() {
        let on = TimedEvent::note_on(10, EventSource::Transport, 0, 1, 60, 0.5);
        let off = TimedEvent::note_off(10, EventSource::Transport, 0, 2, 60);
        let cc = TimedEvent::new(10, EventSource::Transport, 0, EventKind::Control { cc: 1, value: 0.2 });
        let early_on = TimedEvent::note_on(3, EventSource::Transport, 0, 9, 72, 1.0);
        let reset = TimedEvent::new(10, EventSource::Transport, 0, EventKind::Reset);
        let mut evs = vec![on, cc, off, early_on, reset];
        sort_events(&mut evs);
        assert_eq!(evs[0], early_on);
        assert_eq!(evs[1], reset);
        assert_eq!(evs[2], off);
        assert_eq!(evs[3], cc);
        assert_eq!(evs[4], on);
    }

    #[test]
    fn same_pitch_note_ons_order_by_source_then_id() {
        let a = TimedEvent::note_on(0, EventSource::MidiDevice(1), 0, 7, 60, 0.5);
        let b = TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 9, 60, 0.5);
        let c = TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 3, 60, 0.5);
        let mut evs = vec![a, b, c];
        sort_events(&mut evs);
        assert_eq!(evs, vec![c, b, a]);
    }

    #[test]
    fn midi_velocity_zero_is_note_off() {
        assert_eq!(midi_message_to_kind(0x90, 60, 0, 5), Some(EventKind::NoteOff { note_id: 5, pitch: 60 }));
        assert!(matches!(midi_message_to_kind(0x91, 60, 127, 5), Some(EventKind::NoteOn { pitch: 60, velocity, .. }) if (velocity - 1.0).abs() < 1e-6));
        assert!(matches!(midi_message_to_kind(0xE0, 0x00, 0x40, 0), Some(EventKind::PitchBend { value }) if value.abs() < 1e-6));
        assert!(matches!(midi_message_to_kind(0xE0, 0x7F, 0x7F, 0), Some(EventKind::PitchBend { value }) if (value - 1.0).abs() < 1e-3));
        assert!(matches!(midi_message_to_kind(0xE0, 0x00, 0x00, 0), Some(EventKind::PitchBend { value }) if (value + 1.0).abs() < 1e-6));
        assert_eq!(midi_message_to_kind(0xF8, 0, 0, 0), None);
        // fuzz regression: a velocity byte with the high bit set masks to 0 → note-off
        assert_eq!(midi_message_to_kind(0x90, 0x80, 0x80, 3), Some(EventKind::NoteOff { note_id: 3, pitch: 0 }));
    }

    #[test]
    fn validation_rejects_out_of_range() {
        assert!(!TimedEvent::note_on(0, EventSource::Transport, 16, 0, 60, 0.5).is_valid(64));
        assert!(!TimedEvent::note_on(64, EventSource::Transport, 0, 0, 60, 0.5).is_valid(64));
        assert!(!TimedEvent::note_on(0, EventSource::Transport, 0, 0, 60, 0.0).is_valid(64));
        assert!(!TimedEvent::note_on(0, EventSource::Transport, 0, 0, 128, 0.5).is_valid(64));
        assert!(!TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(1), value: f32::NAN }).is_valid(64));
        assert!(TimedEvent::note_on(63, EventSource::Transport, 15, 0, 127, 1.0).is_valid(64));
    }
}
