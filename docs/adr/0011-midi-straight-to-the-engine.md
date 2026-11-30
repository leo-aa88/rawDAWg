# ADR 0011 — MIDI notes go from the device thread straight to the engine

Status: accepted · Date: 2026-11-29 · Implements IO-01 and ARCHITECTURE.md §3 ("MIDI callback →
bounded timestamped input queue → RT render callback"); no specification text changes

## Context

An audit of the path from a key press to the converter, done with ADR 0010, found that the
audio buffer was not the largest delay. A MIDI message was queued by the device's thread, picked
up by the UI thread **once per UI frame** (16.7 ms at 60 Hz, up to 33 ms when the window is
idle, longer during a slow frame or a blocking file dialog), and only then sent to the engine.
The jitter buffer (`rawdawg_audio_engine::timing`) correctly kept notes evenly spaced, which
means it held *every* note by the worst delivery it had seen: a UI frame, plus two audio blocks,
plus a 2 ms margin. At a 64-frame ASIO buffer that is roughly 22–38 ms of MIDI latency in front
of a 1.3 ms buffer. The architecture diagram already drew the MIDI callback feeding the render
callback directly; the implementation went through the UI.

The rest of the audit (no change needed):

| Stage | Finding |
|---|---|
| Device → rawDAWg | midir callback thread per device; USB MIDI delivery is about 1 ms. Unchanged. |
| Callback scheduling | The engine renders in the CPAL callback itself, one block per callback, no intermediate ring between engine and device. Callbacks larger than 8192 frames are split, never buffered. |
| Internal blocks | The engine processes the callback's block as a whole; live events land sample-accurately inside it. No fixed internal block adds delay. |
| Plugin-induced latency | Compensated per path (`plan.rs`); the sum on the master path is `Plan::output_latency`. Native instruments report 0. A hosted plugin's reported latency is honoured, and is real latency for live playing. |
| Master bus | The protection limiter has a 1 ms lookahead (48 frames at 48 kHz) and is on by default. It is the price of never clipping the output and can be switched off (master protection). |
| Typing keyboard, on-screen piano | Arrive as window events on the UI thread; their latency is the UI frame by nature. Unchanged. |

## Decision

- **The device thread delivers.** `MidiInputManager` parses on each device's own thread and
  offers every event to a `LiveTap` before queueing it for the UI. The app's tap
  (`crates/app/src/live_route.rs`) maps the device timestamp onto the process clock, places the
  event on the audio stream with the per-device jitter buffer and pushes it into the engine's
  **live input queue** (a bounded lock-free SPSC queue the engine drains at the start of each
  block, before the UI's commands). The UI receives the same event marked `routed`: it lights the
  key and does nothing else.
- **What stays with the UI.** Controllers mapped to a parameter (and every controller while MIDI
  learn waits) are left unrouted and handled as before. All other controllers, including the
  sustain pedal, travel with the notes so their order is kept. Events rawDAWg makes itself (the
  releases after a disconnect) carry no time and go through the UI path.
- **One block, not two.** An event queued now is drained at the start of the next block, so
  `timing::earliest_frame` is the next block's start (it was the one after). The stamp can be
  one block old if a new block began in the microseconds between reading it and queueing; such
  an event plays at once and is counted in `late_events`. A whole block of extra latency on
  every note was a high price for excluding that.
- **A consistent stamp.** The engine publishes the block's start frame, its clock time and its
  length under an odd/even sequence number (`EngineStatus::block_stamp`), so a reader never
  pairs one block's frame with another's time. The audio thread never waits for readers.
- **Failure is visible.** A full live input queue hands the event back to the UI path and is
  counted (`live_input_overflows`); a missing engine, channel or first block does the same.

Resulting steady MIDI latency: **one audio block + 2 ms margin + the device's delivery jitter**
(about 4–5 ms at 64 frames and 48 kHz, 12–13 ms at WASAPI's 480 frames), followed by the
backend's output latency.

## Real-time safety

The audio thread gained one `pop` loop over a preallocated queue (bounded by its capacity,
4096) and two atomic increments per block. It takes no lock: device threads and the UI thread
share the route behind a mutex that the audio thread never touches. Device threads are not
real-time threads; they parse, lock briefly and push.

## Alternatives considered

- **Wake the UI on every MIDI message.** The frame would still wait for vsync and its own work.
- **A dedicated MIDI pump thread.** One more hop and one more scheduling delay than the device
  thread, which is already there.
- **Parse on both threads** (device thread for the route, UI thread for display). Rejected: note
  ids are assigned by the parser, and two parsers drift apart the first time the UI queue
  overflows.

## Compatibility

- `rawdawg_midi`: `poll()` returns `Vec<MidiEvent>` (event, time, `routed`); `MidiMessage` is
  gone; `MidiInputManager::with_tap`.
- `rawdawg_audio_engine`: `LiveInput`, `LiveInputSender`, `EngineHandle::take_live_input`,
  `EngineStatus::block_stamp`, `live_input_overflows`. `EngineCommand::LiveAt` is unchanged.
- Projects, presets and preferences: unchanged.

## Not verified here

No MIDI hardware: the latency above is from the timing model and its tests
(`placed_by_the_device_thread_the_latency_is_a_block_and_the_margin_not_a_ui_frame`,
`a_note_reaches_the_engine_from_the_device_thread_without_the_ui`), not from a measurement with
the Korg microKEY2. Gate **HW-02** in `PROGRESS.md` covers it.
