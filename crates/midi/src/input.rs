//! midir-backed input manager. Each device's callback thread parses its messages and offers
//! every event to a [`LiveTap`] (the direct route to the audio engine), then queues it for the
//! coordinator thread, which shows it, maps controllers and plays whatever the tap did not.
//!
//! Notes therefore do not wait for the coordinator (the UI frame) to reach the engine.

use crate::parser::MidiParser;
use midir::{Ignore, MidiInput as MidirInput, MidiInputConnection, MidiInputPort};
use rawdawg_rt::queue::{ControlQueue, QueueConsumer, QueueProducer};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One parsed MIDI event as queued by a device thread for the coordinator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MidiEvent {
    pub event: TimedEvent,
    pub time: MidiTime,
    /// The device thread's [`LiveTap`] dealt with this event (delivered it, or found nothing
    /// that could play it): show it, do not play it.
    pub routed: bool,
}

/// Called on a device's thread for every event it receives, before the coordinator sees it.
/// Returns whether it delivered the event (the coordinator then only displays it). It may
/// lock and allocate (a device thread is not the audio thread) but should be quick.
pub type LiveTap = Box<dyn FnMut(&TimedEvent, MidiTime) -> bool + Send>;

/// Makes the tap of a device from its source index (`EventSource::MidiDevice(index)`) and its
/// name (the port name, as in [`MidiDeviceInfo::name`]).
pub type TapFactory = std::sync::Arc<dyn Fn(u16, &str) -> LiveTap + Send + Sync>;

/// What a device's callback thread owns.
struct DeviceThread {
    producer: QueueProducer<MidiEvent>,
    parser: MidiParser,
    source: EventSource,
    tap: Option<LiveTap>,
}

impl DeviceThread {
    /// One message from the device: parse, offer each event to the tap, queue it.
    fn receive(&mut self, timestamp_us: u64, bytes: &[u8]) {
        let time = MidiTime { device_us: timestamp_us, arrival_us: rawdawg_rt::clock::now_us() };
        for (channel, kind) in self.parser.feed(bytes) {
            let event = TimedEvent::new(0, self.source, channel, kind);
            let routed = self.tap.as_mut().is_some_and(|tap| tap(&event, time));
            let _ = self.producer.push(MidiEvent { event, time, routed });
        }
    }
}

/// When a MIDI message happened: the device's timestamp and its arrival on the process clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct MidiTime {
    pub device_us: u64,
    pub arrival_us: u64,
}

impl MidiTime {
    /// Events rawDAWg makes itself (the releases after a disconnect): play them at once.
    pub const UNTIMED: MidiTime = MidiTime { device_us: 0, arrival_us: 0 };

    pub fn is_untimed(&self) -> bool {
        *self == Self::UNTIMED
    }
}

/// Maps one device's timestamps onto the process clock. Delivery only ever delays a message,
/// so the smallest `arrival − stamp` seen is the clocks' offset (plus the fastest delivery);
/// it may relax by 100 µs per second to follow drift, and a jump of more than a second (the
/// device clock restarted) starts the estimate again.
#[derive(Clone, Copy, Debug, Default)]
pub struct MidiClock {
    offset: Option<i64>,
    last_arrival_us: u64,
}

impl MidiClock {
    /// Process-clock time at which the message stamped `t.device_us` was sent (never later
    /// than its arrival).
    pub fn wall_time(&mut self, t: MidiTime) -> u64 {
        let observed = t.arrival_us as i64 - t.device_us as i64;
        let offset = match self.offset {
            Some(o) if (observed - o).abs() <= 1_000_000 => {
                let relaxed = o + (t.arrival_us.saturating_sub(self.last_arrival_us) / 10_000) as i64;
                relaxed.min(observed)
            }
            _ => observed,
        };
        self.offset = Some(offset);
        self.last_arrival_us = t.arrival_us;
        ((t.device_us as i64 + offset).max(0) as u64).min(t.arrival_us)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MidiDeviceInfo {
    /// Opaque stable id from midir.
    pub id: String,
    pub name: String,
    pub connected: bool,
    pub enabled: bool,
    /// Small index used as `EventSource::MidiDevice(index)`.
    pub source_index: u16,
    pub messages: u64,
    pub dropped: u64,
}

/// Notes a device holds, as the coordinator has seen them: (channel, pitch, note id).
#[derive(Default)]
struct HeldNotes(Vec<(u8, u8, u32)>);

impl HeldNotes {
    fn track(&mut self, event: &TimedEvent) {
        match event.kind {
            EventKind::NoteOn { note_id, pitch, .. } if self.0.len() < 1024 => self.0.push((event.channel, pitch, note_id)),
            EventKind::NoteOff { note_id, .. } => self.0.retain(|h| h.2 != note_id),
            _ => {}
        }
    }

    /// Note-offs for everything still held (which is then held no more).
    fn release_all(&mut self, source: EventSource) -> Vec<TimedEvent> {
        std::mem::take(&mut self.0).into_iter().map(|(ch, pitch, note_id)| TimedEvent::new(0, source, ch, EventKind::NoteOff { note_id, pitch })).collect()
    }
}

struct Connection {
    /// The open port; `None` while the device is unplugged (its thread stopped).
    conn: Option<MidiInputConnection<DeviceThread>>,
    consumer: QueueConsumer<MidiEvent>,
    held: HeldNotes,
    info: MidiDeviceInfo,
    /// Unplugged and stopped, its end not reported yet (by the next `poll`).
    ended: bool,
}

/// Owns midir connections. All methods run on the coordinator/UI thread.
pub struct MidiInputManager {
    connections: HashMap<String, Connection>,
    /// Devices present at the last scan.
    present: Vec<(String, String)>,
    next_source: u16,
    source_by_id: HashMap<String, u16>,
    available: bool,
    last_error: Option<String>,
    queue_capacity: usize,
    tap_factory: Option<TapFactory>,
}

impl Default for MidiInputManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MidiInputManager {
    pub fn new() -> Self {
        // the clock the arrival stamps use, fixed before any device thread runs
        rawdawg_rt::clock::init();
        let mut m = Self {
            connections: HashMap::new(),
            present: Vec::new(),
            next_source: 0,
            source_by_id: HashMap::new(),
            available: false,
            last_error: None,
            queue_capacity: 1024,
            tap_factory: None,
        };
        m.rescan();
        m
    }

    /// A manager whose devices offer every event to a tap on their own thread (the direct
    /// route to the audio engine). Applies to devices enabled afterwards.
    pub fn with_tap(factory: TapFactory) -> Self {
        let mut m = Self::new();
        m.tap_factory = Some(factory);
        m
    }

    fn client() -> Result<MidirInput, String> {
        let mut input = MidirInput::new("rawDAWg").map_err(|e| e.to_string())?;
        input.ignore(Ignore::ActiveSense | Ignore::Time);
        Ok(input)
    }

    /// Whether a MIDI backend could be initialized at all (false on headless systems).
    pub fn is_available(&self) -> bool {
        self.available
    }
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Enumerate ports. An enabled device that is gone is stopped (its connection closed, so
    /// nothing of it can follow) and its end is reported by the next [`Self::poll`]; one that
    /// is back is connected again.
    pub fn rescan(&mut self) {
        match Self::client() {
            Ok(input) => {
                self.available = true;
                self.last_error = None;
                self.present = input.ports().iter().filter_map(|p| Some((p.id(), input.port_name(p).ok()?))).collect();
            }
            Err(e) => {
                self.available = false;
                self.last_error = Some(e);
                self.present.clear();
            }
        }
        let present_ids: Vec<String> = self.present.iter().map(|(id, _)| id.clone()).collect();
        for id in self.apply_presence(&present_ids) {
            if let Ok((conn, consumer, name)) = self.open_port(&id)
                && let Some(c) = self.connections.get_mut(&id)
            {
                c.conn = Some(conn);
                c.consumer = consumer;
                c.info.name = name;
                c.info.connected = true;
            }
        }
    }

    /// The connection-lifetime transitions for the ports present now: an enabled device that
    /// went away is stopped and marked ended (the same end as disabling it, whether or not
    /// keys are down: a note held by the sustain pedal has no key down). Returns the enabled
    /// devices that are back and can be connected again.
    fn apply_presence(&mut self, present_ids: &[String]) -> Vec<String> {
        let mut back = Vec::new();
        for (id, c) in self.connections.iter_mut() {
            let present = present_ids.contains(id);
            if c.info.connected && !present {
                if let Some(conn) = c.conn.take() {
                    let _ = conn.close();
                }
                c.info.connected = false;
                c.ended = true;
            } else if !c.info.connected && present && !c.ended {
                back.push(id.clone());
            }
        }
        back
    }

    fn source_for(&mut self, id: &str) -> u16 {
        if let Some(s) = self.source_by_id.get(id) {
            return *s;
        }
        let s = self.next_source;
        self.next_source = self.next_source.wrapping_add(1);
        self.source_by_id.insert(id.to_owned(), s);
        s
    }

    /// Devices known (present now or previously connected).
    pub fn devices(&self) -> Vec<MidiDeviceInfo> {
        let mut out: Vec<MidiDeviceInfo> = Vec::new();
        for (id, name) in &self.present {
            if let Some(c) = self.connections.get(id) {
                out.push(c.info.clone());
            } else {
                out.push(MidiDeviceInfo {
                    id: id.clone(),
                    name: name.clone(),
                    connected: true,
                    enabled: false,
                    source_index: *self.source_by_id.get(id).unwrap_or(&u16::MAX),
                    messages: 0,
                    dropped: 0,
                });
            }
        }
        for (id, c) in &self.connections {
            if !self.present.iter().any(|(pid, _)| pid == id) {
                out.push(c.info.clone());
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Open a port with a fresh device thread (and tap) and its queue.
    fn open_port(&mut self, id: &str) -> Result<(MidiInputConnection<DeviceThread>, QueueConsumer<MidiEvent>, String), String> {
        let input = Self::client()?;
        let port: MidiInputPort = input.ports().into_iter().find(|p| p.id() == id).ok_or_else(|| format!("MIDI device {id} is not connected"))?;
        let name = input.port_name(&port).unwrap_or_else(|_| id.to_owned());
        let (producer, consumer) = ControlQueue::create::<MidiEvent>(self.queue_capacity);
        let source_index = self.source_for(id);
        let thread = DeviceThread {
            producer,
            parser: MidiParser::new(),
            source: EventSource::MidiDevice(source_index),
            tap: self.tap_factory.as_ref().map(|make| make(source_index, &name)),
        };
        // Device thread: long messages (SysEx) are skipped by the parser.
        let conn =
            input.connect(&port, "rawDAWg input", move |timestamp_us, bytes, thread: &mut DeviceThread| thread.receive(timestamp_us, bytes), thread).map_err(|e| e.to_string())?;
        Ok((conn, consumer, name))
    }

    /// Enable (connect) a device by id.
    pub fn enable(&mut self, id: &str) -> Result<(), String> {
        if self.connections.contains_key(id) {
            return Ok(());
        }
        let (conn, consumer, name) = self.open_port(id)?;
        let source_index = self.source_for(id);
        self.connections.insert(
            id.to_owned(),
            Connection {
                conn: Some(conn),
                consumer,
                held: HeldNotes::default(),
                info: MidiDeviceInfo { id: id.to_owned(), name, connected: true, enabled: true, source_index, messages: 0, dropped: 0 },
                ended: false,
            },
        );
        Ok(())
    }

    /// Disable a device. Its thread is stopped first (midir's `close` returns only once no
    /// callback can run any more), so nothing of it can reach the engine afterwards: the caller
    /// then cancels the returned source wherever its events went (the direct route queues the
    /// cancellation after all of them). Also returns note-offs for the notes it still held, for
    /// the display. `None` for a device that was not enabled.
    pub fn disable(&mut self, id: &str) -> Option<(EventSource, Vec<TimedEvent>)> {
        let Connection { conn, mut consumer, mut held, info, .. } = self.connections.remove(id)?;
        if let Some(conn) = conn {
            let _ = conn.close();
        }
        // what its thread queued before it stopped still counts as held
        while let Some(m) = consumer.pop() {
            held.track(&m.event);
        }
        let source = EventSource::MidiDevice(info.source_index);
        Some((source, held.release_all(source)))
    }

    /// Drain all queues and return the events with their source and their time: the device's
    /// own timestamp and the arrival on the process clock. An event marked `routed` already
    /// reached the engine from the device's thread. A device that was unplugged ends here, once,
    /// after the last of its events: note-offs for the keys it held (for the display) and an
    /// all-notes-off of its source, untimed and never routed (the coordinator cancels the
    /// source in the engine, as for a disabled device).
    pub fn poll(&mut self) -> Vec<MidiEvent> {
        let mut out = Vec::new();
        for c in self.connections.values_mut() {
            while let Some(m) = c.consumer.pop() {
                c.info.messages += 1;
                c.held.track(&m.event);
                out.push(m);
            }
            c.info.dropped = c.consumer.stats().overflowed();
            if c.ended {
                c.ended = false;
                let src = EventSource::MidiDevice(c.info.source_index);
                out.extend(c.held.release_all(src).into_iter().map(|event| MidiEvent { event, time: MidiTime::UNTIMED, routed: false }));
                out.push(MidiEvent { event: TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) }), time: MidiTime::UNTIMED, routed: false });
            }
        }
        out
    }

    /// Ids of enabled devices (for preferences).
    pub fn enabled_ids(&self) -> Vec<String> {
        self.connections.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_degrades_gracefully_without_midi_backend() {
        // On machines without a sequencer, `MidiInput::new` fails or lists no ports;
        // either way the manager must not panic and must report state honestly.
        let mut m = MidiInputManager::new();
        let devices = m.devices();
        if m.is_available() {
            for d in &devices {
                assert!(!d.id.is_empty());
            }
        } else {
            assert!(m.last_error().is_some());
            assert!(devices.is_empty());
        }
        assert!(m.enable("no-such-device").is_err());
        assert!(m.poll().is_empty());
        assert!(m.disable("no-such-device").is_none());
    }

    #[test]
    fn the_device_thread_offers_every_event_to_the_tap_and_marks_what_it_took() {
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<TimedEvent>>> = Arc::default();
        let log = seen.clone();
        // a tap that takes notes and leaves controllers to the coordinator
        let tap: LiveTap = Box::new(move |event, time| {
            assert!(time.arrival_us > 0 || time.device_us > 0, "events carry their time");
            log.lock().unwrap().push(*event);
            !matches!(event.kind, EventKind::Control { .. })
        });
        let (producer, mut consumer) = ControlQueue::create::<MidiEvent>(16);
        let mut thread = DeviceThread { producer, parser: MidiParser::new(), source: EventSource::MidiDevice(3), tap: Some(tap) };
        thread.receive(1_000, &[0x90, 60, 100]); // note on
        thread.receive(2_000, &[0xB0, 64, 127]); // sustain pedal
        thread.receive(3_000, &[0x80, 60, 0]); // note off
        let queued: Vec<MidiEvent> = std::iter::from_fn(|| consumer.pop()).collect();
        assert_eq!(queued.len(), 3);
        assert_eq!(seen.lock().unwrap().len(), 3, "the tap sees every event, in order");
        assert!(matches!(queued[0].event.kind, EventKind::NoteOn { pitch: 60, .. }) && queued[0].routed);
        assert!(matches!(queued[1].event.kind, EventKind::Control { cc: 64, .. }) && !queued[1].routed, "left to the coordinator");
        assert!(matches!(queued[2].event.kind, EventKind::NoteOff { pitch: 60, .. }) && queued[2].routed);
        // one parser on one thread: the release carries the id of its note-on
        let (EventKind::NoteOn { note_id: on, .. }, EventKind::NoteOff { note_id: off, .. }) = (queued[0].event.kind, queued[2].event.kind) else { panic!() };
        assert_eq!(on, off);
        assert!(queued.iter().all(|m| m.event.source == EventSource::MidiDevice(3) && m.time.device_us > 0));
        // without a tap nothing is routed: the coordinator plays everything, as before
        let (producer, mut consumer) = ControlQueue::create::<MidiEvent>(16);
        let mut plain = DeviceThread { producer, parser: MidiParser::new(), source: EventSource::MidiDevice(0), tap: None };
        plain.receive(1_000, &[0x90, 60, 100]);
        assert!(!consumer.pop().unwrap().routed);
    }

    #[test]
    fn an_unplugged_device_ends_once_even_with_no_key_down() {
        let mut m = MidiInputManager { available: true, ..MidiInputManager::new() };
        // an enabled device, as `enable` leaves it, without a MIDI backend: no open port
        let (mut producer, consumer) = ControlQueue::create::<MidiEvent>(16);
        let src = EventSource::MidiDevice(4);
        let info = MidiDeviceInfo { id: "keys".into(), name: "keys".into(), connected: true, enabled: true, source_index: 4, messages: 0, dropped: 0 };
        m.connections.insert("keys".into(), Connection { conn: None, consumer, held: HeldNotes::default(), info, ended: false });
        // a note played and its key released while the pedal holds it: no key is down
        let t = MidiTime { device_us: 1, arrival_us: 1 };
        for event in [TimedEvent::note_on(0, src, 0, 1, 60, 0.8), TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 }), TimedEvent::note_off(0, src, 0, 1, 60)] {
            producer.push(MidiEvent { event, time: t, routed: true }).unwrap();
        }
        assert_eq!(m.poll().len(), 3);
        // unplugged: stopped, and its end reported once, after its last events, held keys or not
        assert!(m.apply_presence(&[]).is_empty());
        assert!(!m.devices().iter().any(|d| d.connected), "shown as disconnected");
        let end = m.poll();
        assert_eq!(end.len(), 1, "{end:?}");
        assert_eq!(end[0].event.kind, EventKind::AllNotesOff { source: Some(src) });
        assert!(end[0].time.is_untimed() && !end[0].routed);
        assert!(m.poll().is_empty(), "once");
        // back: reported for reconnection (the port is opened by `rescan`)
        assert_eq!(m.apply_presence(&["keys".to_owned()]), vec!["keys".to_owned()]);
    }

    #[test]
    fn held_notes_are_tracked_from_the_queue_and_released_once() {
        let mut held = HeldNotes::default();
        let src = EventSource::MidiDevice(3);
        held.track(&TimedEvent::note_on(0, src, 0, 7, 60, 0.8));
        held.track(&TimedEvent::note_on(0, src, 1, 8, 64, 0.8));
        held.track(&TimedEvent::note_off(0, src, 0, 7, 60));
        let released = held.release_all(src);
        assert_eq!(released, vec![TimedEvent::note_off(0, src, 1, 8, 64)]);
        assert!(held.release_all(src).is_empty(), "released once");
    }
}

#[cfg(test)]
mod clock_tests {
    use super::{MidiClock, MidiTime};

    /// A device whose clock is `offset` µs ahead of the process clock (`ppm` fast), sending a
    /// message every 10 ms that arrives 0.4–6 ms later (delivery jitter, like a USB driver and
    /// a polling thread).
    fn run(offset: i64, ppm: f64, seconds: u64) -> Vec<(u64, u64)> {
        let mut clock = MidiClock::default();
        let mut out = Vec::new();
        let mut jitter: u64 = 12345;
        for k in 0..seconds * 100 {
            let sent = 5_000_000 + k * 10_000;
            jitter = jitter.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let delay = 400 + (jitter >> 33) % 5600;
            let device = ((sent as f64) * (1.0 + ppm * 1e-6)) as i64 + offset;
            let t = MidiTime { device_us: device.max(0) as u64, arrival_us: sent + delay };
            out.push((sent, clock.wall_time(t)));
        }
        out
    }

    #[test]
    fn device_timestamps_recover_the_send_times_despite_delivery_jitter() {
        let res = run(3_000_000_000, 0.0, 20);
        // after a short warm-up the estimate is within the fastest delivery (≈ 0.4 ms) plus a
        // little relaxation, while the delivery itself jittered by up to 6 ms
        for (sent, wall) in &res[100..] {
            let err = *wall as i64 - *sent as i64;
            assert!((0..=1_000).contains(&err), "sent {sent} placed at {wall} (error {err} µs)");
        }
        let spread = |r: &[(u64, u64)]| {
            let e: Vec<i64> = r.iter().map(|(s, w)| *w as i64 - *s as i64).collect();
            e.iter().max().unwrap() - e.iter().min().unwrap()
        };
        assert!(spread(&res[100..]) < 800, "timing jitter removed: {} µs", spread(&res[100..]));
    }

    #[test]
    fn the_estimate_follows_clock_drift_and_a_device_restart() {
        // 50 ppm: the device clock gains 3 ms a minute
        let res = run(-2_000_000, 50.0, 60);
        for (sent, wall) in &res[200..] {
            let err = *wall as i64 - *sent as i64;
            assert!(err.abs() <= 1_500, "drift followed: error {err} µs at {sent}");
        }
        // a restarted device clock (stamps back near zero) is picked up at once
        let mut clock = MidiClock::default();
        let a = clock.wall_time(MidiTime { device_us: 900_000_000, arrival_us: 10_000_000 });
        let b = clock.wall_time(MidiTime { device_us: 1_000, arrival_us: 10_010_500 });
        assert_eq!(a, 10_000_000);
        assert_eq!(b, 10_010_500, "the first message after a restart is placed at its arrival");
        // and a stamp can never be placed after its own arrival
        let c = clock.wall_time(MidiTime { device_us: 50_000, arrival_us: 10_020_000 });
        assert!(c <= 10_020_000);
    }
}
