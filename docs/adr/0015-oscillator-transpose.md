# ADR 0015 — Transpose for each oscillator, a parameter of its own

Status: accepted · Date: 2026-12-04 · Owner request: issue #40; the owner accepted the plan's four
defaults (`docs/plans/oscillator-transpose.md`) · Requirements SYN-01, DATA-02, PLUG-01 (no
specification text changes)

## Context

An oscillator (a synth layer) is tuned by `coarse_semitones` (−48…+48, parameter
`layerN.coarse`) and `fine_cents` (±100, `layerN.fine`). The synth panel shows the coarse tuning
only as an **Octave** − / + in steps of 12; an interval within the octave (a fifth, a third) can
only be typed into the Advanced view's Coarse, where it then reads `0 +7st` under Octave. Issue
#40 asks for a **Transpose** control per oscillator, −11…+11 semitones, independent of octave and
detune, saved in presets and projects, with sounds saved before it unchanged.

## Decision

Transposition is a value and a parameter of its own, added to the coarse tuning:

```
layer pitch offset (semitones) = (coarse_semitones + transpose_semitones) + fine_cents / 100
```

- `Layer.transpose_semitones: i32`, `#[serde(default)]` (0), valid in −11…=11
  (`patch::MAX_TRANSPOSE`). Out of range or of the wrong type in a file is refused like any
  other layer value. `Layer::pitch_offset_semitones` is the one place the sum is made, and it
  adds the two integers before converting, so transposition 0 computes bit for bit what the
  code computed before, and `(c, t)` equals `(c + t, 0)`.
- Parameter `L_TRANSPOSE = 13` in the layer core block: IDs 113, 133, 153, 173, keys
  `layerN.transpose`, names `LN Transpose`, 23 steps shown −11…+11 st, default 0, category
  **pitch** (so Randomize leaves it alone by default, like Coarse and Fine). The descriptor
  count goes from 239 to 243. No existing ID, key, range or default changes.
- The synth panel's oscillator rows get a **Transpose** column between Octave and Detune: a
  stepped slider with a `+7 st` readout and the interval's name in its tooltip. Octave keeps
  stepping the coarse tuning by 12 and never touches Transpose.
- `PATCH_VERSION` stays 1 and nothing is migrated: a saved coarse 7 stays coarse 7.
- The randomizer's algorithm version (`mutate::ALGORITHM_VERSION`, stamped on every sound
  Randomize, Evolve and Breed make, and stored with presets) goes from 1 to 2, independently of
  the patch version: the same seed now gives another sound, because a new layer's fifth is a
  transposition instead of coarse tuning and the four transposition parameters are among those
  a mutation picks from. Existing sounds keep the version they record. A test pins what
  version 2 decides for a fixed set of seeds, so a later change to the algorithm cannot keep the
  number (owner review 6292802409 on PR #66).

## Alternatives

- **One coarse value shown as octave + remainder** (no new field or ID). Rejected: the controls
  could not be independent. Octave +1 with Transpose −5 is coarse 7, which reads back as
  Octave 0, Transpose +7; the transposition range would depend on the octave at ±48; and one
  automation lane and MIDI mapping would carry both.
- **Raise `PATCH_VERSION` to 2.** Older builds would refuse every sound this build saves,
  transposed or not; computing the version per sound would be needed at every place a patch is
  serialized. Rejected for the limitation below.
- **− / + buttons like Octave.** Rejected for a slider: seven clicks to a fifth, no sweep while a
  note is held, no right-click menu (automation, MIDI learn, lock).

## Accepted limitations

- rawDAWg 0.3.1 and earlier ignore the field: a transposed sound plays untransposed there, and
  saving it there drops the value.
- Coarse (±48 st) and Transpose (±11 st) both appear in the Advanced view and in hosts' parameter
  lists; they add.
- Sounds whose coarse tuning already holds an interval are not converted; Octave shows the
  remainder (`0 +7st`) as before.
- A change is an immediate pitch step, as for Coarse (stepped parameters are not smoothed).
- Interval names appear only in the panel's tooltip; the Advanced view and hosts show `+7 st`.

## Compatibility

Older files load with transposition 0 and render bit-identically (checked by rendering every
factory preset, the default sound and each generator kind at six tunings before and after, see
`PROGRESS.md`). New parameter IDs are permanent once released. The exported CLAP and VST3 synth
gain four parameters; hosts address parameters by ID, so existing sessions keep theirs.

## Verification

Tests T1–T12 of `docs/plans/oscillator-transpose.md` (each mutation-checked), the render
comparison above, and the workspace checks of `AGENTS.md`. After review 6292802409: the UI
export test renders right after the Transpose edit and compares with the same sound with the
interval folded into Coarse (also after save and reopen), before testing Octave apart; the
mutation tests `new_sounds_carry_version_2_and_existing_sounds_keep_theirs` and
`the_algorithm_decides_what_its_version_says`. Open: listening on a real device,
the panel on real desktops on both systems, the new parameters in an independent host.
