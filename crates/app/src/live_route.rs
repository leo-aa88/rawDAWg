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

use rawdawg_audio_engine::timing::{JitterBuffer, place_event};
use rawdawg_audio_engine::{LiveInput, LiveInputSender};
use rawdawg_midi::{LiveTap, MidiClock, MidiTime, TapFactory};
use rawdawg_types::ChannelId;
use rawdawg_types::events::{EventKind, TimedEvent};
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
        self.lock().target = Some((sender, sample_rate));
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

    /// The tap of one MIDI device: its clock and its jitter buffer live on its thread.
    pub fn tap(self: &Arc<Self>) -> LiveTap {
        let route = self.clone();
        let (mut clock, mut jitter) = (MidiClock::default(), JitterBuffer::default());
        Box::new(move |event, time| route.deliver(&mut clock, &mut jitter, event, time))
    }

    pub fn tap_factory(self: &Arc<Self>) -> TapFactory {
        let route = self.clone();
        Arc::new(move |_source| route.tap())
    }

    /// Place a timed event on the audio stream and queue it for the engine. `false` leaves the
    /// event to the UI thread: no engine, no channel, a controller the UI handles, an engine
    /// that has not rendered yet, or a full queue (counted by the engine).
    pub fn deliver(&self, clock: &mut MidiClock, jitter: &mut JitterBuffer, event: &TimedEvent, time: MidiTime) -> bool {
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
        let Some((sender, sample_rate)) = st.target.as_mut() else { return false };
        let stamp = sender.status().block_stamp();
        if stamp.frames == 0 {
            return false;
        }
        let wall = clock.wall_time(time);
        let stream_frame = place_event(jitter, stamp.start_frame, stamp.wall_us, stamp.frames, *sample_rate, wall, rawdawg_rt::clock::now_us());
        sender.send(LiveInput { channel, event: *event, stream_frame })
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
        // before the engine rendered a block there is no stream clock to place the note on
        route.set_destination(Some(channel), 0);
        assert!(!tap(&on, now()), "left to the UI thread until the engine runs");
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
        let (mut clock, mut jitter) = (MidiClock::default(), JitterBuffer::default());
        let src = EventSource::MidiDevice(0);
        let cc = |cc: u8| TimedEvent::new(0, src, 0, EventKind::Control { cc, value: 1.0 });
        let on = TimedEvent::note_on(0, src, 0, 1, 60, 0.8);
        // no channel selected: nothing can play it
        route.set_destination(None, 0);
        assert!(!route.deliver(&mut clock, &mut jitter, &on, now()));
        // a mapped controller is the UI's (it moves a parameter); the sustain pedal is not
        route.set_destination(Some(channel), control_mask([74]));
        assert!(!route.deliver(&mut clock, &mut jitter, &cc(74), now()), "mapped CC 74 stays with the UI");
        assert!(route.deliver(&mut clock, &mut jitter, &cc(64), now()), "the pedal travels with the notes");
        assert!(route.deliver(&mut clock, &mut jitter, &on, now()));
        // while MIDI learn waits, every controller is the UI's; notes still play
        route.set_destination(Some(channel), u128::MAX);
        assert!(!route.deliver(&mut clock, &mut jitter, &cc(64), now()));
        assert!(route.deliver(&mut clock, &mut jitter, &on, now()));
        // events rawDAWg makes itself carry no time and are the UI's
        assert!(!route.deliver(&mut clock, &mut jitter, &on, MidiTime::UNTIMED));
        // audio stops: the route lets go and the UI gets everything again
        route.disconnect();
        assert!(!route.is_connected());
        assert!(!route.deliver(&mut clock, &mut jitter, &on, now()));
        assert_eq!(handle.status.live_input_overflows.get(), 0);
    }

    #[test]
    fn a_full_queue_hands_the_event_back_and_is_counted() {
        let (mut engine, handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), 0);
        let (mut clock, mut jitter) = (MidiClock::default(), JitterBuffer::default());
        let bend = TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::PitchBend { value: 0.1 });
        // the engine is not rendering (a stalled device): the queue fills up
        let capacity = EngineLimits::DEFAULT.max_control_messages_per_queue as usize;
        let delivered = (0..capacity + 10).filter(|_| route.deliver(&mut clock, &mut jitter, &bend, now())).count();
        assert_eq!(delivered, capacity, "the queue holds what it was built for");
        assert_eq!(handle.status.live_input_overflows.get(), 10, "the rest is counted, not lost silently");
        // the engine drains it in one block and the route works again
        render(&mut engine, 1);
        assert!(route.deliver(&mut clock, &mut jitter, &bend, now()));
    }
}
