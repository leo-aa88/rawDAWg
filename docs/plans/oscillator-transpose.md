# Implementation plan — Transpose for each oscillator

Status: implemented on branch `feat/oscillator-transpose` with the four defaults (owner accepted 2026-12-04; ADR 0015; numbered 0015 on 2026-12-07, as `main` took 0014 for the app icon) · Date: 2026-12-02 ·
Issue: [rawdawg-audio/rawDAWg#40](https://github.com/rawdawg-audio/rawDAWg/issues/40) ·
Requirements: SYN-01 (layer tuning), DATA-02 (patches and presets round-trip), PLUG-01 (the
exported synth has the same parameters); no specification text changes · ADR to write with
slice 1: `docs/adr/0015-oscillator-transpose.md` (0013 is the Open window's, 0014 the app icon's)

## Goal

Each oscillator row of the synth panel gets a **Transpose** control between **Octave** and
**Detune**: −11 to +11 semitones in steps of one, 0 by default, with the musical interval in its
tooltip. An oscillator's pitch is then the played note plus its octave, plus its transposition,
plus its detune, so three oscillators at 0 / +3 / +7 play a minor triad from one key.

It is a parameter like the others: it moves the sound while a note is held, it can be automated
and MIDI-learned, it is saved in projects and presets, the exported CLAP/VST3 synth has it, and
every sound saved before it exists plays exactly as it did.

## What exists today

| Piece | Where | State |
|---|---|---|
| `Layer.coarse_semitones` (−48…+48) and `fine_cents` (±100), saved with the patch | `crates/synthesizer/src/patch.rs` (`Layer`, `is_valid`) | untouched; one field added beside them |
| Parameters `layerN.coarse` (offset 5, 97 steps) and `layerN.fine` (offset 6); layer block `100 + layer·20 + offset`, offsets 0–12 used, "IDs are never reused" | `crates/synthesizer/src/params.rs` | untouched; offset 13 added |
| Parameter → patch → live layer: `apply_param` writes the layer and calls `LayerEngine::update_mix`, which sets `semitone_offset = coarse + fine/100`; every voice reads it at each control tick | `synth.rs` (`apply_param`, the read-back near line 933), `voice.rs` (`update_mix`, the `hz` line) | one term added |
| Oscillator rows: **Octave** is − / + on the coarse parameter in steps of 12; a coarse value that is not whole octaves reads `0 +7st`. **Detune** and **Level** are `unit_slider`s (live while dragging, one undo step, right-click menu) | `crates/app/src/ui/synth_panel.rs` (`oscillators`, `unit_slider`) | one column added; Octave unchanged |
| Advanced view: every layer parameter in a grid, straight from the descriptors | `synth_panel.rs` (`param_grid`) | shows the new parameter by itself |
| Randomize/Evolve: perturb by descriptor; the **pitch** category is locked by default | `mutate.rs`, `patch.rs` (`Locks`) | covered by the category; one test extended |
| XY morph: discrete parameters follow the heaviest corner, by descriptor | `morph.rs` | covered; one test added |
| Patch files: serde JSON with `version: 1`; `validate` refuses a newer version; fields added later (`unison…`) default when missing | `patch.rs` (`PATCH_VERSION`, `from_json`) | field defaults to 0; version stays 1 (decision 2) |
| Factory sounds with a fifth in the coarse tuning: two presets (coarse 7 and 19) and the randomizer's new layer (`[0, 0, 0, 12, -12, 7]`) | `presets.rs`, `mutate.rs` | re-expressed with Transpose, same pitch (slice 3) |

So a semitone offset per oscillator already exists in the engine and in every saved sound; what
is missing is a control for it that is independent of the octave. That is the decision below.

## Design

### A parameter of its own (the decision ADR 0015 records)

Transpose is a **new value and a new parameter beside the coarse tuning**, not a second view of
it:

```
pitch offset of a layer (semitones) = coarse_semitones + transpose_semitones + fine_cents / 100
```

The alternative was to keep one number and show it as two (`coarse = 12 × octave + transpose`),
with no new field or ID. It is rejected because the two controls could not be independent, which
the issue asks for: Octave +1 with Transpose −5 is coarse 7, which reads back as Octave 0,
Transpose +7, so touching one control would rewrite the other's readout; Transpose's range would
depend on the octave at the ends (±48); and one automation lane or MIDI controller would carry
both. With its own parameter each of the three is automated, learned, locked and reset alone.

What it costs: the Advanced view lists **Coarse** (±48 st) and **Transpose** (±11 st) for a
layer, two integer semitone offsets that add. Coarse stays because its ID is in saved projects,
automation and host sessions; in the simple view it is only ever the Octave buttons.

### Model

- `Layer.transpose_semitones: i32`, `#[serde(default)]` (0), valid in −11…=11 (`is_valid`);
  `Layer::with_generator` sets 0.
- `update_mix`: `semitone_offset = coarse + transpose + fine / 100` (f64; adding the integer 0 is
  exact, so a sound without transposition computes the same frequencies bit for bit).
- No migration and no rewrite on load: a saved coarse value of 7 stays coarse 7 (automation and
  MIDI mappings that write the coarse parameter keep meaning what they meant).

### Parameter

- `L_TRANSPOSE = 13`, `LAYER_CORE_COUNT = 14`: IDs 113, 133, 153, 173; key `layerN.transpose`,
  name `LN Transpose`, `ParamUnit::Semitones`, `Discrete { steps: 23 }`, default 0.5 (step 11),
  `.stepped()`, `.with_display_offset(-11)`, `ParamCategory::Pitch`. It formats as `+0 st`,
  `+7 st`, `-11 st` and parses `7`, like Coarse.
- In the layer block's array it sits after Coarse (the Advanced grid then reads Coarse,
  Transpose, Fine); nothing computes a descriptor's position from its offset, IDs are explicit.
  The descriptor count goes from 239 to 243.
- `apply_param`: `layer.transpose_semitones = step − 11`, then the existing `update_mix`;
  read-back: `transpose_semitones + 11`. Both run on the audio thread today for Coarse and stay
  allocation-free.

### The control

- Grid: Oscillator · Waveform · Octave · **Transpose** · Detune · Level · ×.
- A stepped slider (`unit_slider` given a step of 1; about 70 px) with the readout `+7 st` and the
  usual badges after it. Same behaviour as Detune beside it: live while dragging, one undo step
  per drag, arrow keys step one semitone when it has the keyboard, right-click for reset,
  automation clip, MIDI learn and lock. Accessible label `OSC n Transpose`.
- Tooltip on the slider and the readout, the interval first:
  `Perfect fifth up (+7 semitones)`; at 0 `Unison: plays the note as it is`. Names for 1…11:
  minor second, major second, minor third, major third, perfect fourth, tritone, perfect fifth,
  minor sixth, major sixth, minor seventh, major seventh; `up` or `down` by sign.
- Octave − / + keep stepping the coarse parameter by 12 and never touch Transpose. A coarse
  value that is not whole octaves (typed in Advanced, automated, or from an older sound) keeps
  reading `0 +7st` in the Octave column: it is what the sound does, and Transpose shows only its
  own value.
- **+ Oscillator** copies the last oscillator one octave up as today, its transposition with it.
  The **Start from** templates are unchanged.

### What follows without new code

- Playback, note preview, Evolve auditions, offline render and the exported plugins run the same
  `Synth`, so they transpose alike.
- Project files, autosaves, undo steps, `.rawdawgpreset` files, morph corners and Evolve
  favourites serialize `Patch`, so they carry the field; a file without it reads 0.
- Randomize leaves it alone while **pitch** is locked (the default); unlocked, it is perturbed
  like any stepped parameter.
- The exported CLAP and VST3 synth gain four parameters; hosts address parameters by ID, and no
  existing ID or key changes.

## Scope, invariants, failure model, accepted limitations

**Scope.** Changes: `Layer` and its validation, the layer parameter block, the two `Synth`
matches, `update_mix`, the Oscillators grid, two factory presets and the randomizer's new-layer
choice (same pitch, written with Transpose), tests, the user guide, ADR 0015, the evidence rows.
Untouched: the coarse and fine parameters and their IDs, the global **Transpose**/**Detune**
(tuning), the Octave control's behaviour, `PATCH_VERSION`, the project schema version, the
sampler and SoundFont player, the morph rack's own parameters, the specification files.

**Invariants.**

1. A layer's pitch offset is `coarse + transpose + fine/100` semitones in every generator kind,
   in the app, the offline renderer and the exported plugins.
2. A patch saved before this change loads with transposition 0 on every layer and renders
   bit-identically to how it rendered before.
3. `(coarse c, transpose t)` renders bit-identically to `(coarse c + t, transpose 0)` wherever
   both are in range.
4. Transpose and Octave are independent: changing one leaves the other's stored value alone.
5. No existing parameter ID, key, range or default changes; the new IDs are 113, 133, 153, 173.
6. A parameter change on the audio thread allocates nothing and reaches held notes at the next
   control tick, without retriggering them.
7. A loaded patch never holds a transposition outside −11…+11; oscillator frequency stays finite
   and at or below the existing Nyquist clamp at the extremes (+48 +11 st, bend and modulation).
8. One drag of the control is one undo step; undo restores the previous value.

**Failure model.** A patch or preset file with `transpose_semitones` out of range or of the wrong
type is refused by `Patch::from_json`/`validate` like any other out-of-range field, never clamped
silently. A normalized value outside 0…1 from a host, automation or MIDI ends at −11 or +11,
never beyond (T2 checks it; if the descriptor mapping does not clamp, `apply_param` does). A
parameter ID for a layer the patch does not have is
refused by `apply_param` as today. Extreme sums (layer ±59 st, global transpose, bend, pitch
modulation) are bounded by the oscillator's frequency clamp, with no NaN.

**Accepted limitations.**

- rawDAWg 0.3.1 and earlier ignore the field: a sound that uses Transpose plays untransposed
  there, and saving it there drops the value (decision 2).
- Coarse and Transpose both exist in the Advanced view and in hosts' parameter lists.
- Sounds whose coarse value already holds an interval (user sounds from before, automation) are
  not converted; the Octave column keeps showing the remainder.
- Stepped, not smoothed: a change is an immediate pitch step, as for Coarse. Whatever a
  generator does with a mid-note pitch change today (for example a ringing plucked string) it
  does for Transpose too.
- The range is ±11 as the issue specifies; an octave is the Octave control's job.
- No chord templates in **Start from**, and no interval names in the Advanced view or in hosts
  (they show `+7 st`).

## Slices

Each ends with the checks in `AGENTS.md` green and its tests mutation-checked.

1. **Engine and parameter.** ADR 0015. The field, its validation and default; `L_TRANSPOSE` and
   its descriptor; the two `Synth` matches; `update_mix`. Tests T1–T7. After this slice the
   control already works in the Advanced view, in automation and in the exported plugins
   (`cargo xtask verify --suite plugins`).
2. **The control.** The Transpose column, `unit_slider` with a step, the interval names and
   tooltip. Tests T8–T10. User guide (Oscillators paragraph and the Advanced sentence),
   `requirements.md` (SYN-01 row), `PROGRESS.md`.
3. **Factory sounds read cleanly.** The two presets with coarse 7 and 19 become transpose 7 with
   coarse 0 and 12; the randomizer's new layer takes its fifth as transpose 7 from the same
   random draw. Test T11. Separable: leave it out and nothing else changes.

## Verification criteria

Automated (new tests; each is run against a deliberately broken implementation first):

| # | Test | Where | Mutation that must fail it |
|---|---|---|---|
| T1 | A patch JSON without the field loads with 0 on every layer and saves with the field; 12, −12 and a non-integer are refused | `patch.rs` tests | drop `#[serde(default)]`; drop the range check |
| T2 | Descriptors: well formed, 243, IDs 113/133/153/173 decode to offset 13, `+0 st` at the default, `-11 st`/`+11 st` at the ends, `parse("7")` sets `transpose_semitones == 7`; normalized −0.5 and 1.5 set −11 and +11; the IDs and keys of offsets 0–12 are what they were | `params.rs` tests | wrong display offset; shift an existing offset |
| T3 | For each generator kind, the measured fundamental at transpose +7 is `2^(7/12)` × the untransposed one, and −5 likewise | `crates/synthesizer/tests/synth.rs` (beside the per-generator pitch tests) | drop the term in `update_mix` |
| T4 | `(coarse c, transpose t, fine f)` renders bit-identically to `(c + t, 0, f)` for (0, 7), (12, −5), (−12, 11), (24, −11) with f = 0 and 13 cents | same | add the term twice; add it in cents |
| T5 | A held note: the parameter set mid-render changes the pitch of the following blocks with no new note-on and no envelope restart; the change allocates nothing (allocation guard) | same | skip `update_mix` after the write |
| T6 | Default locks: 60 seeds at chaos 100 leave every layer's transposition as the parent's; with pitch unlocked every child validates | `mutate.rs` (`default_locks_preserve_root_pitch…`) | give the descriptor another category |
| T7 | Morph of four same-structure corners with different transpositions takes the heaviest corner's and validates | `morph.rs` tests | — (guards the generic path) |
| T8 | Headers read Octave, Transpose, Detune left to right; dragging `OSC 2 Transpose` changes only `layers[1].transpose_semitones`, by whole semitones, in one undo step, and the readout follows (`+N st`); the value moves in the mirror during the drag, before release; Octave + afterwards changes coarse by 12 and leaves it; undo restores | `crates/app/src/ui/tests.rs` (Harness, real input) | write the coarse parameter instead; drop the step |
| T9 | Pointer over the control shows `Perfect fifth up` at +7 and `Minor third down` at −3; all 23 values have a name | same, plus a unit test of the names | swap up/down |
| T10 | Set a transposition in the panel, save the project, reopen it: the value and the offline render are the same; a preset exported with it imports with it | same (the existing save/reopen and preset flows) | `#[serde(skip)]` on the field |
| T11 | Both re-expressed presets and a randomizer child with the fifth hold coarse in whole octaves, validate, and (by T4) sound as before | `presets.rs`, `mutate.rs` tests | — |

Invariant 2 has no pinned evidence today: no test compares a render with one from an earlier
build (HL-05/06 and E2E-06 compare a render with the same build's render after save, reopen and
move). So, in slice 1:

- T12, a unit test: for every coarse value and a sweep of fine values, a layer with
  transposition 0 gives a `semitone_offset` equal (`==`) to `coarse + fine/100` computed as
  today. Mutation: add the term as `f32`, or after the division.
- Once, by hand: render every factory preset and the default sound to WAV on the commit before
  slice 1 and on the commit after it (a scratch test or `cargo xtask render`), compare the bytes,
  and record the commands and their result in `PROGRESS.md`. Repeat after slice 3 for the two
  presets it rewrites.

Existing evidence that must stay green unchanged: `cargo xtask verify --suite headless`,
`--suite plugins` (exported synth: parameter list, state round trip), the Windows-target clippy.

Not provable here, stays open: a listening check of intervals on a real audio device, the panel
at the default window size on a real desktop on both systems (a screenshot from WSLg is not
GUI-01 evidence), the new parameters in an independent host on Windows and Ubuntu.

## Owner decisions (defaults chosen above; say so to change one)

1. **A parameter of its own, beside Coarse** (default), or one coarse value shown as octave +
   remainder. The second needs no new IDs but cannot keep the two controls independent. New
   parameter IDs are permanent once a release ships them.
2. **The patch version stays 1** (default). Then rawDAWg 0.3.1 and earlier open such a sound
   and play it untransposed without saying so. Raising it to 2 makes them refuse it instead
   (`unsupported patch version 2`; in the current code that error stops the engine from
   compiling the project, `plan.rs`, and what 0.3.1 then shows was not checked for this plan).
   That is what `docs/PROJECT_FORMAT.md` asks of newer *schema* versions, but it would hit every
   sound the new build saves, transposed or not; refusing only sounds that use Transpose needs
   the version computed at each of the places a patch is serialized.
3. **A stepped slider** (default), or − / + buttons like Octave. The slider sweeps intervals
   while a note is held and has the right-click menu; buttons match the control beside it but
   take seven clicks to a fifth and have no menu.
4. **Slice 3** (default: do it): re-express the factory fifths with Transpose so those sounds
   show `0` and `+7 st` instead of `0 +7st` under Octave.
