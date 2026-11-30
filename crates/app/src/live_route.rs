//! The direct route from MIDI device threads to the audio engine.
//!
//! A note used to wait for the UI thread: the device thread queued it, the UI polled the queue
//! once per frame (16–33 ms apart) and only then sent it to the engine, and the jitter buffer
//! held every note by that worst case so their spacing stayed even. Here the device's own
//! thread places the event on the audio stream and queues it for the engine, so the latency is
//! one audio block plus a small margin, whatever the UI is doing (a slow frame, a file dialog).
//!
//! Threads: MIDI device threads and the UI thread share [`LiveRoute`] behind a mutex (neither
//! is real-time; the lock is held for a few instructions). The audio thread never touches it:
//! it pops the lock-free queue whose sending end lives here.
//!
//! **One ordered stream per source.** While the route has an engine and a channel, every timed
//! note event of a device goes through this one queue and nowhere else, so a release can never
//! overtake its note. When the queue is full the event is dropped (counted), and the source is
//! cancelled on the same queue (a reserved slot): everything of that device sent before the
//! drop is released, and its events resume after the cancellation. Ending a device (disable,
//! unplug) is a cancellation on the same queue too, sent after its thread has stopped.

use rawdawg_audio_engine::LiveInputSender;
use rawdawg_audio_engine::timing::{JitterBuffer, place_event};
use rawdawg_midi::{LiveTap, MidiClock, MidiTime, TapFactory};
use rawdawg_types::ChannelId;
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Default)]
struct RouteState {
    /// The running engine's live input and its sample rate.
    target: Option<(LiveInputSender, u32)>,
    /// The channel live input plays (the selected one).
    channel: Option<ChannelId>,
    /// Controller numbers the UI handles itself (one bit per CC number): those mapped to a
    /// parameter, or all of them while MIDI learn waits for a controller.
    ui_controls: u128,
    /// Sources whose events were dropped and whose cancellation could not be queued yet: they
    /// send nothing more until it is.
    unresolved: Vec<EventSource>,
}

/// What a device's thread keeps to place its events: its clock mapped onto the process clock,
/// its jitter buffer, and the stream frame of its last event.
#[derive(Default)]
pub struct SourceTiming {
    clock: MidiClock,
    jitter: JitterBuffer,
    last_frame: Option<u64>,
}

impl SourceTiming {
    /// The frame for an event placed at `placed`: never before the source's previous event and
    /// never on its frame. Events of one frame are sorted by kind (releases first), so a note-on
    /// and its note-off on one frame (two messages of one USB packet carry the same timestamp)
    /// would leave the note stuck; one frame later (21 µs at 48 kHz) keeps the source's order.
    fn after_last(&mut self, placed: u64) -> u64 {
        let frame = self.last_frame.map_or(placed, |last| placed.max(last + 1));
        self.last_frame = Some(frame);
        frame
    }
}

#[derive(Default)]
pub struct LiveRoute {
    state: Mutex<RouteState>,
}

impl LiveRoute {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> MutexGuard<'_, RouteState> {
        // a panic elsewhere must not silence the keyboard: the state is plain data
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Point the route at a running engine.
    pub fn connect(&self, sender: LiveInputSender, sample_rate: u32) {
        let mut st = self.lock();
        st.target = Some((sender, sample_rate));
        // a new engine has nothing of the old one's to cancel
        st.unresolved.clear();
    }

    /// End everything from `source` in the engine, ordered after every event the source sent
    /// through the route: for a device that was disabled or unplugged (call it once its thread
    /// has stopped). `false` when no engine is connected: the caller cancels another way.
    pub fn cancel(&self, source: EventSource) -> bool {
        let mut st = self.lock();
        let RouteState { target, unresolved, .. } = &mut *st;
        let Some((sender, _)) = target.as_mut() else { return false };
        unresolved.retain(|s| *s != source);
        if !sender.send_cancel(source) {
            // completely full: the next event of the source tries again first
            unresolved.push(source);
        }
        true
    }

    /// No engine runs: events go back to the UI thread (which plays nothing either, but shows
    /// the keys).
    pub fn disconnect(&self) {
        self.lock().target = None;
    }

    #[cfg(test)]
    pub fn is_connected(&self) -> bool {
        self.lock().target.is_some()
    }

    /// Items waiting in the connected engine's live queue (0 without one).
    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.lock().target.as_ref().map_or(0, |(s, _)| s.capacity() - s.free_slots())
    }

    /// What the UI last decided: the channel that plays and the controllers it keeps.
    #[cfg(test)]
    pub fn destination(&self) -> (Option<ChannelId>, u128) {
        let st = self.lock();
        (st.channel, st.ui_controls)
    }

    /// What the UI decides each frame: the channel that plays, and the controllers it keeps.
    pub fn set_destination(&self, channel: Option<ChannelId>, ui_controls: u128) {
        let mut st = self.lock();
        st.channel = channel;
        st.ui_controls = ui_controls;
    }

    /// The tap of one MIDI device: its timing lives on its thread.
    pub fn tap(self: &Arc<Self>) -> LiveTap {
        let route = self.clone();
        let mut timing = SourceTiming::default();
        Box::new(move |event, time| route.deliver(&mut timing, event, time))
    }

    pub fn tap_factory(self: &Arc<Self>) -> TapFactory {
        let route = self.clone();
        Arc::new(move |_source| route.tap())
    }

    /// Place a timed event on the audio stream and queue it for the engine. `true` when the
    /// route took the event (queued it, or dropped it on overflow: counted, and the source is
    /// cancelled). `false` leaves the event to the UI thread, which only happens where the UI
    /// is the right place or nothing could play it: no engine, no channel, a controller the UI
    /// handles, or an event rawDAWg made itself (untimed).
    pub fn deliver(&self, timing: &mut SourceTiming, event: &TimedEvent, time: MidiTime) -> bool {
        if time.is_untimed() {
            return false;
        }
        let mut st = self.lock();
        if let EventKind::Control { cc, .. } = event.kind
            && st.ui_controls & (1u128 << (cc & 0x7F)) != 0
        {
            return false;
        }
        let Some(channel) = st.channel else { return false };
        let RouteState { target, unresolved, .. } = &mut *st;
        let Some((sender, sample_rate)) = target.as_mut() else { return false };
        let source = event.source;
        // a source that lost an event is cancelled before it sends again
        if unresolved.contains(&source) {
            if !sender.send_cancel(source) {
                sender.status().live_input_overflows.incr();
                return true;
            }
            unresolved.retain(|s| *s != source);
        }
        // no stamp (the engine has not rendered yet, or a reader kept meeting the writer): as
        // soon as possible, which the engine counts as late if its block has passed
        let placed = match sender.status().block_stamp() {
            Some(stamp) => place_event(&mut timing.jitter, stamp.start_frame, stamp.wall_us, stamp.frames, *sample_rate, timing.clock.wall_time(time), rawdawg_rt::clock::now_us()),
            None => 0,
        };
        let stream_frame = timing.after_last(placed);
        if !sender.send_event(channel, *event, stream_frame) && !sender.send_cancel(source) {
            unresolved.push(source);
        }
        true
    }
}

/// The bit set of controller numbers in `ccs`.
pub fn control_mask(ccs: impl IntoIterator<Item = u8>) -> u128 {
    ccs.into_iter().fold(0u128, |m, cc| m | (1u128 << (cc & 0x7F)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawdawg_audio_engine::Engine;
    use rawdawg_types::events::EventSource;
    use rawdawg_types::limits::EngineLimits;
    use rawdawg_types::units::SampleRate;

    const SR: u32 = 48_000;
    const BLOCK: usize = 64;

    /// An engine with the default project's synth channel, and the route into it.
    fn rig() -> (Engine, rawdawg_audio_engine::EngineHandle, Arc<LiveRoute>, ChannelId) {
        let limits = EngineLimits::DEFAULT;
        let rate = SampleRate::new(SR).unwrap();
        let (mut engine, mut handle) = Engine::new(rate, 8192, &limits);
        let mut project = rawdawg_project::Project::new_default("route", serde_json::json!({}));
        project.sample_rate_hz = rate;
        let plan = rawdawg_audio_engine::plan::compile(&project, 1, 8192, &limits, &std::collections::HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        engine.install_plan(plan);
        let route = LiveRoute::new();
        route.connect(handle.take_live_input().expect("an engine has one live input"), SR);
        assert!(handle.take_live_input().is_none(), "taken once");
        (engine, handle, route, project.channels[0].id)
    }

    fn render(engine: &mut Engine, blocks: usize) -> f32 {
        let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
        let mut peak = 0.0f32;
        for _ in 0..blocks {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            peak = l.iter().chain(r.iter()).fold(peak, |p, v| p.max(v.abs()));
        }
        peak
    }

    fn now() -> MidiTime {
        let t = rawdawg_rt::clock::now_us();
        MidiTime { device_us: t, arrival_us: t }
    }

    #[test]
    fn a_note_reaches_the_engine_from_the_device_thread_without_the_ui() {
        let (mut engine, handle, route, channel) = rig();
        let mut tap = route.tap();
        let src = EventSource::MidiDevice(0);
        let on = TimedEvent::note_on(0, src, 0, 1, 69, 0.9);
        route.set_destination(Some(channel), 0);
        assert_eq!(render(&mut engine, 2), 0.0, "silence before any note");
        // the device thread delivers; nothing else runs in between but the audio callback
        assert!(tap(&on, now()), "delivered by the device thread");
        assert!(render(&mut engine, 40) > 0.01, "the note sounds");
        assert_eq!(handle.status.late_events.get(), 0, "placed ahead of the engine, not late");
        assert_eq!(handle.status.dropped_events.get(), 0);
        // its release too, and the note dies away
        assert!(tap(&TimedEvent::note_off(0, src, 0, 1, 69), now()));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "released");
    }

    #[test]
    fn the_ui_keeps_what_is_its_own_and_the_route_says_so() {
        let (mut engine, handle, route, channel) = rig();
        render(&mut engine, 1);
        let mut timing = SourceTiming::default();
        let src = EventSource::MidiDevice(0);
        let cc = |cc: u8| TimedEvent::new(0, src, 0, EventKind::Control { cc, value: 1.0 });
        let on = TimedEvent::note_on(0, src, 0, 1, 60, 0.8);
        // no channel selected: nothing can play it
        route.set_destination(None, 0);
        assert!(!route.deliver(&mut timing, &on, now()));
        // a mapped controller is the UI's (it moves a parameter); the sustain pedal is not
        route.set_destination(Some(channel), control_mask([74]));
        assert!(!route.deliver(&mut timing, &cc(74), now()), "mapped CC 74 stays with the UI");
        assert!(route.deliver(&mut timing, &cc(64), now()), "the pedal travels with the notes");
        assert!(route.deliver(&mut timing, &on, now()));
        // while MIDI learn waits, every controller is the UI's; notes still play
        route.set_destination(Some(channel), u128::MAX);
        assert!(!route.deliver(&mut timing, &cc(64), now()));
        assert!(route.deliver(&mut timing, &on, now()));
        // events rawDAWg makes itself carry no time and are the UI's
        assert!(!route.deliver(&mut timing, &on, MidiTime::UNTIMED));
        // audio stops: the route lets go and the UI gets everything again
        route.disconnect();
        assert!(!route.is_connected());
        assert!(!route.deliver(&mut timing, &on, now()));
        assert_eq!(handle.status.live_input_overflows.get(), 0);
    }

    #[test]
    fn a_note_sent_before_the_engine_ran_plays_in_its_first_block() {
        let (mut engine, handle, route, channel) = rig();
        let mut tap = route.tap();
        route.set_destination(Some(channel), 0);
        // no block rendered: no stamp to place it with, so as soon as possible, on the same
        // queue as everything after it (never through the UI, where a release could pass it)
        assert!(tap(&TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 69, 0.9), now()));
        assert!(render(&mut engine, 40) > 0.01);
        assert_eq!(handle.status.late_events.get(), 0, "its block had not passed");
    }

    /// Fill the live queue with pitch bends from another device, as a stalled audio device would.
    fn stall(route: &LiveRoute) -> usize {
        let mut timing = SourceTiming::default();
        let bend = TimedEvent::new(0, EventSource::MidiDevice(9), 0, EventKind::PitchBend { value: 0.1 });
        let mut n = 0;
        while route.lock().target.as_ref().is_some_and(|(s, _)| s.free_slots() > rawdawg_audio_engine::engine::LIVE_CANCEL_RESERVE) {
            assert!(route.deliver(&mut timing, &bend, now()));
            n += 1;
        }
        n
    }

    #[test]
    fn a_release_never_overtakes_its_note_when_the_queue_overflows() {
        // the reviewer's case: the queue is full when the note-on comes; a block frees a slot;
        // the note-off arrives. The note-on used to go to the UI (and start later, for good)
        let (mut engine, handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), 0);
        let mut tap = route.tap();
        let src = EventSource::MidiDevice(0);
        // a note held from before the stall, delivered normally
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now()));
        assert!(render(&mut engine, 20) > 0.01);
        stall(&route);
        let before = handle.status.live_input_overflows.get();
        assert!(tap(&TimedEvent::note_on(0, src, 0, 2, 64, 0.9), now()), "taken by the route (dropped), not handed to the UI");
        assert_eq!(handle.status.live_input_overflows.get(), before + 1, "the drop is counted");
        render(&mut engine, 1);
        assert!(tap(&TimedEvent::note_off(0, src, 0, 2, 64), now()));
        // everything drains; the source was cancelled after the drop: nothing of it sustains,
        // neither the dropped note nor the one held from before
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "a note of the overflowed source is still sounding");
        // and it plays normally again afterwards
        assert!(tap(&TimedEvent::note_on(0, src, 0, 3, 67, 0.9), now()));
        assert!(render(&mut engine, 20) > 0.01);
    }

    #[test]
    fn a_source_that_could_not_be_cancelled_sends_nothing_until_it_is() {
        let (mut engine, handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), 0);
        let mut tap = route.tap();
        let src = EventSource::MidiDevice(0);
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now()));
        stall(&route);
        // the reserve used up as well: the queue is completely full
        while route.lock().target.as_mut().is_some_and(|(s, _)| s.send_cancel(EventSource::MidiDevice(9))) {}
        assert!(tap(&TimedEvent::note_on(0, src, 0, 2, 64, 0.9), now()));
        assert_eq!(route.lock().unresolved, vec![src], "waiting to be cancelled");
        let dropped = handle.status.live_input_overflows.get();
        assert!(tap(&TimedEvent::note_off(0, src, 0, 1, 60), now()), "dropped too: no room for the cancel yet");
        assert_eq!(handle.status.live_input_overflows.get(), dropped + 1);
        // room again: the cancel goes first, then the source's events
        render(&mut engine, 8);
        assert!(tap(&TimedEvent::note_on(0, src, 0, 3, 67, 0.9), now()));
        assert!(route.lock().unresolved.is_empty());
        assert!(tap(&TimedEvent::note_off(0, src, 0, 3, 67), now()));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "note 1 lost its release in the overflow; the cancel ended it");
    }

    #[test]
    fn a_note_on_and_its_release_with_one_timestamp_keep_their_order() {
        let (mut engine, _handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), 0);
        let mut tap = route.tap();
        let src = EventSource::MidiDevice(0);
        // a very short hit: both messages in one USB packet, one timestamp
        let t = now();
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), t));
        assert!(tap(&TimedEvent::note_off(0, src, 0, 1, 60), t));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "the release was sorted before its note and the note stuck");
        let mut timing = SourceTiming::default();
        assert_eq!([100, 100, 90, 300].map(|f| timing.after_last(f)), [100, 101, 102, 300], "one source's frames only move forward");
    }

    #[test]
    fn ending_a_device_cancels_it_after_everything_it_sent() {
        let (mut engine, _handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), 0);
        let mut tap = route.tap();
        let src = EventSource::MidiDevice(0);
        // a note queued for this very block, and the device is disabled before the block runs
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now()));
        drop(tap);
        assert!(route.cancel(src));
        assert_eq!(render(&mut engine, 40), 0.0, "the note must not start after its device was ended");
        // without an engine the caller is told to cancel another way
        route.disconnect();
        assert!(!route.cancel(src));
    }
}
