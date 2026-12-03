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
use std::collections::{HashMap, HashSet};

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
    /// The sources that played notes on each MIDI channel.
    players: HashSet<(u8, EventSource)>,
    /// The sources that used the sustain pedal on each MIDI channel (a CC 64, or a CC 121,
    /// which lifts it).
    pedal_users: HashSet<(u8, EventSource)>,
    /// Sustain pedals down, by (source, MIDI channel), as the instruments keep them.
    pedals_down: HashSet<(EventSource, u8)>,
    /// Notes that ended while their source's pedal held them: (note index, source, MIDI
    /// channel, on frame, on clock, the clock the pedal lifted at once it did).
    held_by_pedal: Vec<(usize, EventSource, u8, i64, i64, Option<i64>)>,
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
            players: HashSet::new(),
            pedal_users: HashSet::new(),
            pedals_down: HashSet::new(),
            held_by_pedal: Vec::new(),
        }
    }

    /// The tick a performed frame is saved at: on the sample-rounded timeline the schedule
    /// replays (`TempoMap::tick_at_frame`), so it replays on the frame it was played on.
    fn tick_of(&self, frame: i64) -> i64 {
        let t = self.tick_of_unwrapped(frame);
        if self.wrap { t.rem_euclid(self.length_ticks) } else { t.max(0) }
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
                self.players.insert((e.channel.min(15), e.source));
                true
            }
            EventKind::NoteOff { note_id, pitch } => {
                let key = (e.source, note_id);
                let Some((on_frame, on_clock, on_pitch, velocity, channel)) = self.open.remove(&key) else { return false };
                // the note-on pitch is authoritative (a note-off always targets the id)
                let _ = pitch;
                self.close(e.source, on_frame, on_clock, ev.clock, on_pitch, velocity, channel);
                true
            }
            EventKind::AllNotesOff { source } => {
                let keys: Vec<_> = self.open.keys().filter(|(s, _)| source.is_none_or(|src| src == *s)).copied().collect();
                for k in keys {
                    if let Some((on_frame, on_clock, pitch, velocity, channel)) = self.open.remove(&k) {
                        self.close(k.0, on_frame, on_clock, ev.clock, pitch, velocity, channel);
                    }
                }
                // the engine's cancellation lifts the source's pedals in the instruments too: the
                // take keeps that lift as a pedal-up, or its pedal-down would hold the notes
                // played after it in replay (review 6164276117)
                let mut lifted: Vec<_> = self.pedals_down.iter().filter(|(s, _)| source.is_none_or(|src| src == *s)).copied().collect();
                lifted.sort_by_key(|(_, ch)| *ch);
                for (s, ch) in lifted {
                    self.lift_pedal(s, ch, ev.clock);
                    self.controller(frame, ch, ControllerKind::Cc { cc: 64, value: 0.0 });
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
                        self.close(k.0, on_frame, on_clock, ev.clock, pitch, velocity, channel);
                    }
                }
                !keys.is_empty()
            }
            // the sustain pedal, kept per source as the instruments keep it (a Reset All
            // Controllers lifts it): see `finish` for takes where several sources share a channel
            EventKind::Control { cc: cc @ (64 | 121), value } => {
                let ch = e.channel.min(15);
                self.pedal_users.insert((ch, e.source));
                if cc == 64 && value >= 0.5 {
                    self.pedals_down.insert((e.source, ch));
                } else {
                    self.lift_pedal(e.source, ch, ev.clock);
                }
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

    /// A note of `source` that began at `on_frame` (transport clock `on_clock`) and ended at
    /// clock `off_clock` (the playhead's frames jump back at a loop wrap; the clock does not).
    #[allow(clippy::too_many_arguments, reason = "a held note's parts")]
    fn close(&mut self, source: EventSource, on_frame: i64, on_clock: i64, off_clock: i64, pitch: u8, velocity: f32, channel: u8) {
        let ch = channel.min(15);
        if self.pedals_down.contains(&(source, ch)) {
            self.held_by_pedal.push((self.notes.len(), source, ch, on_frame, on_clock, None));
        }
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

    /// `source`'s pedal on MIDI channel `ch` lifted at `clock`: the notes it held end there.
    fn lift_pedal(&mut self, source: EventSource, ch: u8, clock: i64) {
        if self.pedals_down.remove(&(source, ch)) {
            for h in self.held_by_pedal.iter_mut() {
                if h.1 == source && h.2 == ch && h.5.is_none() {
                    h.5 = Some(clock);
                }
            }
        }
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
    ///
    /// A take replays with one source, so its one pedal stream per MIDI channel holds every
    /// note of the channel; live, rawDAWg's instruments keep a pedal per source and hold only
    /// its own source's notes. Where several sources played notes on one MIDI channel, or
    /// several used its pedal, and the pedal was used there, one stream cannot say it: the take
    /// keeps each note as long as its own source's pedal held it and drops that channel's
    /// pedal events (reviews 6164028285, 6164383209). A channel whose notes and pedal one
    /// source played, or one keyboard's notes and a separate pedal device's pedal, keeps its
    /// pedal events as played (a hosted plugin's pedal holds every note of its channel).
    pub fn finish(&mut self, clock: i64) {
        let keys: Vec<_> = self.open.keys().copied().collect();
        for k in keys {
            if let Some((on_frame, on_clock, pitch, velocity, channel)) = self.open.remove(&k) {
                self.close(k.0, on_frame, on_clock, clock, pitch, velocity, channel);
            }
        }
        let shared = |set: &HashSet<(u8, EventSource)>, ch: u8| set.iter().filter(|(c, _)| *c == ch).take(2).count() > 1;
        let mut baked = [false; 16];
        for (ch, done) in baked.iter_mut().enumerate() {
            let ch = ch as u8;
            *done = (shared(&self.players, ch) || shared(&self.pedal_users, ch))
                && self.controllers.iter().any(|c| c.channel == ch && matches!(c.kind, ControllerKind::Cc { cc: 64, .. }));
        }
        let held = std::mem::take(&mut self.held_by_pedal);
        for (i, _, ch, on_frame, on_clock, lifted) in held {
            if baked[usize::from(ch)] {
                let dur = self.duration(on_frame, lifted.unwrap_or(clock) - on_clock);
                let n = &mut self.notes[i];
                n.duration_ticks.0 = n.duration_ticks.0.max(dur);
            }
        }
        self.controllers.retain(|c| !(baked[usize::from(c.channel.min(15))] && matches!(c.kind, ControllerKind::Cc { cc: 64, .. })));
        self.pedals_down.clear();
    }

    /// Song mode, once finished: make the take's ticks relative to the start of the clip that
    /// will hold it, and return that start. It is the bar where recording started, or the
    /// earlier bar of its earliest event (played after a loop wrap back before it): no event
    /// is moved. `bar` is the bar length in ticks.
    pub fn song_origin(&mut self, bar: i64) -> i64 {
        let bar = bar.max(1);
        let earliest = self.notes.iter().map(|n| n.tick.0).chain(self.controllers.iter().map(|c| c.tick.0)).min().unwrap_or(self.origin_tick);
        let origin = self.origin_tick.min(earliest.div_euclid(bar) * bar);
        for n in &mut self.notes {
            n.tick.0 -= origin;
        }
        for c in &mut self.controllers {
            c.tick.0 -= origin;
        }
        self.origin_tick = origin;
        origin
    }

    pub fn is_empty(&self) -> bool {
        self.notes.is_empty() && self.controllers.is_empty() && self.open.is_empty()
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
    fn where_devices_share_a_channel_each_note_lasts_as_its_own_pedal_held_it() {
        // review 6163823108: a take replays with one source, so a kept pedal holds every note
        // of its MIDI channel. Where two devices played on one channel, the take keeps each
        // note as long as its own device's pedal held it, lifted by a pedal-up, a Reset All
        // Controllers, the engine's cancellation, or the end of the take, and drops the pedal
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let ev = |frame: i64, event: TimedEvent| RecordedEvent { frame, clock: frame, event };
        let cc = |src, ch, cc, value| TimedEvent::new(0, src, ch, EventKind::Control { cc, value });
        let mut t = take(false, 0.0);
        // channel 0: A's pedal lifted by a CC 121; B's note unheld
        t.push(ev(0, cc(a, 0, 64, 1.0)));
        t.push(ev(0, TimedEvent::note_on(0, a, 0, 1, 60, 0.9)));
        t.push(ev(0, TimedEvent::note_on(0, b, 0, 1, 64, 0.9)));
        t.push(ev(2_500, TimedEvent::note_off(0, a, 0, 1, 60)));
        t.push(ev(2_500, TimedEvent::note_off(0, b, 0, 1, 64)));
        t.push(ev(5_000, cc(a, 0, 121, 0.0)));
        // channel 1: A's pedal lifted by the engine's cancellation of A
        t.push(ev(0, cc(a, 1, 64, 1.0)));
        t.push(ev(0, TimedEvent::note_on(0, a, 1, 2, 62, 0.9)));
        t.push(ev(0, TimedEvent::note_on(0, b, 1, 2, 65, 0.9)));
        t.push(ev(2_500, TimedEvent::note_off(0, a, 1, 2, 62)));
        t.push(ev(2_500, TimedEvent::note_off(0, b, 1, 2, 65)));
        t.push(ev(7_500, TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) })));
        // channel 2: B's pedal still down when the take ends
        t.push(ev(0, cc(b, 2, 64, 1.0)));
        t.push(ev(0, TimedEvent::note_on(0, a, 2, 3, 67, 0.9)));
        t.push(ev(0, TimedEvent::note_on(0, b, 2, 3, 69, 0.9)));
        t.push(ev(2_500, TimedEvent::note_off(0, a, 2, 3, 67)));
        t.push(ev(2_500, TimedEvent::note_off(0, b, 2, 3, 69)));
        t.finish(10_000);
        let mut notes: Vec<_> = t.notes.iter().map(|n| (n.pitch, n.duration_ticks.0)).collect();
        notes.sort();
        assert_eq!(notes, vec![(60, 200), (62, 300), (64, 100), (65, 100), (67, 100), (69, 400)]);
        assert!(!t.controllers.iter().any(|c| matches!(c.kind, ControllerKind::Cc { cc: 64, .. })), "{:?}", t.controllers);
        assert!(t.controllers.iter().any(|c| matches!(c.kind, ControllerKind::Cc { cc: 121, .. })), "the reset is kept");
        // a keyboard and a separate pedal device on one channel: one device played its notes,
        // the pedal is kept as played (a hosted plugin's pedal holds every note of its channel;
        // independent review)
        let mut t = take(false, 0.0);
        t.push(ev(0, cc(b, 0, 64, 1.0)));
        t.push(ev(0, TimedEvent::note_on(0, a, 0, 1, 60, 0.9)));
        t.push(ev(2_500, TimedEvent::note_off(0, a, 0, 1, 60)));
        t.push(ev(5_000, cc(b, 0, 64, 0.0)));
        t.finish(10_000);
        assert_eq!(t.notes.iter().map(|n| n.duration_ticks.0).collect::<Vec<_>>(), vec![100]);
        assert_eq!(t.controllers.iter().filter(|c| matches!(c.kind, ControllerKind::Cc { cc: 64, .. })).count(), 2, "the pedal kept");
        // two devices use the pedal on one channel, one plays the notes; the other is cancelled
        // while the first's pedal is down (review 6164383209): its lift is no lift of the
        // player's pedal, the note lasts to the player's own pedal-up
        let mut t = take(false, 0.0);
        t.push(ev(0, cc(b, 0, 64, 1.0)));
        t.push(ev(1_000, cc(a, 0, 64, 1.0)));
        t.push(ev(2_000, TimedEvent::note_on(0, a, 0, 1, 60, 0.9)));
        t.push(ev(3_000, TimedEvent::note_off(0, a, 0, 1, 60)));
        t.push(ev(4_000, TimedEvent::new(0, b, 0, EventKind::AllNotesOff { source: Some(b) })));
        t.push(ev(7_000, cc(a, 0, 64, 0.0)));
        t.finish(10_000);
        assert_eq!(t.notes.iter().map(|n| (n.tick.0, n.duration_ticks.0)).collect::<Vec<_>>(), vec![(80, 200)]);
        assert!(t.controllers.is_empty(), "{:?}", t.controllers);
        // the same with the other device's Reset All Controllers: live it lifts only its own
        // pedal; the reset is kept (bend and the rest are the channel's), the pedal baked
        let mut t = take(false, 0.0);
        t.push(ev(1_000, cc(a, 0, 64, 1.0)));
        t.push(ev(2_000, TimedEvent::note_on(0, a, 0, 1, 60, 0.9)));
        t.push(ev(3_000, TimedEvent::note_off(0, a, 0, 1, 60)));
        t.push(ev(4_000, cc(b, 0, 121, 0.0)));
        t.push(ev(7_000, cc(a, 0, 64, 0.0)));
        t.finish(10_000);
        assert_eq!(t.notes.iter().map(|n| (n.tick.0, n.duration_ticks.0)).collect::<Vec<_>>(), vec![(80, 200)]);
        assert_eq!(t.controllers.iter().map(|c| c.kind).collect::<Vec<_>>(), vec![ControllerKind::Cc { cc: 121, value: 0.0 }]);
        // a cancellation records a pedal-up only for a pedal the take saw go down, on its channel
        let mut t = take(false, 0.0);
        t.push(ev(0, cc(a, 3, 64, 1.0)));
        t.push(ev(1_000, TimedEvent::new(0, b, 0, EventKind::AllNotesOff { source: Some(b) })));
        t.push(ev(2_000, TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) })));
        t.push(ev(3_000, TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) })));
        assert_eq!(
            t.controllers.iter().map(|c| (c.tick.0, c.channel, c.kind)).collect::<Vec<_>>(),
            vec![(0, 3, ControllerKind::Cc { cc: 64, value: 1.0 }), (80, 3, ControllerKind::Cc { cc: 64, value: 0.0 })]
        );
    }
}
