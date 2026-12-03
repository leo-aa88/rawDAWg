//! Live note/controller recording (IO-03): collects events the engine actually
//! applied (with their project frames) into a take, maps frames to pattern
//! ticks through the capture tempo map, and turns the take into notes and
//! controller events. Raw timing is preserved; quantization is a separate,
//! explicit step.

use crate::commands::RecordedEvent;
use rawdawg_project::{ControllerEvent, ControllerKind, Note};
use rawdawg_transport::TempoMap;
use rawdawg_types::events::{EventKind, EventSource};
use rawdawg_types::units::{SampleRate, Tick};
use rawdawg_types::{ChannelId, ControllerEventId, NoteId, PatternId};
use std::collections::HashMap;

/// A note held in a take: its frame, its transport clock, pitch, velocity and MIDI channel.
type HeldNote = (i64, i64, u8, f32, u8);

/// A recording in progress.
#[derive(Debug)]
pub struct Take {
    pub pattern: PatternId,
    pub channel: ChannelId,
    /// Pattern length in ticks (recording wraps inside it in pattern mode).
    pub length_ticks: i64,
    /// Song mode: the bar where recording started. Ticks stay absolute while the take records
    /// (a loop can bring the playhead back before this bar); [`Self::song_origin`] makes them
    /// relative to the clip's start when the take is committed.
    pub origin_tick: i64,
    pub wrap: bool,
    tempo: TempoMap,
    rate: SampleRate,
    /// Latency compensation subtracted from every event (frames).
    offset_frames: i64,
    /// Notes held, by (source, note id).
    open: HashMap<(EventSource, u32), HeldNote>,
    pub notes: Vec<Note>,
    pub controllers: Vec<ControllerEvent>,
    pub late_events: u32,
    /// The sustain pedal of each MIDI channel as the instruments keep it (one per channel, ADR
    /// 0012): the source that pressed it, `None` while it is up.
    pedals: [Option<EventSource>; 16],
    /// The pedal-downs [`Self::start_pedal`] put first in `controllers`, then those
    /// [`Self::wrap_pedal`] put after them: they do not choose a Song clip's start, never sit
    /// before it, and alone are no take.
    start_pedals: usize,
    wrap_pedals: usize,
    /// The MIDI channels (one bit each) whose pedal was down when the take started, whoever
    /// held it (the pattern's too): elsewhere it started up.
    start_held: u16,
}

impl Take {
    #[allow(clippy::too_many_arguments, reason = "constructor mirrors the take's fields")]
    pub fn new(pattern: PatternId, channel: ChannelId, length_ticks: i64, origin_tick: i64, wrap: bool, tempo: TempoMap, rate: SampleRate, offset_ms: f32) -> Self {
        let offset_frames = (offset_ms as f64 * rate.as_f64() / 1000.0).round() as i64;
        Self {
            pattern,
            channel,
            length_ticks: length_ticks.max(1),
            origin_tick,
            wrap,
            tempo,
            rate,
            offset_frames,
            open: HashMap::new(),
            notes: Vec::new(),
            controllers: Vec::new(),
            late_events: 0,
            pedals: [None; 16],
            start_pedals: 0,
            wrap_pedals: 0,
            start_held: 0,
        }
    }

    /// The tick a performed frame is saved at: on the sample-rounded timeline the schedule
    /// replays (`TempoMap::tick_at_frame`), so it replays on the frame it was played on.
    fn tick_of(&self, frame: i64) -> i64 {
        let t = self.tick_of_unwrapped(frame);
        if self.wrap { t.rem_euclid(self.length_ticks) } else { t.max(0) }
    }

    /// A sustain pedal live input held down on `rack`'s MIDI `channel` when the take started at
    /// project `frame` (pressed before recording, during the count-in for example), pressed by
    /// `source` ([`crate::Recorded::StartPedal`]): on the take's own rack (each rack's
    /// instrument has its pedal) it is recorded as a pedal-down at the start, with who pressed
    /// it, so the notes it holds are held in replay too (review 6177186418). On the take's
    /// timeline, moved by the latency offset as every event after it is, so none of them can
    /// come before it (review 6178142049); before any of them in its tick. It does not choose a
    /// Song clip's start ([`Self::song_origin`]). Only before the take's first event.
    pub fn start_pedal(&mut self, frame: i64, rack: ChannelId, channel: u8, source: EventSource) {
        if rack != self.channel || self.start_pedals != self.controllers.len() || !self.notes.is_empty() || !self.open.is_empty() {
            return;
        }
        let ch = channel.min(15);
        self.start_held |= 1 << ch;
        // the pattern's own pedal is in the pattern: only known to be down
        if source == EventSource::Transport {
            return;
        }
        let tick = self.tick_of(frame);
        self.pedals[usize::from(ch)] = Some(source);
        self.controllers.push(ControllerEvent { id: ControllerEventId::new(), tick: Tick(tick), channel: ch, kind: ControllerKind::Cc { cc: 64, value: 1.0 } });
        self.start_pedals += 1;
    }

    /// A sustain pedal live input held down on `rack`'s MIDI `channel` at the recording's first
    /// loop wrap ([`crate::Recorded::WrapPedal`]): `frame` is the loop's
    /// start, `start` the recording's start frame. The pass after the wrap heard it down from
    /// its start, but the committed pattern (or Song clip) played from its start has no pedal
    /// from the pass before: on the take's own rack it is recorded as a pedal-down at the loop
    /// start, before every event of the take in that tick, so the notes the pass played there
    /// are held in replay too (review 6178768739). Only where the take's first pass did not
    /// play (the loop start before the take's start): where both passes played, the first one
    /// is kept. Where the first pass started with the pedal up (nobody held it), a pedal-up at
    /// the take's start, before its events there, keeps that pass unheld (independent review
    /// of 6178768739: the pedal-down from the loop start held it).
    pub fn wrap_pedal(&mut self, frame: i64, start: i64, rack: ChannelId, channel: u8) {
        let (tick, start_tick) = (self.tick_of(frame), self.tick_of(start));
        if rack != self.channel || tick >= start_tick {
            return;
        }
        let ch = channel.min(15);
        let pedal = |tick, value| ControllerEvent { id: ControllerEventId::new(), tick: Tick(tick), channel: ch, kind: ControllerKind::Cc { cc: 64, value } };
        self.controllers.insert(self.start_pedals + self.wrap_pedals, pedal(tick, 1.0));
        self.wrap_pedals += 1;
        if self.start_held & (1 << ch) == 0 {
            self.start_held |= 1 << ch;
            self.controllers.insert(self.start_pedals + self.wrap_pedals, pedal(start_tick, 0.0));
            self.wrap_pedals += 1;
        }
    }

    /// Feed one applied event. Returns true when it changed the take.
    pub fn push(&mut self, ev: RecordedEvent) -> bool {
        let frame = ev.frame;
        let e = ev.event;
        // mouse/preview auditions are not performances
        if matches!(e.source, EventSource::Mouse | EventSource::Preview) {
            return false;
        }
        match e.kind {
            EventKind::NoteOn { note_id, pitch, velocity } => {
                self.open.insert((e.source, note_id), (frame, ev.clock, pitch, velocity, e.channel));
                true
            }
            EventKind::NoteOff { note_id, pitch } => {
                let key = (e.source, note_id);
                let Some((on_frame, on_clock, on_pitch, velocity, channel)) = self.open.remove(&key) else { return false };
                // the note-on pitch is authoritative (a note-off always targets the id)
                let _ = pitch;
                self.close(on_frame, on_clock, ev.clock, on_pitch, velocity, channel);
                true
            }
            EventKind::AllNotesOff { source } => {
                let keys: Vec<_> = self.open.keys().filter(|(s, _)| source.is_none_or(|src| src == *s)).copied().collect();
                for k in keys {
                    if let Some((on_frame, on_clock, pitch, velocity, channel)) = self.open.remove(&k) {
                        self.close(on_frame, on_clock, ev.clock, pitch, velocity, channel);
                    }
                }
                // the engine's cancellation lifts the pedals the source pressed in the instruments
                // too: the take keeps that lift as a pedal-up, or its pedal-down would hold the
                // notes played after it in replay (review 6164276117). A take records only live
                // sources: a cancellation of every source lifts all the pedals it saw pressed
                for ch in 0..16u8 {
                    if self.pedals[usize::from(ch)].is_some_and(|by| source.is_none_or(|s| s == by)) {
                        self.pedals[usize::from(ch)] = None;
                        self.controller(frame, ch, ControllerKind::Cc { cc: 64, value: 0.0 });
                    }
                }
                !self.open.is_empty()
            }
            // All Notes Off (CC 123) is a note off for each note this source holds on that MIDI
            // channel (MIDI 1.0): they end here, as the instrument ended them (a recorded pedal
            // holds them in playback as it held them live). The message itself is not kept: a
            // take replays with one source, so it would also end the notes another device played
            // on that channel, which it never addressed (review 6163609630)
            EventKind::Control { cc: 123, .. } => {
                let keys: Vec<_> = self.open.iter().filter(|(k, n)| k.0 == e.source && n.4 == e.channel).map(|(k, _)| *k).collect();
                for k in &keys {
                    if let Some((on_frame, on_clock, pitch, velocity, channel)) = self.open.remove(k) {
                        self.close(on_frame, on_clock, ev.clock, pitch, velocity, channel);
                    }
                }
                !keys.is_empty()
            }
            // the sustain pedal, one per MIDI channel as the instruments keep it (ADR 0012; a
            // Reset All Controllers lifts it): kept as played, with who pressed it
            EventKind::Control { cc: cc @ (64 | 121), value } => {
                self.pedals[usize::from(e.channel.min(15))] = (cc == 64 && value >= 0.5).then_some(e.source);
                self.controller(frame, e.channel, ControllerKind::Cc { cc, value })
            }
            EventKind::Control { cc, value } => self.controller(frame, e.channel, ControllerKind::Cc { cc, value }),
            EventKind::PitchBend { value } => self.controller(frame, e.channel, ControllerKind::PitchBend { value }),
            EventKind::ChannelPressure { value } => self.controller(frame, e.channel, ControllerKind::ChannelPressure { value }),
            _ => false,
        }
    }

    fn controller(&mut self, frame: i64, channel: u8, kind: ControllerKind) -> bool {
        let tick = self.tick_of(frame);
        // a sustain pedal the live route also lifted on a channel selected before reaches the
        // take twice (every channel's live events are recorded): the pedal is a level, so the
        // value it already has at this tick changes nothing and is kept once. Only the latest
        // event that set the pedal counts: down, up, down within one tick keeps all three, and
        // a Reset All Controllers (CC 121) lifts it, so a press after one is kept
        if matches!(kind, ControllerKind::Cc { cc: 64, .. })
            && self
                .controllers
                .iter()
                .rev()
                .take_while(|c| c.tick.0 == tick)
                .find(|c| c.channel == channel.min(15) && matches!(c.kind, ControllerKind::Cc { cc: 64 | 121, .. }))
                .is_some_and(|c| c.kind == kind)
        {
            return false;
        }
        self.controllers.push(ControllerEvent { id: ControllerEventId::new(), tick: Tick(tick), channel: channel.min(15), kind });
        true
    }

    /// A note that began at `on_frame` (transport clock `on_clock`) and ended at clock
    /// `off_clock` (the playhead's frames jump back at a loop wrap; the clock does not).
    fn close(&mut self, on_frame: i64, on_clock: i64, off_clock: i64, pitch: u8, velocity: f32, channel: u8) {
        let ch = channel.min(15);
        let on_tick = self.tick_of(on_frame);
        let dur = self.duration(on_frame, off_clock - on_clock);
        self.notes.push(Note { id: NoteId::new(), tick: Tick(on_tick), duration_ticks: Tick(dur), pitch, velocity: velocity.clamp(0.01, 1.0), channel: ch });
    }

    /// The length in ticks of a note that began at `on_frame` and lasted `held` frames of the
    /// transport clock.
    fn duration(&self, on_frame: i64, held: i64) -> i64 {
        let on_tick = self.tick_of(on_frame);
        let raw_dur = (self.tick_of_unwrapped(on_frame + held.max(0)) - self.tick_of_unwrapped(on_frame)).max(1);
        // a note reaching past the pattern end is truncated there (the loop retriggers it)
        if self.wrap { raw_dur.min(self.length_ticks - on_tick).max(1) } else { raw_dur }
    }

    fn tick_of_unwrapped(&self, frame: i64) -> i64 {
        self.tempo.tick_at_frame((frame - self.offset_frames).max(0), self.rate).0
    }

    /// Notes still held, as (tick, pitch) for display.
    pub fn open_notes(&self) -> Vec<(i64, u8)> {
        self.open.values().map(|(f, _, p, _, _)| (self.tick_of(*f), *p)).collect()
    }

    /// Close everything still open at transport clock `clock` (recording stopped; the
    /// clock the engine published with its last block, [`crate::EngineStatus::transport_clock`]).
    pub fn finish(&mut self, clock: i64) {
        let keys: Vec<_> = self.open.keys().copied().collect();
        for k in keys {
            if let Some((on_frame, on_clock, pitch, velocity, channel)) = self.open.remove(&k) {
                self.close(on_frame, on_clock, clock, pitch, velocity, channel);
            }
        }
    }

    /// Song mode, once finished: make the take's ticks relative to the start of the clip that
    /// will hold it, and return that start. It is the bar where recording started, or the
    /// earlier bar of its earliest event (played after a loop wrap back before it): no event
    /// is moved. `bar` is the bar length in ticks.
    pub fn song_origin(&mut self, bar: i64) -> i64 {
        let bar = bar.max(1);
        // what was played chooses the start; the pedals held when the take started do not (the
        // latency offset would move the clip a bar earlier for them), and are kept at or after
        // it: before every played event all the same
        let held = self.start_pedals + self.wrap_pedals;
        let played = self.notes.iter().map(|n| n.tick.0).chain(self.controllers[held..].iter().map(|c| c.tick.0));
        let earliest = played.min().unwrap_or(self.origin_tick);
        let origin = self.origin_tick.min(earliest.div_euclid(bar) * bar);
        for n in &mut self.notes {
            n.tick.0 -= origin;
        }
        for (i, c) in self.controllers.iter_mut().enumerate() {
            c.tick.0 -= origin;
            if i < held {
                c.tick.0 = c.tick.0.max(0);
            }
        }
        self.origin_tick = origin;
        origin
    }

    /// Nothing was played: the pedals held when it started (or at its first wrap) alone are no
    /// take (independent review of 6178142049: such a take added a pedal-down nothing lifted).
    pub fn is_empty(&self) -> bool {
        self.notes.is_empty() && self.controllers.len() == self.start_pedals + self.wrap_pedals && self.open.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawdawg_types::events::TimedEvent;
    use rawdawg_types::units::UsPerQuarter;

    fn take(wrap: bool, offset_ms: f32) -> Take {
        Take::new(PatternId::new(), ChannelId::new(), 3840, 0, wrap, TempoMap::constant(UsPerQuarter(500_000)), SampleRate(48_000), offset_ms)
    }
    fn on(frame: i64, id: u32, pitch: u8) -> RecordedEvent {
        RecordedEvent { frame, clock: frame, event: TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, id, pitch, 0.9) }
    }
    fn off(frame: i64, id: u32, pitch: u8) -> RecordedEvent {
        RecordedEvent { frame, clock: frame, event: TimedEvent::note_off(0, EventSource::MidiDevice(0), 0, id, pitch) }
    }

    #[test]
    fn frames_map_to_ticks_through_the_tempo_map_and_raw_timing_is_kept() {
        let mut t = take(false, 0.0);
        // 120 BPM: 24 000 frames per beat (960 ticks) → 25 frames per tick
        t.push(on(24_000 + 250, 1, 60));
        t.push(off(24_000 + 250 + 12_000, 1, 60));
        assert_eq!(t.notes.len(), 1);
        assert_eq!(t.notes[0].tick.0, 970, "off-grid timing preserved (not snapped)");
        assert_eq!(t.notes[0].duration_ticks.0, 480);
        assert_eq!(t.notes[0].pitch, 60);
    }

    #[test]
    fn a_song_take_starts_at_its_start_bar_or_the_earlier_bar_of_its_earliest_event() {
        let song = |origin: i64| Take::new(PatternId::new(), ChannelId::new(), i64::MAX / 4, origin, false, TempoMap::constant(UsPerQuarter(500_000)), SampleRate(48_000), 0.0);
        // started in bar 3 (tick 7 680), played in bar 4: the clip starts at bar 3, as before
        let mut t = song(7680);
        t.push(on(25 * 12_000, 1, 60));
        t.push(off(25 * 12_480, 1, 60));
        assert_eq!(t.song_origin(3840), 7680);
        assert_eq!((t.notes[0].tick.0, t.notes[0].duration_ticks.0), (12_000 - 7680, 480));
        // a loop brought the playhead back to bar 2: nothing is clamped onto bar 3
        let mut t = song(7680);
        t.push(on(25 * 8_000, 1, 60));
        t.push(off(25 * 8_100, 1, 60));
        t.push(on(25 * 3_900, 2, 62));
        t.push(off(25 * 4_000, 2, 62));
        assert_eq!(t.song_origin(3840), 3840);
        let ticks: Vec<_> = t.notes.iter().map(|n| n.tick.0 + 3840).collect();
        assert_eq!(ticks, [8_000, 3_900], "each note where it sounded");
    }

    #[test]
    fn pattern_mode_wraps_at_the_loop_and_truncates_crossing_notes() {
        let mut t = take(true, 0.0);
        // one bar = 96 000 frames; a note starting in the second pass at beat 1 lands at tick 0..
        t.push(on(96_000 + 24_000, 1, 64));
        t.push(off(96_000 + 36_000, 1, 64));
        assert_eq!(t.notes[0].tick.0, 960);
        assert_eq!(t.notes[0].duration_ticks.0, 480);
        // a note crossing the loop end is cut at the end of the pattern
        t.push(on(90_000, 2, 67));
        t.push(off(100_000, 2, 67));
        assert_eq!(t.notes[1].tick.0, 3600);
        assert_eq!(t.notes[1].duration_ticks.0, 240);
    }

    #[test]
    fn a_note_held_across_the_loop_wrap_is_measured_on_the_transport_clock() {
        // the engine's frames are the playhead's: back to 0 at the wrap of a one-bar loop
        // (96 000 frames); its clock goes on. Measured on the frames, a note held across the
        // wrap came out one tick long, from a note-off or from the end of the take alike
        let ev = |frame: i64, clock: i64, event: TimedEvent| RecordedEvent { frame, clock, event };
        let src = EventSource::MidiDevice(0);
        let mut t = take(true, 0.0);
        t.push(ev(90_000, 90_000, TimedEvent::note_on(0, src, 0, 1, 60, 0.9)));
        t.push(ev(4_000, 100_000, TimedEvent::note_off(0, src, 0, 1, 60)));
        assert_eq!((t.notes[0].tick.0, t.notes[0].duration_ticks.0), (3600, 240), "cut at the pattern end, as a note reaching past it");
        // held for more than a whole pass: still cut at the pattern end (the playhead's frames
        // would have measured 24 000 frames)
        t.push(ev(24_000, 120_000, TimedEvent::note_on(0, src, 0, 2, 62, 0.9)));
        t.push(ev(48_000, 240_000, TimedEvent::note_off(0, src, 0, 2, 62)));
        assert_eq!((t.notes[1].tick.0, t.notes[1].duration_ticks.0), (960, 2880));
        // a take that ends just after a wrap (audio stopped or reopened) ends on the clock too
        t.push(ev(90_000, 300_000, TimedEvent::note_on(0, src, 0, 3, 64, 0.9)));
        t.finish(310_000);
        assert_eq!((t.notes[2].tick.0, t.notes[2].duration_ticks.0), (3600, 240));
        // a song take (no wrap) keeps the whole duration the clock measured
        let mut t = take(false, 0.0);
        t.push(ev(90_000, 90_000, TimedEvent::note_on(0, src, 0, 1, 60, 0.9)));
        t.push(ev(4_000, 100_000, TimedEvent::note_off(0, src, 0, 1, 60)));
        assert_eq!(t.notes[0].duration_ticks.0, 400);
    }

    #[test]
    fn offset_compensation_and_finish_close_open_notes() {
        let mut t = take(false, 10.0); // 10 ms = 480 frames earlier
        t.push(on(24_000 + 480, 1, 60));
        assert_eq!(t.open_notes(), vec![(960, 60)]);
        t.finish(24_000 + 480 + 2_400);
        assert_eq!(t.notes[0].tick.0, 960);
        assert_eq!(t.notes[0].duration_ticks.0, 96);
        assert!(t.open_notes().is_empty());
        // controllers are kept as raw events
        let mut t = take(false, 0.0);
        t.push(RecordedEvent { frame: 1_000, clock: 1_000, event: TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Control { cc: 1, value: 0.5 }) });
        t.push(RecordedEvent { frame: 2_000, clock: 2_000, event: TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::PitchBend { value: -0.25 }) });
        assert_eq!(t.controllers.len(), 2);
        assert_eq!(t.controllers[0].tick.0, 40);
        assert!(matches!(t.controllers[1].kind, ControllerKind::PitchBend { value } if (value + 0.25).abs() < 1e-6));
    }

    #[test]
    fn all_notes_off_ends_the_notes_its_source_holds_on_its_channel() {
        // MIDI 1.0: All Notes Off (CC 123) is a note off for every note on its channel. The take
        // kept them open until the keys came up, longer than they sounded. A device holds notes on
        // channels 0 and 1, another device one on channel 0; CC 123 from the first on channel 0
        // ends only its note there. The message is not kept (a take replays with one source: it
        // would end the other device's note too, review 6163609630)
        let mut t = take(false, 0.0);
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let ev = |frame: i64, event: TimedEvent| RecordedEvent { frame, clock: frame, event };
        t.push(ev(0, TimedEvent::note_on(0, a, 0, 1, 60, 0.9)));
        t.push(ev(0, TimedEvent::note_on(0, a, 1, 2, 64, 0.9)));
        t.push(ev(0, TimedEvent::note_on(0, b, 0, 3, 67, 0.9)));
        t.push(ev(2_400, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 })));
        assert_eq!(t.notes.iter().map(|n| (n.pitch, n.duration_ticks.0)).collect::<Vec<_>>(), vec![(60, 96)]);
        let mut open: Vec<_> = t.open_notes().into_iter().map(|(_, p)| p).collect();
        open.sort();
        assert_eq!(open, vec![64, 67]);
        assert!(t.controllers.is_empty(), "not kept: {:?}", t.controllers);
        // the key coming up later changes nothing
        assert!(!t.push(ev(4_800, TimedEvent::note_off(0, a, 0, 1, 60))));
        assert_eq!(t.notes.len(), 1);
    }

    #[test]
    fn a_sustain_pedal_level_repeated_at_one_tick_is_kept_once() {
        // independent review of 6163609630: the live route lifts a pedal on the channel it went
        // down on and on the selected one; the recorder sees both and kept two pedal-ups
        let mut t = take(false, 0.0);
        let src = EventSource::MidiDevice(0);
        let cc = |cc, value| TimedEvent::new(0, src, 0, EventKind::Control { cc, value });
        let ev = |frame: i64, event: TimedEvent| RecordedEvent { frame, clock: frame, event };
        t.push(ev(1_000, cc(64, 1.0)));
        t.push(ev(2_000, cc(64, 0.0)));
        assert!(!t.push(ev(2_000, cc(64, 0.0))), "the same level at the same tick: once");
        t.push(ev(2_000, cc(1, 0.5)));
        t.push(ev(2_000, cc(1, 0.5)));
        t.push(ev(3_000, cc(64, 0.0)));
        // down, up, down within one tick: every change kept, the pedal ends down
        t.push(ev(4_000, cc(64, 1.0)));
        t.push(ev(4_001, cc(64, 0.0)));
        t.push(ev(4_002, cc(64, 1.0)));
        // down, Reset All Controllers (which lifts it), down within one tick (review
        // 6163823108): the press after the reset is kept, the pedal ends down
        t.push(ev(5_000, cc(64, 1.0)));
        t.push(ev(5_001, cc(121, 0.0)));
        t.push(ev(5_002, cc(64, 1.0)));
        let kept: Vec<_> = t.controllers.iter().map(|c| (c.tick.0, c.kind)).collect();
        let k = |cc, value| ControllerKind::Cc { cc, value };
        assert_eq!(
            kept,
            vec![
                (40, k(64, 1.0)),
                (80, k(64, 0.0)),
                (80, k(1, 0.5)),
                (80, k(1, 0.5)),
                (120, k(64, 0.0)),
                (160, k(64, 1.0)),
                (160, k(64, 0.0)),
                (160, k(64, 1.0)),
                (200, k(64, 1.0)),
                (200, k(121, 0.0)),
                (200, k(64, 1.0))
            ],
            "other controllers and later pedals as played"
        );
    }

    #[test]
    fn the_take_keeps_the_pedal_as_played_and_a_cancellation_lifts_the_pedal_its_device_pressed() {
        // ADR 0012: one pedal per MIDI channel, whoever presses it, live and in replay, so the
        // take keeps the pedal as played. The engine's cancellation of a device lifts the
        // pedal it pressed (review 6164276117); a pedal another device pressed after it, or on
        // another channel, stays (review 6164383209)
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let ev = |frame: i64, event: TimedEvent| RecordedEvent { frame, clock: frame, event };
        let cc = |src, ch, cc, value| TimedEvent::new(0, src, ch, EventKind::Control { cc, value });
        let cancel = |src| TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) });
        let k = |cc, value| ControllerKind::Cc { cc, value };
        let mut t = take(false, 0.0);
        t.push(ev(0, cc(b, 0, 64, 1.0)));
        t.push(ev(1_000, cc(a, 0, 64, 1.0)));
        t.push(ev(2_000, TimedEvent::note_on(0, a, 0, 1, 60, 0.9)));
        t.push(ev(3_000, TimedEvent::note_off(0, a, 0, 1, 60)));
        // B is cancelled: A pressed the pedal last, it stays down
        t.push(ev(4_000, cancel(b)));
        t.push(ev(5_000, cc(b, 1, 64, 1.0)));
        // A is cancelled: its pedal on channel 0 lifts, B's on channel 1 stays
        t.push(ev(6_000, cancel(a)));
        // a pedal already lifted is not lifted again
        t.push(ev(7_000, cc(b, 1, 121, 0.0)));
        t.push(ev(8_000, cancel(b)));
        t.finish(10_000);
        assert_eq!(t.notes.iter().map(|n| (n.tick.0, n.duration_ticks.0)).collect::<Vec<_>>(), vec![(80, 40)], "the note as played");
        assert_eq!(
            t.controllers.iter().map(|c| (c.tick.0, c.channel, c.kind)).collect::<Vec<_>>(),
            vec![(0, 0, k(64, 1.0)), (40, 0, k(64, 1.0)), (200, 1, k(64, 1.0)), (240, 0, k(64, 0.0)), (280, 1, k(121, 0.0))],
        );
    }

    #[test]
    fn a_take_starts_with_the_pedals_held_on_its_rack_at_its_start_tick() {
        // review 6177186418 and its independent review: a pedal live input holds down when
        // recording starts is recorded at the take's start, only from the take's own rack
        // channel (each rack's instrument has its pedal); on the take's timeline (review
        // 6178142049; a Song clip's start is not chosen by it, see the next test)
        let a = EventSource::MidiDevice(0);
        let mut t = take(false, 10.0);
        let other = ChannelId::new();
        t.start_pedal(96_000, other, 2, a);
        assert!(t.controllers.is_empty(), "another rack's pedal");
        t.start_pedal(96_000, t.channel, 2, a);
        assert!(t.is_empty(), "the pedals held when it started alone are no take");
        // on the take's timeline: 10 ms (480 frames, 19.2 ticks) before the start, as every
        // event after it (review 6178142049)
        assert_eq!(
            t.controllers.iter().map(|c| (c.tick.0, c.channel, c.kind)).collect::<Vec<_>>(),
            vec![(3820, 2, ControllerKind::Cc { cc: 64, value: 1.0 })],
            "at the start, on the take's timeline"
        );
        // the take knows who pressed it: that device's cancellation lifts it
        t.push(RecordedEvent { frame: 100_000, clock: 100_000, event: TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) }) });
        assert!(matches!(t.controllers.last().map(|c| (c.channel, c.kind)), Some((2, ControllerKind::Cc { cc: 64, value })) if value == 0.0));
    }

    #[test]
    fn a_take_start_pedal_comes_before_every_event_the_offset_moves() {
        // review 6178142049: the start pedal sat at the start tick while the events after it
        // are moved earlier by the latency offset, so a pedal-up 10 ms after the start, with a
        // 25 ms offset, sorted before the pedal-down and the pedal held the later notes. On the
        // same timeline now; in a Song take it does not choose the clip's start, and is never
        // before it
        let a = EventSource::MidiDevice(0);
        let cc = |value| TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value });
        let mut t = take(false, 25.0);
        t.start_pedal(96_000, t.channel, 0, a);
        t.push(RecordedEvent { frame: 96_000 + 480, clock: 96_000 + 480, event: cc(0.0) });
        let mut by_tick: Vec<(i64, ControllerKind)> = t.controllers.iter().map(|c| (c.tick.0, c.kind)).collect();
        by_tick.sort_by_key(|(tick, _)| *tick);
        assert_eq!(
            by_tick.iter().map(|(_, k)| *k).collect::<Vec<_>>(),
            vec![ControllerKind::Cc { cc: 64, value: 1.0 }, ControllerKind::Cc { cc: 64, value: 0.0 }],
            "down, then up: {by_tick:?}"
        );
        // a Song take starting on a bar line (96 000 frames, tick 3 840 at 120 BPM), its first
        // played event after the offset: the clip starts on that bar, the pedal at its start
        let mut t = take(false, 25.0);
        t.start_pedal(96_000, t.channel, 0, a);
        t.push(RecordedEvent { frame: 96_000 + 4_800, clock: 96_000 + 4_800, event: TimedEvent::note_on(0, a, 0, 1, 60, 0.9) });
        t.push(RecordedEvent { frame: 96_000 + 9_600, clock: 96_000 + 9_600, event: TimedEvent::note_off(0, a, 0, 1, 60) });
        t.origin_tick = 3_840;
        assert_eq!(t.song_origin(3_840), 3_840, "the start pedal does not move the clip a bar earlier");
        assert_eq!(t.controllers[0].tick.0, 0, "at the clip's start");
        assert!(t.controllers[1..].iter().all(|c| c.tick.0 >= 0) && t.notes[0].tick.0 > 0);
    }

    #[test]
    fn a_pedal_held_at_the_first_wrap_is_down_from_the_loop_start_for_the_pass_after_it() {
        // review 6178768739: a 3 840-tick pattern, the live pedal held when Rec starts at tick
        // 3 700, the loop wraps, a note at tick 100..200, the pedal lifted at 700. Live the note
        // is held until 700; the take kept down at 3 700 and up at 700, so the pattern played
        // from tick 0 released it at 200. The pedal held at the wrap is down from tick 0, before
        // every event of the take there
        let a = EventSource::MidiDevice(0);
        let k = |value| ControllerKind::Cc { cc: 64, value };
        let mut t = take(true, 0.0);
        let start = 92_500;
        t.start_pedal(start, t.channel, 0, a);
        t.wrap_pedal(0, start, ChannelId::new(), 0);
        assert_eq!(t.controllers.len(), 1, "another rack's pedal");
        t.wrap_pedal(0, start, t.channel, 0);
        assert!(t.is_empty(), "the pedals held at the start and the wrap alone are no take");
        // the pass after the wrap: its frames are the playhead's again, its clock goes on
        t.push(RecordedEvent { frame: 2_500, clock: 6_000, event: TimedEvent::note_on(0, a, 0, 1, 60, 0.9) });
        t.push(RecordedEvent { frame: 5_000, clock: 8_500, event: TimedEvent::note_off(0, a, 0, 1, 60) });
        t.push(RecordedEvent { frame: 17_500, clock: 21_000, event: TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 0.0 }) });
        assert!(!t.is_empty());
        // as the committed lane keeps them: sorted by tick, the take's order within one
        let mut lane: Vec<(i64, ControllerKind)> = t.controllers.iter().map(|c| (c.tick.0, c.kind)).collect();
        lane.sort_by_key(|(tick, _)| *tick);
        assert_eq!(lane, vec![(0, k(1.0)), (700, k(0.0)), (3_700, k(1.0))], "down from tick 0");
        assert_eq!(t.notes.iter().map(|n| (n.tick.0, n.duration_ticks.0)).collect::<Vec<_>>(), vec![(100, 100)]);
        // before the pass's own events in that tick: a lift on the wrap's first frame lifts it
        let mut t = take(true, 0.0);
        t.push(RecordedEvent { frame: start, clock: 0, event: TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 1.0 }) });
        t.push(RecordedEvent { frame: 0, clock: 3_500, event: TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 0.0 }) });
        t.wrap_pedal(0, start, t.channel, 0);
        let mut lane: Vec<(i64, ControllerKind)> = t.controllers.iter().map(|c| (c.tick.0, c.kind)).collect();
        lane.sort_by_key(|(tick, _)| *tick);
        // (started up, pressed on its first frame: up at the start, then the press played there)
        assert_eq!(lane, vec![(0, k(1.0)), (0, k(0.0)), (3_700, k(0.0)), (3_700, k(1.0))], "the lift played on the wrap's first frame comes after it");
        // the first pass started with the pedal up (independent review of 6178768739): Rec at
        // tick 2 000, a short note at 2 100, the pedal pressed at 3 000 and held across the
        // wrap. The pedal-down from tick 0 must not hold that note: up again at the take's start
        let mut t = take(true, 0.0);
        let start = 50_000;
        t.push(RecordedEvent { frame: 52_500, clock: 2_500, event: TimedEvent::note_on(0, a, 0, 1, 60, 0.9) });
        t.push(RecordedEvent { frame: 55_000, clock: 5_000, event: TimedEvent::note_off(0, a, 0, 1, 60) });
        t.push(RecordedEvent { frame: 75_000, clock: 25_000, event: TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 1.0 }) });
        t.wrap_pedal(0, start, t.channel, 0);
        let mut lane: Vec<(i64, ControllerKind)> = t.controllers.iter().map(|c| (c.tick.0, c.kind)).collect();
        lane.sort_by_key(|(tick, _)| *tick);
        assert_eq!(lane, vec![(0, k(1.0)), (2_000, k(0.0)), (3_000, k(1.0))], "up again where the first pass started");
        // a pedal the pattern held when the take started: not up there, no lift (in the pattern
        // a lift would cut it)
        let mut t = take(true, 0.0);
        t.start_pedal(start, t.channel, 0, EventSource::Transport);
        assert!(t.controllers.is_empty(), "the pattern's pedal is not recorded");
        t.wrap_pedal(0, start, t.channel, 0);
        assert_eq!(t.controllers.iter().map(|c| (c.tick.0, c.kind)).collect::<Vec<_>>(), vec![(0, k(1.0))], "no lift at the start");
        // where the take's first pass played the loop start too (it started there), that pass
        // is kept: no pedal from the wrap
        let mut t = take(true, 0.0);
        t.wrap_pedal(0, 0, t.channel, 0);
        assert!(t.controllers.is_empty(), "the first pass played tick 0");
        // a Song take with a loop: the pedal held at the wrap does not choose the clip's start
        // (a 25 ms offset puts it a bar earlier than the clip) and is never before it
        let mut t = take(false, 25.0);
        t.origin_tick = 3_840;
        t.wrap_pedal(96_000, 100_000, t.channel, 0);
        t.push(RecordedEvent { frame: 98_000, clock: 102_000, event: TimedEvent::note_on(0, a, 0, 1, 60, 0.9) });
        t.push(RecordedEvent { frame: 99_000, clock: 103_000, event: TimedEvent::note_off(0, a, 0, 1, 60) });
        assert_eq!(t.song_origin(3_840), 3_840, "the clip starts on the bar of its first note");
        // (started up: up again at the take's start, 4 000 ticks less the 48-tick offset)
        assert_eq!(t.controllers.iter().map(|c| (c.tick.0, c.kind)).collect::<Vec<_>>(), vec![(0, k(1.0)), (112, k(0.0))], "at the clip's start");
    }
}
