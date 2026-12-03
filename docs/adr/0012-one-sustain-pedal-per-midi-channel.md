# ADR 0012 — One sustain pedal per MIDI channel

Status: accepted · Date: 2026-12-03 · Owner decision on PR #43 (reviews 6164028285 to
6164523843) · Amends ARCHITECTURE.md §4 ("sustain defers release per channel/source") ·
Requirements IO-01, IO-03, SYN-10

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
the last input to press or lift it decides. Live and replay are the same by construction, and a
take keeps the pedal as played.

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
  then kind), not the order they were queued, so it sees the same last presser; and a take
  starts with the pedals live input holds down on its rack channel when recording starts
  (pressed during the count-in, for example), recorded as a pedal-down at its start tick
  (review 6177186418). The engine follows each rack's pedal through everything its processor
  gets, live input, the pattern and the controller restore alike (up to `LIVE_PEDAL_RACKS` = 32
  racks with a pedal down at once; a rack that leaves the plan, or whose instrument an edit
  rebuilt, is forgotten), and sends each
  pedal live input holds down as a `Recorded::StartPedal` right after the take's start: one
  the pattern lifted since is not down (review 6178142049). The take puts it on its own
  timeline, moved by the latency offset as every event after it, so none comes before it; it
  does not choose a Song clip's start and is never before it (review 6178142049). A take with
  nothing played but those pedals is no take.
- A take that loops is saved where each pass played, so the pass after a loop wrap starts at
  the loop start with no pedal from the pass before it when the pattern (or Song clip) is
  played from its start. At the recording's first loop wrap the engine sends each pedal live
  input holds down there (followed as above, through the events up to the wrap) as a
  `Recorded::WrapPedal`; the take records it as a pedal-down at the loop start, before its
  other events in that tick, where its first pass did not play (the loop start before the
  take's start); where both passes played, the first pass is kept (review 6178768739). Where
  the first pass started with that pedal up, a pedal-up at the take's start, before its events
  there, keeps that pass unheld: the engine also sends a pedal the pattern held when the take
  started (`StartPedal` from `EventSource::Transport`), which the take does not record (it is
  in the pattern) but which tells it the pedal was not up (independent review of 6178768739).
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
- A take starts with the pedal live input held before its first block; the controller restore
  at Play or at the end of the count-in, in that first block, may lift it live (as above) while
  the take keeps it down from its start.
- Only the recording's first loop wrap is resolved: a take over more than one pass of the
  loop is saved as one pattern holding every pass, so where passes overlap the pedal of the
  first pass and the events of every pass play.
- A pedal still down when a take that looped ends stays down in replay until a later pedal
  event, through the rest of the loop (as a pedal held at the end of any take stays down after
  it) up to the take's start; notes it holds there ring on into the first pass's start.
- A seek back while recording (the take goes on) is not resolved as a loop wrap is: the notes
  played after the seek replay without the pedal held across it. Nor is a loop wrap after an
  edit moved the loop start before the take's start, once the first wrap was taken.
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
`a_take_keeps_the_pedal_lift_of_a_cancelled_device_and_replays_its_next_note_unheld`. A pedal
held across a recording's loop wrap (review 6178768739): engine
`a_recording_reports_the_pedals_live_input_holds_at_its_first_loop_wrap` (once; a lift before
or a pattern's lift; a wrap inside a block), record
`a_pedal_held_at_the_first_wrap_is_down_from_the_loop_start_for_the_pass_after_it` and app
`a_pedal_held_across_a_recordings_loop_wrap_holds_the_pass_after_it_in_a_replay_from_the_start`
(the review's case, committed and replayed from tick 0 on the native synth).
