//! The channel arpeggiator (CORE-09, ADR 0018): a note stage between a rack channel's event
//! stage and its instrument.
//!
//! While on, the stage holds the keys played on its channel and sends the instrument notes of
//! its own, one step at a time: on the song's grid while the transport plays, on a free clock
//! at the tempo at the playhead while it is stopped. While off, it passes every event on as it
//! comes and only keeps track of the keys held, so that switching on can take them over. The
//! behaviour is specified in `docs/plans/arpeggiator.md` ("Behaviour"); its numbered invariants
//! are what the tests check.
//!
//! Time inside the stage is its own clock: frames it has processed since it was built, carried
//! across plan swaps ([`Arp::migrate_from`](Processor::migrate_from)). Gates and the free clock
//! are measured on it, so a loop wrap or a seek never shortens a note. Grid lines are project
//! ticks, converted to frames once through the tempo map, so the output does not depend on the
//! block size.
//!
//! Real-time: [`Arp::run`] allocates nothing, takes no lock and does bounded work; its buffers
//! are sized by [`Arp::prepare_for`] off the audio thread.

use rawdawg_dsp::processor::{PrepareError, PrepareSpec, ProcessContext, Processor};
use rawdawg_transport::TempoMap;
pub use rawdawg_types::arp::*;
use rawdawg_types::events::{EventKind, EventSource, PITCH_NOTE_ID, TimedEvent, sort_events_with};
use rawdawg_types::params::{ParamDescriptor, ParamId};
use rawdawg_types::units::{PPQ, SampleRate, Tick};

/// Key presses one stage keeps track of (every source and MIDI channel together).
pub const MAX_PRESSES: usize = 128;
/// Distinct pitches the arpeggiator plays; a press of one more is ignored and counted.
pub const MAX_KEYS: usize = 32;
/// Notes of its own a stage has sounding at once (their note-offs pending).
pub const MAX_PENDING: usize = 128;
/// Input events a stage built through [`Processor::prepare`] is sized for (the engine's default
/// event stage per channel and block).
pub const DEFAULT_INPUT_CAPACITY: usize = 4096;
/// The shortest step: 1/32T at the fastest tempo (400 BPM, 150 000 µs a quarter), in seconds.
const MIN_STEP_SECONDS: f64 = Rate::MIN_TICKS as f64 / PPQ as f64 * 0.15;
/// Sources whose notes went to the instrument while the stage could not track them.
const UNTRACKED_SOURCES: usize = 8;
/// Keys taken while on that the stage no longer tracks but whose key-up is still to come.
const TAKEN_KEYS: usize = 64;
/// Output room kept for note-offs and switch events: note-ons are refused before it is used.
const RESERVE: usize = MAX_PENDING + MAX_PRESSES + 16 + UNTRACKED_SOURCES + 8;

/// Parse and validate a stored state (`Instance.state`); missing fields take their defaults.
pub fn parse_settings(bytes: &[u8]) -> Result<ArpSettings, String> {
    let s: ArpSettings = serde_json::from_slice(bytes).map_err(|e| format!("arpeggiator state: {e}"))?;
    s.validate()?;
    Ok(s)
}

/// Where the transport is during one block, as the engine plays it (`Engine::block_map`): the
/// block's first span of the song from `first_start` for `first_len` frames, then (after a loop
/// wrap inside the block) spans of `loop_len` frames from `loop_start`. A block the transport
/// does not play has no span; its playhead is `first_start`.
#[derive(Clone, Copy, Debug)]
pub struct StepClock<'a> {
    pub frames: u32,
    pub playing: bool,
    pub first_start: i64,
    pub first_len: u32,
    pub loop_start: i64,
    pub loop_len: u32,
    /// The tempo map of the mode playing (Pattern mode: the pattern tempo).
    pub tempo: &'a TempoMap,
    pub rate: SampleRate,
}

impl<'a> StepClock<'a> {
    /// A block the transport does not play, with the playhead at `position`.
    pub fn stopped(frames: u32, position: i64, tempo: &'a TempoMap, rate: SampleRate) -> Self {
        Self { frames, playing: false, first_start: position, first_len: 0, loop_start: 0, loop_len: 0, tempo, rate }
    }

    /// A block the transport plays straight through from `start`.
    pub fn playing(frames: u32, start: i64, tempo: &'a TempoMap, rate: SampleRate) -> Self {
        Self { frames, playing: true, first_start: start, first_len: frames, loop_start: 0, loop_len: 0, tempo, rate }
    }

    fn span_at(&self, offset: u32) -> Option<Span> {
        if !self.playing || offset >= self.frames {
            return None;
        }
        if offset < self.first_len || self.loop_len == 0 {
            let end = if self.loop_len == 0 { self.frames } else { self.first_len };
            return Some(Span { start: 0, end, proj: self.first_start, index: 0 });
        }
        let j = (offset - self.first_len) / self.loop_len;
        let start = self.first_len + j * self.loop_len;
        Some(Span { start, end: (start + self.loop_len).min(self.frames), proj: self.loop_start, index: u64::from(j) + 1 })
    }

    /// The project frame the playhead is on at `offset` (`None` while stopped).
    fn project_frame(&self, offset: u32) -> Option<i64> {
        self.span_at(offset).map(|s| s.proj + i64::from(offset - s.start))
    }

    /// Frames per tick at the playhead (the free clock's tempo).
    fn frames_per_tick(&self) -> f64 {
        let tick = self.tempo.tick_at_frame(self.first_start.max(0), self.rate);
        let us = f64::from(self.tempo.tempo_at(tick).0);
        us / PPQ as f64 / 1_000_000.0 * self.rate.as_f64()
    }
}

#[derive(Clone, Copy, Debug)]
struct Span {
    start: u32,
    end: u32,
    proj: i64,
    index: u64,
}

#[derive(Clone, Copy, Debug)]
struct Press {
    source: EventSource,
    note_id: u32,
    pitch: u8,
    channel: u8,
    velocity: f32,
    /// The key is down (else the pedal or Latch keeps it).
    held: bool,
    /// Its note-on went to the instrument (pressed while off), so its note-off goes too.
    forwarded: bool,
    order: u64,
}

/// A key the stage took while on (the instrument never got it) and stopped tracking while it is
/// still down: beyond the bound, or cleared by a panic, a cancellation or CC 120/123. Its key-up
/// is taken too, also after the stage is switched off.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Taken {
    source: EventSource,
    channel: u8,
    note_id: u32,
    pitch: u8,
}

impl Taken {
    /// Whether a note event of `source` on `channel` addresses this key (by id, or by pitch for a
    /// note known only by its pitch).
    fn is(&self, source: EventSource, channel: u8, note_id: u32, pitch: u8) -> bool {
        self.source == source && self.channel == channel && if note_id & PITCH_NOTE_ID != 0 { self.pitch == pitch } else { self.note_id == note_id }
    }
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    at: i64,
    source: EventSource,
    channel: u8,
    note_id: u32,
    pitch: u8,
}

/// The free clock: step `n` of the chord sounds at `anchor + round(n · step_frames)`.
#[derive(Clone, Copy, Debug)]
struct Free {
    anchor: i64,
    n: u64,
    step_frames: f64,
}

/// Grid lines of the run `run` before the stage clock `due` belong to a chord's first step.
#[derive(Clone, Copy, Debug)]
struct Skip {
    due: i64,
    run: u64,
}

#[derive(Clone, Copy, Debug)]
struct GridLine {
    offset: u32,
    tick: i64,
    run: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct Position {
    last: Option<u8>,
    descending: bool,
    /// As played: (octave, first press order) of the last step.
    last_played: Option<(u8, u64)>,
    chord_octave: u8,
}

/// One channel's arpeggiator stage.
pub struct Arp {
    settings: ArpSettings,
    /// Settings to take on at the start of the next block, as if their parameters changed there.
    queued: Option<ArpSettings>,
    presses: [Option<Press>; MAX_PRESSES],
    n_presses: usize,
    order: u64,
    /// The sustain pedal per MIDI channel: who pressed it, while down.
    pedal: [Option<EventSource>; 16],
    untracked: [Option<EventSource>; UNTRACKED_SOURCES],
    untracked_all: bool,
    taken: [Option<Taken>; TAKEN_KEYS],
    /// Where the next taken key goes when the list is full (the oldest is forgotten, counted).
    taken_next: usize,
    pending: [Option<Pending>; MAX_PENDING],
    n_pending: usize,
    pos: Position,
    rng: u64,
    chords: u64,
    next_id: u32,
    now: i64,
    last_step: Option<i64>,
    free: Option<Free>,
    skip: Option<Skip>,
    /// The search for the next grid line: searched from, and what it found.
    grid: Option<(u32, Option<GridLine>)>,
    run_base: u64,
    last_run: u64,
    last_proj_end: Option<i64>,
    was_playing: bool,
    frames_per_tick: f64,
    chord_start_now: bool,
    steps_this_block: u32,
    max_steps_per_block: u32,
    out: Vec<TimedEvent>,
    scratch: Vec<TimedEvent>,
    dropped_keys: u64,
    dropped_steps: u64,
    overflows: u64,
    /// Of the above, how many were already reported ([`Arp::take_unreported`]).
    reported: (u64, u64, u64),
    /// Watching only ([`Arp::observe`]): nothing is sent.
    silent: bool,
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

impl Arp {
    /// A stage with these settings and no buffers: call [`Self::prepare_for`] before [`Self::run`].
    pub fn new(settings: ArpSettings) -> Self {
        Self {
            settings,
            queued: None,
            presses: [None; MAX_PRESSES],
            n_presses: 0,
            order: 0,
            pedal: [None; 16],
            untracked: [None; UNTRACKED_SOURCES],
            untracked_all: false,
            taken: [None; TAKEN_KEYS],
            taken_next: 0,
            pending: [None; MAX_PENDING],
            n_pending: 0,
            pos: Position::default(),
            rng: 1,
            chords: 0,
            next_id: 1,
            now: 0,
            last_step: None,
            free: None,
            skip: None,
            grid: None,
            run_base: 0,
            last_run: 0,
            last_proj_end: None,
            was_playing: false,
            frames_per_tick: 0.0,
            chord_start_now: false,
            steps_this_block: 0,
            max_steps_per_block: 0,
            out: Vec::new(),
            scratch: Vec::new(),
            dropped_keys: 0,
            dropped_steps: 0,
            overflows: 0,
            reported: (0, 0, 0),
            silent: false,
        }
    }

    /// Whether [`Self::prepare_for`] gave it its buffers (only then can it [`Self::run`]).
    pub fn is_prepared(&self) -> bool {
        self.out.capacity() > 0
    }

    /// Size the output for `input_capacity` events a block, blocks up to `max_frames` and this
    /// sample rate (non-RT: allocates). The output then holds the worst case: every input event
    /// passed on, a chord-start step and its note-offs for every note-on, the most grid steps a
    /// block holds with [`MAX_KEYS`] notes and their note-offs, and every switch event.
    pub fn prepare_for(&mut self, input_capacity: usize, max_frames: usize, sample_rate: f64) {
        let min_step = (MIN_STEP_SECONDS * sample_rate).floor().max(1.0);
        self.max_steps_per_block = (max_frames as f64 / min_step).ceil() as u32 + 2;
        let capacity = 3 * input_capacity + self.max_steps_per_block as usize * MAX_KEYS * 2 + RESERVE;
        self.out = Vec::with_capacity(capacity);
        self.scratch = Vec::with_capacity(capacity);
    }

    pub fn settings(&self) -> ArpSettings {
        self.settings
    }

    /// Change the settings outright (non-RT, for an instance that plays nothing: a mirror or a
    /// stage being built).
    pub fn set_settings(&mut self, settings: ArpSettings) {
        self.settings = settings;
    }

    /// Take on `settings` at the start of the next block, as if each changed parameter changed
    /// there (switching on or off ends and starts notes as a parameter change does).
    pub fn queue_settings(&mut self, settings: ArpSettings) {
        self.queued = Some(settings);
    }

    /// Nothing to do: off, no key tracked, no note of its own sounding, no settings queued.
    pub fn is_idle(&self) -> bool {
        !self.settings.on && self.n_presses == 0 && self.n_pending == 0 && self.queued.is_none()
    }

    /// Key presses ignored because the stage was full ([`MAX_KEYS`], [`MAX_PRESSES`]).
    pub fn dropped_keys(&self) -> u64 {
        self.dropped_keys
    }

    /// Grid steps not played because a block held more than the prepared bound (very short loops).
    pub fn dropped_steps(&self) -> u64 {
        self.dropped_steps
    }

    /// Events refused for lack of output room (zero when the bound holds).
    pub fn overflows(&self) -> u64 {
        self.overflows
    }

    /// Dropped keys, dropped steps and overflows since the last call (for the engine's status).
    pub fn take_unreported(&mut self) -> (u64, u64, u64) {
        let (k, s, o) = self.reported;
        self.reported = (self.dropped_keys, self.dropped_steps, self.overflows);
        (self.dropped_keys - k, self.dropped_steps - s, self.overflows - o)
    }

    /// Watch one block while switched off with nothing of its own sounding, without sending
    /// anything: the keys and pedals are tracked as [`Self::run`] tracks them, and the
    /// instrument gets `input` as it is. A channel without an arpeggiator does this, so that
    /// one created while keys are held takes them over (and ends them). Allocates nothing.
    pub fn observe(&mut self, input: &[TimedEvent], clock: &StepClock<'_>) {
        debug_assert!(!self.settings.on && self.n_pending == 0, "only a stage that sends nothing can watch");
        self.silent = true;
        self.run(input, &[], clock);
        self.silent = false;
    }

    /// Run one block: `input` is the channel's staged events and `params` the arpeggiator's own
    /// parameter events (each sorted by frame, every frame below `clock.frames`). Returns what
    /// the instrument gets, in schedule order.
    pub fn run(&mut self, input: &[TimedEvent], params: &[TimedEvent], clock: &StepClock<'_>) -> &[TimedEvent] {
        self.out.clear();
        let frames = clock.frames;
        if frames == 0 {
            return &self.out;
        }
        self.begin_block(clock);
        if let Some(s) = self.queued.take() {
            self.apply_settings(s, 0, clock);
        }
        let last = frames - 1;
        let (mut ii, mut pi) = (0usize, 0usize);
        let mut from = 0u32;
        loop {
            let f_in = input.get(ii).map(|e| e.frame.min(last));
            let f_par = params.get(pi).map(|e| e.frame.min(last));
            let f_off = self.next_off(from);
            let f_step = self.next_step(from, clock);
            // a chord started before the loop (settings queued by a plan swap switched it on at
            // the block's start) steps there, also while playing between grid lines
            let f_start = self.chord_start_now.then_some(from);
            let Some(f) = [f_in, f_par, f_off, f_step, f_start].into_iter().flatten().min() else { break };
            // time only moves forward, whatever a tempo map's rounding gives (bounded work)
            let f = f.max(from);
            if f >= frames {
                break;
            }
            while pi < params.len() && params[pi].frame.min(last) <= f {
                let ev = params[pi];
                pi += 1;
                self.apply_param(ev, f, clock);
            }
            while ii < input.len() && input[ii].frame.min(last) <= f {
                let ev = input[ii];
                ii += 1;
                self.take(ev, f, clock);
            }
            self.emit_due_offs(f);
            if self.settings.on && self.n_presses > 0 && (self.chord_start_now || self.next_step(f, clock) == Some(f)) {
                self.step(f, clock);
            }
            self.chord_start_now = false;
            from = f + 1;
            if from >= frames {
                break;
            }
        }
        self.end_block(clock);
        sort_events_with(&mut self.out, &mut self.scratch);
        &self.out
    }

    fn begin_block(&mut self, clock: &StepClock<'_>) {
        self.grid = None;
        self.steps_this_block = 0;
        self.chord_start_now = false;
        if clock.playing {
            let continuous = self.was_playing && clock.first_len > 0 && self.last_proj_end == Some(clock.first_start);
            self.run_base = if continuous { self.last_run } else { self.last_run + 1 };
            self.free = None;
        } else {
            self.frames_per_tick = clock.frames_per_tick();
            let step_frames = self.step_frames();
            let active = self.settings.on && self.n_presses > 0;
            if self.was_playing || (active && self.free.is_none()) {
                // stopped with keys held: go on from the last step on the free clock
                self.free = active.then(|| Free { anchor: self.last_step.unwrap_or(self.now), n: u64::from(self.last_step.is_some()), step_frames });
            } else if let Some(fr) = self.free
                && fr.step_frames != step_frames
            {
                // the tempo changed: the next step is one new step after the last
                self.free = Some(Free { anchor: self.last_step.unwrap_or(self.now), n: 1, step_frames });
            }
        }
    }

    fn end_block(&mut self, clock: &StepClock<'_>) {
        if clock.playing {
            if let Some(s) = clock.span_at(clock.frames - 1) {
                self.last_run = self.run_base + s.index;
                self.last_proj_end = Some(s.proj + i64::from(s.end - s.start));
            }
        } else {
            self.last_proj_end = None;
        }
        self.was_playing = clock.playing;
        self.now += i64::from(clock.frames);
    }

    fn step_frames(&self) -> f64 {
        (self.settings.rate.ticks() as f64 * self.frames_per_tick).max(1.0)
    }

    fn emit(&mut self, ev: TimedEvent) {
        if self.silent {
            return;
        }
        debug_assert!(self.out.len() < self.out.capacity(), "arpeggiator output exceeds its prepared capacity");
        if self.out.len() < self.out.capacity() {
            self.out.push(ev);
        } else {
            self.overflows += 1;
        }
    }

    // ---- input ----

    fn take(&mut self, mut ev: TimedEvent, f: u32, clock: &StepClock<'_>) {
        ev.frame = f;
        let on = self.settings.on;
        let ch = usize::from(ev.channel & 15);
        match ev.kind {
            EventKind::NoteOn { note_id, pitch, velocity } => {
                // a key pressed again has come up since: an earlier taking of it is over
                let channel = ev.channel & 15;
                for t in self.taken.iter_mut() {
                    if t.is_some_and(|k| k.is(ev.source, channel, note_id, pitch & 127)) {
                        *t = None;
                    }
                }
                if on {
                    self.latch_new_chord();
                    let was_empty = self.n_presses == 0;
                    if !self.add_press(&ev, note_id, pitch, velocity, false) {
                        self.remember_taken(Taken { source: ev.source, channel, note_id, pitch: pitch & 127 });
                    } else if was_empty {
                        self.chord_start(f, clock);
                    }
                } else {
                    if !self.add_press(&ev, note_id, pitch, velocity, true) {
                        self.note_untracked(ev.source);
                    }
                    self.emit(ev);
                }
            }
            EventKind::NoteOff { note_id, pitch } => match self.find_held(ev.source, note_id, pitch) {
                Some(i) => {
                    if self.presses[i].is_some_and(|p| p.forwarded) {
                        self.emit(ev);
                    }
                    self.release_press(i);
                }
                // a key taken while on whose press is no longer tracked: its key-up is taken too
                None if self.forget_taken(ev.source, ev.channel & 15, note_id, pitch & 127) => {}
                None if !on => self.emit(ev),
                None => {}
            },
            EventKind::Control { cc: 64, value } => {
                if value >= 0.5 {
                    self.pedal[ch] = Some(ev.source);
                } else {
                    self.pedal[ch] = None;
                    self.lift_pedal(ch);
                }
                if !on {
                    self.emit(ev);
                }
            }
            EventKind::Control { cc: 121, .. } => {
                self.pedal[ch] = None;
                self.lift_pedal(ch);
                self.emit(ev);
            }
            EventKind::Control { cc: 120 | 123, .. } => {
                for i in 0..MAX_PRESSES {
                    if let Some(p) = self.presses[i]
                        && p.held
                        && p.source == ev.source
                        && usize::from(p.channel) == ch
                    {
                        self.take_away(i);
                        self.release_press(i);
                    }
                }
                // our notes of the sender on that channel end with note-offs (they sort before the
                // controller): a hosted plugin without a MIDI input never sees the controller
                let source = ev.source;
                self.end_pending(f, |p| p.source == source && usize::from(p.channel) == ch);
                self.emit(ev);
            }
            EventKind::AllNotesOff { source: Some(s) } => {
                // while on, nothing of that source sounds directly: our notes of it end with
                // note-offs, which a hosted plugin follows too (CLAP and VST3 cannot be told one
                // source's all-notes-off, so the adapters drop it), and the event is not passed
                self.end_pending(f, |p| p.source == s);
                self.cancel_source(s);
                if !on {
                    self.emit(ev);
                }
            }
            EventKind::AllNotesOff { source: None } | EventKind::Reset => {
                self.clear_all();
                self.emit(ev);
            }
            EventKind::NotePressure { .. } | EventKind::NoteExpression { .. } if on => {}
            _ => self.emit(ev),
        }
    }

    /// Remember press `i` as taken when its key is down and the instrument never got it (it is
    /// about to stop being tracked).
    fn take_away(&mut self, i: usize) {
        if let Some(p) = self.presses[i]
            && p.held
            && !p.forwarded
        {
            self.remember_taken(Taken { source: p.source, channel: p.channel, note_id: p.note_id, pitch: p.pitch });
        }
    }

    fn remember_taken(&mut self, k: Taken) {
        let slot = match self.taken.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                // full: the oldest is forgotten (its key-up, if it ever comes after Off, reaches
                // the instrument as a note-off it ignores)
                self.overflows += 1;
                let i = self.taken_next;
                self.taken_next = (i + 1) % TAKEN_KEYS;
                i
            }
        };
        self.taken[slot] = Some(k);
    }

    /// Whether a key-up addresses a taken key (it is then forgotten).
    fn forget_taken(&mut self, source: EventSource, channel: u8, note_id: u32, pitch: u8) -> bool {
        match self.taken.iter().position(|t| t.is_some_and(|k| k.is(source, channel, note_id, pitch))) {
            Some(i) => {
                self.taken[i] = None;
                true
            }
            None => false,
        }
    }

    fn note_untracked(&mut self, source: EventSource) {
        if self.untracked.contains(&Some(source)) {
            return;
        }
        match self.untracked.iter().position(Option::is_none) {
            Some(i) => self.untracked[i] = Some(source),
            None => self.untracked_all = true,
        }
    }

    fn has_pitch(&self, pitch: u8) -> bool {
        self.presses.iter().flatten().any(|p| p.pitch == pitch)
    }

    fn pitches(&self) -> u128 {
        self.presses.iter().flatten().fold(0u128, |acc, p| acc | (1u128 << (p.pitch & 127)))
    }

    fn add_press(&mut self, ev: &TimedEvent, note_id: u32, pitch: u8, velocity: f32, forwarded: bool) -> bool {
        if !forwarded && !self.has_pitch(pitch) && self.pitches().count_ones() as usize >= MAX_KEYS {
            self.dropped_keys += 1;
            return false;
        }
        let Some(slot) = self.presses.iter().position(Option::is_none) else {
            self.dropped_keys += 1;
            return false;
        };
        self.order += 1;
        self.presses[slot] = Some(Press { source: ev.source, note_id, pitch: pitch & 127, channel: ev.channel & 15, velocity, held: true, forwarded, order: self.order });
        self.n_presses += 1;
        true
    }

    /// The earliest held press a note-off of `source` addresses (by note id, or by pitch for a
    /// note known only by its pitch).
    fn find_held(&self, source: EventSource, note_id: u32, pitch: u8) -> Option<usize> {
        let by_pitch = note_id & PITCH_NOTE_ID != 0;
        let mut best: Option<(usize, u64)> = None;
        for (i, p) in self.presses.iter().enumerate() {
            if let Some(p) = p
                && p.held
                && p.source == source
                && (if by_pitch { p.pitch == pitch } else { p.note_id == note_id })
                && best.is_none_or(|(_, o)| p.order < o)
            {
                best = Some((i, p.order));
            }
        }
        best.map(|(i, _)| i)
    }

    fn remove_press(&mut self, i: usize) {
        if self.presses[i].take().is_some() {
            self.n_presses -= 1;
        }
    }

    /// A key came up: the pedal of its MIDI channel or Latch (while on) may keep it.
    fn release_press(&mut self, i: usize) {
        let Some(p) = self.presses[i] else { return };
        let keep = self.pedal[usize::from(p.channel)].is_some() || (self.settings.on && self.settings.latch);
        if keep {
            if let Some(p) = self.presses[i].as_mut() {
                p.held = false;
            }
        } else {
            self.remove_press(i);
        }
    }

    fn lift_pedal(&mut self, ch: usize) {
        let latched = self.settings.on && self.settings.latch;
        for i in 0..MAX_PRESSES {
            if self.presses[i].is_some_and(|p| !p.held && usize::from(p.channel) == ch) && !latched {
                self.remove_press(i);
            }
        }
    }

    /// Drop keys only Latch keeps (released, their pedal up).
    fn drop_latched(&mut self) {
        for i in 0..MAX_PRESSES {
            if let Some(p) = self.presses[i]
                && !p.held
                && self.pedal[usize::from(p.channel)].is_none()
            {
                self.remove_press(i);
            }
        }
    }

    /// With Latch on, a key pressed once every key is up starts a new chord.
    fn latch_new_chord(&mut self) {
        if self.settings.latch && !self.presses.iter().flatten().any(|p| p.held) {
            self.drop_latched();
        }
    }

    /// End our sounding notes `which` selects, at `f`.
    fn end_pending(&mut self, f: u32, which: impl Fn(&Pending) -> bool) {
        if self.n_pending == 0 {
            return;
        }
        for i in 0..MAX_PENDING {
            if let Some(p) = self.pending[i]
                && which(&p)
            {
                self.pending[i] = None;
                self.n_pending -= 1;
                self.emit(TimedEvent::note_off(f, p.source, p.channel, p.note_id, p.pitch));
            }
        }
    }

    fn cancel_source(&mut self, s: EventSource) {
        for i in 0..MAX_PRESSES {
            if self.presses[i].is_some_and(|p| p.source == s) {
                self.take_away(i);
                self.remove_press(i);
            }
        }
        for ch in 0..16 {
            if self.pedal[ch] == Some(s) {
                self.pedal[ch] = None;
                self.lift_pedal(ch);
            }
        }
        for u in self.untracked.iter_mut() {
            if *u == Some(s) {
                *u = None;
            }
        }
    }

    fn clear_all(&mut self) {
        for i in 0..MAX_PRESSES {
            self.take_away(i);
        }
        self.presses = [None; MAX_PRESSES];
        self.n_presses = 0;
        self.pedal = [None; 16];
        self.pending = [None; MAX_PENDING];
        self.n_pending = 0;
        self.untracked = [None; UNTRACKED_SOURCES];
        self.untracked_all = false;
        self.pos = Position::default();
        self.free = None;
        self.skip = None;
    }

    // ---- parameters ----

    fn apply_param(&mut self, ev: TimedEvent, f: u32, clock: &StepClock<'_>) {
        let EventKind::Param { id, value } = ev.kind else { return };
        let mut s = self.settings;
        if s.set_normalized(id.0, value) {
            self.apply_settings(s, f, clock);
        }
    }

    fn apply_settings(&mut self, s: ArpSettings, f: u32, clock: &StepClock<'_>) {
        let old = self.settings;
        self.settings.mode = s.mode;
        if s.mode != old.mode {
            self.pos.descending = s.mode.starts_descending();
        }
        self.settings.octaves = s.octaves.clamp(1, MAX_OCTAVES);
        self.settings.gate = s.gate.clamp(MIN_GATE, 1.0);
        if s.rate != old.rate {
            self.settings.rate = s.rate;
            self.rate_changed(f);
        }
        if s.latch != old.latch {
            self.settings.latch = s.latch;
            if !s.latch && old.on {
                self.drop_latched();
            }
        }
        if s.on != old.on {
            if s.on {
                self.switch_on(f, clock);
            } else {
                self.switch_off(f);
            }
        }
    }

    fn rate_changed(&mut self, f: u32) {
        self.grid = None;
        self.skip = None;
        if self.free.is_some() {
            let anchor = self.last_step.unwrap_or(self.now + i64::from(f));
            self.free = Some(Free { anchor, n: 1, step_frames: self.step_frames() });
        }
    }

    fn switch_on(&mut self, f: u32, clock: &StepClock<'_>) {
        self.settings.on = true;
        // the notes sounding directly end; the stage keeps the pedal from now on
        for i in 0..MAX_PRESSES {
            if let Some(p) = self.presses[i]
                && p.forwarded
            {
                if p.held {
                    self.emit(TimedEvent::note_off(f, p.source, p.channel, p.note_id, p.pitch));
                }
                if let Some(p) = self.presses[i].as_mut() {
                    p.forwarded = false;
                }
            }
        }
        for ch in 0..16 {
            if let Some(s) = self.pedal[ch] {
                self.emit(TimedEvent::new(f, s, ch as u8, EventKind::Control { cc: 64, value: 0.0 }));
            }
        }
        for i in 0..UNTRACKED_SOURCES {
            if let Some(s) = self.untracked[i].take() {
                self.emit(TimedEvent::new(f, s, 0, EventKind::AllNotesOff { source: Some(s) }));
            }
        }
        if std::mem::take(&mut self.untracked_all) {
            self.emit(TimedEvent::new(f, EventSource::Transport, 0, EventKind::AllNotesOff { source: None }));
        }
        if self.n_presses > 0 {
            self.chord_start(f, clock);
        }
    }

    fn switch_off(&mut self, f: u32) {
        for i in 0..MAX_PENDING {
            if let Some(p) = self.pending[i].take() {
                self.emit(TimedEvent::note_off(f, p.source, p.channel, p.note_id, p.pitch));
            }
        }
        self.n_pending = 0;
        if self.settings.latch {
            self.drop_latched();
        }
        self.settings.on = false;
        // the instrument's pedal follows the player's again
        for ch in 0..16 {
            if let Some(s) = self.pedal[ch] {
                self.emit(TimedEvent::new(f, s, ch as u8, EventKind::Control { cc: 64, value: 1.0 }));
            }
        }
        self.pos = Position::default();
        self.free = None;
        self.skip = None;
    }

    // ---- time ----

    fn next_off(&self, from: u32) -> Option<u32> {
        if self.n_pending == 0 {
            return None;
        }
        let at = self.pending.iter().flatten().map(|p| p.at).min()?;
        Some((at - self.now).max(i64::from(from)).min(i64::from(u32::MAX)) as u32)
    }

    fn emit_due_offs(&mut self, f: u32) {
        if self.n_pending == 0 {
            return;
        }
        let c = self.now + i64::from(f);
        for i in 0..MAX_PENDING {
            if let Some(p) = self.pending[i]
                && p.at <= c
            {
                self.pending[i] = None;
                self.n_pending -= 1;
                self.emit(TimedEvent::note_off(f, p.source, p.channel, p.note_id, p.pitch));
            }
        }
    }

    fn run_of(&self, span_index: u64) -> u64 {
        self.run_base + span_index
    }

    /// The first grid line at or after block offset `from`.
    fn grid_from(&mut self, from: u32, clock: &StepClock<'_>) -> Option<GridLine> {
        if let Some((searched, found)) = self.grid
            && searched <= from
            && found.is_none_or(|g| g.offset >= from)
        {
            return found;
        }
        let l = self.settings.rate.ticks();
        let mut o = from;
        let mut found = None;
        while o < clock.frames {
            let Some(s) = clock.span_at(o) else { break };
            let x = s.proj + i64::from(o - s.start);
            let span_end = s.proj + i64::from(s.end - s.start);
            let t = clock.tempo.first_tick_at_or_after_frame(x.max(0), clock.rate).0.max(0);
            let tick = (t + l - 1) / l * l;
            // never before the position searched from (the tempo map promises it; the stage's
            // loops rely on it to move on)
            let frame = clock.tempo.tick_to_frame(Tick(tick), clock.rate).max(x);
            if frame < span_end {
                found = Some(GridLine { offset: s.start + (frame - s.proj) as u32, tick, run: self.run_of(s.index) });
                break;
            }
            o = s.end;
        }
        self.grid = Some((from, found));
        found
    }

    /// The block offset of the next step at or after `from`, if one falls in this block.
    fn next_step(&mut self, mut from: u32, clock: &StepClock<'_>) -> Option<u32> {
        if !self.settings.on || self.n_presses == 0 {
            return None;
        }
        if clock.playing {
            loop {
                let g = self.grid_from(from, clock)?;
                if let Some(sk) = self.skip
                    && g.run == sk.run
                    && self.now + i64::from(g.offset) < sk.due
                {
                    from = g.offset + 1;
                    continue;
                }
                return Some(g.offset);
            }
        }
        let fr = self.free?;
        let due = fr.anchor + (fr.n as f64 * fr.step_frames).round() as i64;
        let offset = (due - self.now).max(i64::from(from));
        (offset < i64::from(clock.frames)).then_some(offset as u32)
    }

    fn chord_start(&mut self, f: u32, clock: &StepClock<'_>) {
        self.pos = Position { descending: self.settings.mode.starts_descending(), ..Position::default() };
        self.chord_start_now = true;
        let seed = match clock.project_frame(f) {
            Some(p) => 0x5EED_0000_0000_0001 ^ (clock.tempo.tick_at_frame(p, clock.rate).0 as u64),
            None => {
                self.chords += 1;
                0xF4EE_0000_0000_0002 ^ self.chords.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            }
        };
        self.rng = splitmix(seed) | 1;
        if !clock.playing {
            self.free = Some(Free { anchor: self.now + i64::from(f), n: 0, step_frames: self.step_frames() });
        }
    }

    fn step(&mut self, f: u32, clock: &StepClock<'_>) {
        let chord_start = self.chord_start_now;
        if !chord_start {
            if self.steps_this_block >= self.max_steps_per_block {
                self.dropped_steps += 1;
                return;
            }
            self.steps_this_block += 1;
        }
        let c = self.now + i64::from(f);
        let length = if clock.playing {
            let Some(p) = clock.project_frame(f) else { return };
            let l = self.settings.rate.ticks();
            let slot = if chord_start {
                // the grid line nearest the key press (on a tie, the earlier one)
                let t = clock.tempo.frame_to_tick_f64(p, clock.rate);
                ((t / l as f64) - 0.5).ceil().max(0.0) as i64 * l
            } else {
                match self.grid {
                    Some((_, Some(g))) if g.offset == f => g.tick,
                    _ => clock.tempo.tick_at_frame(p, clock.rate).0 / l * l,
                }
            };
            let next = clock.tempo.tick_to_frame(Tick(slot + l), clock.rate);
            if chord_start && let Some(s) = clock.span_at(f) {
                self.skip = Some(Skip { due: c + (next - p), run: self.run_of(s.index) });
            }
            (next - p).max(1) as f64
        } else {
            let Some(mut fr) = self.free else { return };
            let due = fr.anchor + (fr.n as f64 * fr.step_frames).round() as i64;
            if due < c {
                // the free clock fell behind (a tempo or rate change): count from here
                fr.anchor = c;
                fr.n = 0;
            }
            fr.n += 1;
            self.free = Some(fr);
            // to the next step's frame, rounded as that step is (a full gate ends on it exactly)
            let next = fr.anchor + (fr.n as f64 * fr.step_frames).round() as i64;
            (next - c).max(1) as f64
        };
        let gate_frames = ((f64::from(self.settings.gate) * length).round() as i64).max(1);
        self.last_step = Some(c);
        let octaves = self.settings.octaves.clamp(1, MAX_OCTAVES);
        match self.settings.mode {
            Mode::Chord => {
                let o = self.pos.chord_octave % octaves;
                let mut keys = self.pitches();
                let mut played = 0;
                while keys != 0 && played < MAX_KEYS {
                    let pitch = keys.trailing_zeros() as u8;
                    keys &= keys - 1;
                    let v = u16::from(pitch) + 12 * u16::from(o);
                    if v <= 127 {
                        self.play(f, c, v as u8, pitch, gate_frames);
                    }
                    played += 1;
                }
                self.pos.chord_octave = (o + 1) % octaves;
            }
            Mode::AsPlayed => {
                if let Some((o, order, pitch)) = self.next_as_played(octaves) {
                    self.pos.last_played = Some((o, order));
                    self.play(f, c, pitch + 12 * o, pitch, gate_frames);
                }
            }
            mode => {
                let values = self.values(octaves);
                if values == 0 {
                    return;
                }
                let v = self.next_value(mode, values);
                self.pos.last = Some(v);
                if let Some(pitch) = (0..octaves).map(|o| i16::from(v) - 12 * i16::from(o)).find(|p| (0..=127).contains(p) && self.has_pitch(*p as u8)) {
                    self.play(f, c, v, pitch as u8, gate_frames);
                }
            }
        }
    }

    /// Every held pitch transposed by 0 … octaves−1 octaves, at most 127.
    fn values(&self, octaves: u8) -> u128 {
        let keys = self.pitches();
        (0..octaves).fold(0u128, |acc, o| acc | keys.checked_shl(12 * u32::from(o)).unwrap_or(0))
    }

    fn next_value(&mut self, mode: Mode, values: u128) -> u8 {
        let min = values.trailing_zeros() as u8;
        let max = (127 - values.leading_zeros()) as u8;
        let above = |l: u8| if l >= 127 { 0 } else { values & (!0u128 << (l + 1)) };
        let below = |l: u8| values & ((1u128 << l) - 1);
        let lowest = |m: u128| m.trailing_zeros() as u8;
        let highest = |m: u128| (127 - m.leading_zeros()) as u8;
        match (mode, self.pos.last) {
            (Mode::Random, _) => {
                self.rng ^= self.rng << 13;
                self.rng ^= self.rng >> 7;
                self.rng ^= self.rng << 17;
                let mut k = (self.rng % u64::from(values.count_ones())) as u32;
                let mut m = values;
                while k > 0 {
                    m &= m - 1;
                    k -= 1;
                }
                lowest(m)
            }
            (Mode::Down | Mode::DownUp, None) => {
                self.pos.descending = true;
                max
            }
            (_, None) => {
                self.pos.descending = false;
                min
            }
            (Mode::Up, Some(l)) => {
                let a = above(l);
                if a != 0 { lowest(a) } else { min }
            }
            (Mode::Down, Some(l)) => {
                let b = below(l);
                if b != 0 { highest(b) } else { max }
            }
            (_, Some(l)) => {
                // Up-down and Down-up: turn at either end, the turning point once
                if !self.pos.descending {
                    let a = above(l);
                    if a != 0 {
                        return lowest(a);
                    }
                    self.pos.descending = true;
                    let b = below(l);
                    if b != 0 { highest(b) } else { min }
                } else {
                    let b = below(l);
                    if b != 0 {
                        return highest(b);
                    }
                    self.pos.descending = false;
                    let a = above(l);
                    if a != 0 { lowest(a) } else { max }
                }
            }
        }
    }

    /// As played: keys in the order first pressed, octave by octave; the next after the last.
    fn next_as_played(&self, octaves: u8) -> Option<(u8, u64, u8)> {
        let mut first = [u64::MAX; 128];
        for p in self.presses.iter().flatten() {
            let slot = &mut first[usize::from(p.pitch)];
            *slot = (*slot).min(p.order);
        }
        let mut next: Option<(u8, u64, u8)> = None;
        let mut lowest: Option<(u8, u64, u8)> = None;
        for o in 0..octaves {
            for (pitch, &order) in first.iter().enumerate() {
                if order == u64::MAX || pitch + 12 * usize::from(o) > 127 {
                    continue;
                }
                let cand = (o, order, pitch as u8);
                if lowest.is_none_or(|l| (cand.0, cand.1) < (l.0, l.1)) {
                    lowest = Some(cand);
                }
                if self.pos.last_played.is_none_or(|lp| (cand.0, cand.1) > lp) && next.is_none_or(|n| (cand.0, cand.1) < (n.0, n.1)) {
                    next = Some(cand);
                }
            }
        }
        next.or(lowest)
    }

    /// Start a note of `value` for the key `pitch` (its latest press gives source, MIDI channel
    /// and velocity) and schedule its note-off.
    fn play(&mut self, f: u32, c: i64, value: u8, pitch: u8, gate_frames: i64) {
        let Some(p) = self.presses.iter().flatten().filter(|p| p.pitch == pitch).max_by_key(|p| p.order).copied() else { return };
        if self.out.len() + RESERVE >= self.out.capacity() {
            self.overflows += 1;
            return;
        }
        if self.n_pending == MAX_PENDING {
            // full (only after repeated re-alignments): end the earliest note now
            if let Some(i) = (0..MAX_PENDING).min_by_key(|&i| self.pending[i].map_or(i64::MAX, |q| q.at))
                && let Some(q) = self.pending[i].take()
            {
                self.n_pending -= 1;
                self.emit(TimedEvent::note_off(f, q.source, q.channel, q.note_id, q.pitch));
            }
        }
        let id = self.next_id;
        self.next_id = if id >= 0x7FFF_FFFE { 1 } else { id + 1 };
        self.emit(TimedEvent::note_on(f, p.source, p.channel, id, value, p.velocity));
        if let Some(slot) = self.pending.iter().position(Option::is_none) {
            self.pending[slot] = Some(Pending { at: c + gate_frames, source: p.source, channel: p.channel, note_id: id, pitch: value });
            self.n_pending += 1;
        }
    }

    /// Take over the live state of `old` (a plan swap): keys, pedals, position, clock and the
    /// notes still to end, keeping this stage's buffers. With `adopt_own_settings`, this
    /// stage's settings are queued, so a change between the two applies at the next block as a
    /// parameter change does; without, it plays on with `old`'s (and what `old` had queued).
    pub fn take_live_state(&mut self, old: &mut Arp, adopt_own_settings: bool) {
        // this stage's settings (the new plan's) win over any the old one still had queued
        self.queued = if adopt_own_settings { Some(self.settings) } else { old.queued };
        old.queued = None;
        self.settings = old.settings;
        std::mem::swap(&mut self.presses, &mut old.presses);
        self.n_presses = std::mem::take(&mut old.n_presses);
        self.order = old.order;
        std::mem::swap(&mut self.pedal, &mut old.pedal);
        std::mem::swap(&mut self.untracked, &mut old.untracked);
        self.untracked_all = std::mem::take(&mut old.untracked_all);
        std::mem::swap(&mut self.taken, &mut old.taken);
        self.taken_next = old.taken_next;
        std::mem::swap(&mut self.pending, &mut old.pending);
        self.n_pending = std::mem::take(&mut old.n_pending);
        self.pos = old.pos;
        self.rng = old.rng;
        self.chords = old.chords;
        self.next_id = old.next_id;
        self.now = old.now;
        self.last_step = old.last_step;
        self.free = old.free;
        self.skip = old.skip;
        self.last_run = old.last_run;
        self.last_proj_end = old.last_proj_end;
        self.was_playing = old.was_playing;
        self.frames_per_tick = old.frames_per_tick;
        self.dropped_keys = old.dropped_keys;
        self.dropped_steps = old.dropped_steps;
        self.overflows = old.overflows;
        self.reported = old.reported;
    }
}

/// A note to arpeggiate, or one step written out ([`arpeggiate`]): ticks, pitch, velocity and
/// MIDI channel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WrittenNote {
    pub tick: i64,
    pub duration: i64,
    pub pitch: u8,
    pub velocity: f32,
    pub channel: u8,
}

/// The arpeggio of `notes`, written out (the piano roll's Arpeggiate, CORE-09 slice 5): the
/// steps the stage plays with `settings` (switched on) when the transport plays `notes` once
/// from tick 0 at the tempo map `tempo`, up to `length` ticks. It runs the stage itself, so the
/// notes are the ones it plays: a step on its frame's tick, its end rounded to the nearest tick
/// (at least one tick long) and cut at `length`. Off the audio thread (allocates).
pub fn arpeggiate(notes: &[WrittenNote], settings: ArpSettings, tempo: &TempoMap, rate: SampleRate, length: i64) -> Vec<WrittenNote> {
    const BLOCK: u32 = 4096;
    let end = tempo.tick_to_frame(Tick(length.max(1)), rate).max(1);
    let mut input: Vec<(i64, TimedEvent)> = Vec::with_capacity(notes.len() * 2);
    for (i, n) in notes.iter().enumerate() {
        let id = i as u32 + 1;
        let on = tempo.tick_to_frame(Tick(n.tick), rate);
        let off = tempo.tick_to_frame(Tick((n.tick + n.duration.max(1)).min(length)), rate).max(on + 1);
        input.push((on, TimedEvent::note_on(0, EventSource::Transport, n.channel & 15, id, n.pitch & 127, n.velocity)));
        input.push((off, TimedEvent::note_off(0, EventSource::Transport, n.channel & 15, id, n.pitch & 127)));
    }
    input.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.schedule_cmp(&b.1)));
    let mut arp = Arp::new(ArpSettings { on: true, ..settings });
    arp.prepare_for(input.len() + 16, BLOCK as usize, rate.as_f64());
    let mut started: Vec<(u32, i64, TimedEvent)> = Vec::new();
    let mut written: Vec<(i64, i64, TimedEvent)> = Vec::new();
    let (mut at, mut next) = (0i64, 0usize);
    let mut block: Vec<TimedEvent> = Vec::new();
    // the pattern once; at its end the stage is switched off, which ends the notes still
    // sounding there (a written note ends at the pattern's end at the latest)
    loop {
        let playing = at < end;
        let n = if playing { (end - at).min(i64::from(BLOCK)) as u32 } else { 1 };
        block.clear();
        while playing && next < input.len() && input[next].0 < at + i64::from(n) {
            block.push(TimedEvent { frame: (input[next].0 - at) as u32, ..input[next].1 });
            next += 1;
        }
        if !playing {
            arp.queue_settings(ArpSettings { on: false, ..arp.settings });
        }
        let clock = if playing { StepClock::playing(n, at, tempo, rate) } else { StepClock::stopped(n, at, tempo, rate) };
        for e in arp.run(&block, &[], &clock) {
            let frame = at + i64::from(e.frame);
            match e.kind {
                EventKind::NoteOn { note_id, .. } => started.push((note_id, frame, *e)),
                EventKind::NoteOff { note_id, .. } => {
                    if let Some(k) = started.iter().position(|(id, _, _)| *id == note_id) {
                        let (_, on, ev) = started.swap_remove(k);
                        written.push((on, frame, ev));
                    }
                }
                _ => {}
            }
        }
        if !playing {
            break;
        }
        at += i64::from(n);
    }
    written.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.schedule_cmp(&b.2)));
    let tick_of = |frame: i64| tempo.first_tick_at_or_after_frame(frame, rate).0;
    written
        .into_iter()
        .filter(|(on, _, _)| *on < end)
        .filter_map(|(on, off, ev)| {
            let EventKind::NoteOn { pitch, velocity, .. } = ev.kind else { return None };
            let tick = tick_of(on).min(length - 1);
            let off_tick = (tempo.frame_to_tick_f64(off, rate).round() as i64).min(length);
            Some(WrittenNote { tick, duration: (off_tick - tick).max(1), pitch, velocity, channel: ev.channel })
        })
        .collect()
}

impl Processor for Arp {
    fn type_id(&self) -> &'static str {
        TYPE_ID
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn migrate_from(&mut self, old: &mut dyn Processor) {
        if let Some(old) = old.as_any_mut().downcast_mut::<Arp>() {
            self.take_live_state(old, true);
        }
    }
    fn descriptors(&self) -> &'static [ParamDescriptor] {
        &DESCRIPTORS
    }
    fn prepare(&mut self, spec: &PrepareSpec) -> Result<(), PrepareError> {
        if !spec.is_valid() {
            return Err(PrepareError::UnsupportedSampleRate);
        }
        self.prepare_for(DEFAULT_INPUT_CAPACITY, spec.max_frames, spec.sample_rate);
        Ok(())
    }
    /// Never called by the engine: the arpeggiator changes events, not audio ([`Arp::run`]).
    fn process(&mut self, _ctx: &mut ProcessContext<'_>) {}
    fn reset(&mut self) {
        self.clear_all();
    }
    fn param(&self, id: ParamId) -> Option<f32> {
        self.settings.normalized(id.0)
    }
    fn set_param(&mut self, id: ParamId, normalized: f32) -> bool {
        self.settings.set_normalized(id.0, normalized)
    }
    fn save_state(&self) -> Vec<u8> {
        serde_json::to_vec(&self.settings).unwrap_or_default()
    }
    fn load_state(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.settings = parse_settings(bytes)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
