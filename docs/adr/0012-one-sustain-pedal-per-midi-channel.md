# ADR 0012 — One sustain pedal per MIDI channel

Status: accepted · Date: 2026-12-03 · Owner decision on PR #43 (reviews 6164028285 to
6164523843) · Amended 2026-12-03 by a second owner decision on review 6180048666 (**the
recorder captures events, not inferred state**) · Amends ARCHITECTURE.md §4 ("sustain defers
release per channel/source") · Requirements IO-01, IO-03, SYN-10

## Context

rawDAWg's instruments (the synth, the sampler, the SF2 player) kept a sustain pedal per input
source and MIDI channel (`SustainTable`, `[[bool; 16]; SOURCE_SLOTS]`): the typing keyboard's
pedal held only the typing keyboard's notes, a MIDI device's only that device's, the
transport's (a recorded pedal) only the pattern's notes.

PR #43 records controllers in takes and plays them back. A saved pattern has one pedal stream
per MIDI channel and replays every note and controller from one source (the transport). So
whenever a performance mixed sources, playback differed from what was heard: two devices on one
channel, one device's pedal and another's notes, an overdub onto a pattern whose own pedal was
down (live, the pattern's pedal did not hold the new notes; in replay it did), another Song
clip's pedal. Five review rounds patched one case each (writing per-device sustain into note
lengths, counting pedal users, mirroring cancellations) and the next review found the next
case. Hosted plugins with MIDI input never behaved per source: a plugin has one pedal per
channel.

## Decision

The sustain pedal is **one per MIDI channel** in rawDAWg's instruments, as on a MIDI instrument,
a hosted plugin and other DAWs: any input's pedal holds every note on that instrument's channel,
the last input to press or lift it decides. A take keeps the pedal as played, and what it holds
replays through the same one pedal the player heard (within the accepted limitations below).

- `SustainTable` keeps, per channel, the source slot that pressed the pedal (`None` while up).
  A pedal-up (or a Reset All Controllers, which sends one) from any input lifts it and releases
  every note it held on the channel.
- The engine's cancellation of a source (a device unplugged or flooded, its panic) lifts the
  pedal only where that source pressed it last, and releases what it held; a panic of every
  source lifts the pedals live inputs pressed, not the one a playing pattern pressed (the
  pattern plays on). A take records that lift as a pedal-up where the device pressed the pedal.
- Stop and Pause lift the pedal a pattern pressed (the engine stages the transport's
  cancellation after releasing the scheduled notes), so it does not hold notes played live
  afterwards; Play restores it with the other controllers at the playhead (the controller
  chase).
- The controller restore of a plan swap (an edit while playing) leaves the sustain pedal as it
  is (`Engine::chase_keep_pedal`, one mark per controller the swap's restore set, also for the
  pedal-up a restored CC 121 writes): an edit is no musical event, and restoring the pattern's
  pedal would cut the sustain a live player holds. Play, seeks and loop wraps restore it, as
  the pattern's own pedal events play; a restore one of them left pending is not replaced, and
  a recorded pedal event that found no room is restored as before.
- The recorder takes a block's live events in the order the instruments apply them (frame,
  then kind), not the order they were queued, so it sees the same last presser (review
  6177186418).
- **The recorder captures events, not inferred state** (owner decision 2026-12-03, on review
  6180048666). A take holds the live events the engine applied while it recorded, and nothing
  made up for state that existed before it or that a loop wrap carried over: a pedal already
  down when recording starts is not in the take, and nothing is written at the loop start for
  a pedal held across a wrap. History: reviews 6177186418 to 6178768739 had the take start with
  a pedal-down for a pedal held before it (`Recorded::StartPedal`) and write another at the
  loop start for a pedal held across the recording's first wrap (`Recorded::WrapPedal`), both
  from a copy of every rack's pedal that the engine kept beside the instruments. Every round
  found a case where the made-up event was wrong: a pedal the pattern had lifted since, a lift
  the latency offset moved before it, the loop start after a wrap, and (6180048666, a
  regression of the last fix) a wrap on a block's end, sampled before the pattern's own lift
  at the loop start had played. The same gap exists for every other controller (a bend, the
  mod wheel) and every wrap after the first, so each fix would have needed the next. Both
  events and the engine's copy of the pedals are removed. The engine's own cancellation of a
  device is an event the engine applied, and the take records it as what the instruments do
  with it (below), from the pedal-downs the take itself holds.
- The take no longer rewrites note lengths or drops pedal events (the per-device "baking" of
  reviews 6164028285 and 6164383209 is removed).
- Notes stay per source: a note-off, All Notes Off (CC 123) and a cancellation still address
  only their own source's notes.
- The engine's cancellation of one source (a device unplugged or flooded, its panic) is a note
  off for each of its notes, after lifting the pedals it pressed: a pedal another input holds
  keeps them, as it keeps that input's own, and a take, which ends them there, replays the
  same (review 6165370230). A panic of everything still silences every voice at once, and the
  transport's cancellation (Stop, Pause) its notes, one-shots and pedal-held notes too. A
  device's one-shot sample plays out (as after a note off) unless it loops; a looping one-shot
  is released by any note end (a note-off, All Notes Off, a cancellation), so a take, whose
  notes end as note-offs, replays it as it was heard (review 6175852664).

## Accepted limitations

- The last input to press or lift a channel's pedal decides, so a pattern's pedal events (and
  the restore at Play, a seek or a loop wrap) can lift or press the pedal a live player holds
  on that instrument's channel, as on a hardware instrument fed by a sequencer and a keyboard.
- *State from before a take is not in it.* A sustain pedal (or a bend, the mod wheel, any
  controller) set before recording starts, held through the count-in or while the pattern
  played before Rec went on, is not recorded: in replay the take's notes are not held until
  the take's own first pedal-down. A recording is the messages received while recording, as
  with a MIDI recorder or a MIDI file. Press the pedal once recording runs, or draw it in
  afterwards. (Review 6177186418's second finding, accepted by the owner's decision above.)
- *A looped take is saved folded into the pattern*, every pass where it played: what a
  controller held across a loop wrap is in the pattern at the tick it was played, not at the
  loop start. Played looping, the second pass on has it as recorded (a loop carries
  controller state across its wrap); played from the start, the first pass does not have it
  before that tick. The same for a seek back while recording. Where passes overlap, the
  events of every pass play. (Review 6178768739's finding, accepted by the same decision.)
- A pedal still down when a take ends stays down in replay until a later pedal event.
- *Events of one tick replay in the engine's order*, not the order played: note ends, then
  controllers, then note starts (ARCHITECTURE.md §4). A pedal pressed within the same tick as
  a key comes up (a tick is 0.52 ms at 120 BPM, 3.1 ms at 20 BPM) catches the note live and
  not in replay (issue #55).
- An edit while playing that changes the pattern's pedal under the playhead, or rebuilds the
  instrument (its voices and pedal are not carried over), leaves the pedal as it is until the
  pattern's next pedal event or the next Play, seek or loop wrap.
- The live route's pedal-up for a rack channel the device left (ADR 0010) lifts that channel's
  pedal also when a pattern pressed it since.
- A take sees only live input: a device's cancellation is recorded as a pedal-up where that
  device pressed the pedal last among live inputs, also when a pattern pressed it since.
- Hosted plugins already had one pedal per channel; a pattern's pedal is not lifted in a hosted
  CLAP plugin at Stop (the per-source cancellation does not reach plugins), as before.

## Alternatives

- Keep the pedal per source and resolve each recording at commit (bake overdubs against the
  pattern's pedal in one undoable edit): Song clips on the same instrument and hosted plugins
  stay different from what was heard, and every new combination needs another rule.
- Store each performer's pedal scope in the project (a source group on notes and controllers,
  scheduled as separate sources): faithful, but a project-format change touching the schema,
  SMF import/export, editing and the controller chase.

## Compatibility

No project-format change. Saved projects play as before except where two inputs' pedals
overlapped on one channel, which now behaves as a hardware instrument does. Live: pressing the
pedal on one input now also holds another input's notes on that channel (for example the
typing keyboard's notes held by a MIDI pedal); a pattern's pedal holds live notes while the
transport plays.

## Verification

Synth `sustain_pedal_is_one_per_midi_channel_whoever_presses_it` and
`the_engines_cancellation_of_a_source_lifts_its_sustain_pedal_and_a_patch_change_does_not`,
sampler `the_engines_cancellation_of_a_source_lifts_its_sustain_pedal`, registry
`one_pedal_per_channel_and_a_cancellation_lifts_the_pedal_its_source_pressed`, engine
`stopping_lifts_the_pedal_a_pattern_pressed_and_play_presses_it_again`,
`an_edit_while_playing_does_not_lift_the_pedal_a_live_player_holds`,
`after_an_edits_restore_a_refused_pattern_pedal_is_still_restored`, the synth and sampler
cancellation tests (a device cancelled under another input's pedal; a panic of everything), record
`the_take_keeps_the_pedal_as_played_and_a_cancellation_lifts_the_pedal_its_device_pressed`,
app `a_take_replays_the_sustain_pedal_as_it_was_heard_live` (the native synth's output while
recording compared block by block with the committed take's playback: two devices, an overdub
onto a pattern's pedal, another device cancelled) and
`a_take_keeps_the_pedal_lift_of_a_cancelled_device_and_replays_its_next_note_unheld`. Events,
not inferred state: engine `a_recording_holds_the_live_events_of_its_blocks_and_no_state_from_before`
(a pedal held from before Rec through the recording's start and a block-aligned loop wrap puts
nothing on the record queue), app
`a_take_holds_the_events_played_while_recording_not_a_pedal_held_from_before` (a pedal held
from the count-in: the lane holds the note and the lift, nothing else) and
`an_overdub_across_a_loop_wrap_adds_only_what_was_played_to_a_pattern_that_lifts_its_pedal`
(review 6180048666's case, committed and replayed from tick 0 on the native synth: as heard).
