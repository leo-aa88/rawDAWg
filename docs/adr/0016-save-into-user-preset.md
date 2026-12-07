# ADR 0016 — Save changes into an existing user preset

Status: accepted · Date: 2026-12-07 · Owner decisions of 2026-12-06 on issue #67 · Plan:
`docs/plans/save-into-user-preset.md` · Amends PROJECT_FORMAT.md §3 (an optional `preset` on an
instance) · Requirements SYN-08, DATA-02

## Context

The synth panel could only create presets: **Save as preset…** writes a new user preset, and
since issue #39 it refuses a name a factory preset or a user preset already has. After loading
one of your own presets (👤) and changing it, nothing kept the change under that preset: you saved
it under a new name and removed the old file by hand (issue #67).

Saving into a preset raises questions the issue listed. Which preset is "current"? What happens
when the file changed (another rawDAWg window saved into it) or went away since it was loaded?
How does it keep the guarantees of Save as preset (the folder's lock, no half-written file, no
second preset with a taken name)? A preset file is outside the project's undo history.

## Decision

**Save preset** sits beside **Save as preset…** in the synth panel. It writes the current sound
into the user preset the instrument was loaded from, keeping that preset's file, name, character,
preset id, author, description and embedded assets. Factory presets stay read-only.

- **The link lives in the project** (owner decision 1). `Instance::preset: Option<PresetRef>`
  (`{preset_id, name, file}`) records the user preset an instance's state was last loaded from
  or saved as. Loading a 👤 preset (double-click, or the preview bar's **Load**) writes the sound
  and the link in one batch, one undo step labelled "Load preset". Loading a factory preset,
  **Import** and opening a `.rawdawgpreset` from outside clear the link. Sound edits (every
  editor, Randomize, Evolve, Start from, Reset to Init) never change it. The link changes only
  through `Command::SetInstancePreset`, so undo and redo restore it with the sound, and a
  reopened project still offers Save preset.
- **The link is a hint, never a path.** The preset is found by its id among the readable synth
  presets in the user preset folder. One file carrying the id is the preset, wherever it now sits
  in the folder (a file renamed there is followed). Several (copies made in a file manager) are
  told apart by the link's file name. With none it is gone, and with several and no matching name
  it is ambiguous. In both cases nothing is written.
- **A preset's revision** is the SHA-256 of its `manifest.json` entry as stored. The manifest holds
  the sound, the name, the tags, the id and every asset's hash. Readers return it
  (`PresetFile::revision`, `read_preset_manifest_with_revision`), and `manifest_revision` gives
  the revision of a written manifest. File times are not used, because they are coarse.
- **What the window knows.** For each instrument and the preset it links to, the window keeps the
  revision it last loaded into or saved from that instrument (`PresetBrowserState::known`). A link
  the window has not loaded or saved (a reopened project, a duplicated channel) takes the revision
  first listed.
- **Save preset asks each time** (owner decision 2): "Replace the sound saved in 👤 My Bass with
  this one? This can't be undone." Nothing is written without **Replace**. The question goes
  away as soon as the instrument no longer links to the preset it names (a Load or an undo since),
  so its answer never goes to another preset. When Replace is clicked, the conditions are checked
  again.
- **The save** (`save_into`) runs on the `preset-save` thread under the folder's lock. It finds the
  preset, reads it whole and compares its revision with the expected one. On a mismatch it
  answers **Changed** with nothing written. Otherwise it writes the old manifest with only
  `state`, `mutation` and `generator` replaced (`PresetManifest::with_synth_state`), carries the
  embedded assets over, and replaces the file with the existing staged write and rename
  (`write_preset`). It never creates a file.
- **Changed elsewhere: ask, and offer to keep both** (owner decision 3). The row offers **Save as
  new preset…** (the Save as row, with the unique-name rule unchanged), **Replace it anyway** (a
  save that expects the revision just found, so a further change is asked about again) and
  **Cancel**. When the preset is gone or ambiguous, the row offers **Save as preset…** and
  **Cancel**, and the link stays.
- **Save as links the new preset** (owner decision 4). A Save as answer links the instrument it
  was for with `SetInstancePreset` (undo label "Current preset"), without touching the sound. It
  does so only if the instrument still has the link it had when the save started, so a preset
  loaded while the save waited stays. A slider gesture or a Save As hold refuses edits, so the
  link waits for the first frame that takes them.
- **Save preset is enabled only when it would do what it says.** That means:
  - the instrument has a link, there is a preset folder and it has been read, and the link
    resolves in the listing;
  - no preview (preset or Evolve) plays on any instrument (the window keeps one preview backup,
    so a preview started elsewhere may have put a sound on this one);
  - no preset save is running;
  - the sound differs from the listed preset's sound. Names are ignored in that comparison
    (`same_sound`, an exhaustive destructuring of `Patch`).

  Otherwise the button is disabled and its hover text gives the reason. The preview bar's
  **Load** links only a 👤 preview started on that instrument.
- **The header** shows "Current: 👤 My Bass", with "• changed", "(not found)" or "(several
  copies)" when they apply. The label is capped at 180 points, so the row fits a 1024-point
  window.
- **Closing** waits for a running Save preset as it does for Save as. An answer other than Saved
  never closes the window.

## Scope

Must hold (a counter-example is a defect):

1. Save preset writes only into an existing file in the user preset folder whose manifest
   carries the link's preset id, chosen under the folder's lock. It never writes into a factory
   preset, never creates a file, and never uses a path or file name from the project as a path.
2. Only the sound changes (`state`, `mutation`, `generator`). The preset id, name, kind, type,
   tags, author, description and embedded assets are kept, so a save cannot make a second preset
   with a taken name.
3. The preset's path holds the complete old archive or the complete new one at every moment. A
   failure leaves the old one and no staging file.
4. Every write follows this window's **Replace** or **Replace it anyway** for that save.
5. If the revision under the lock differs from the expected one, nothing is written.
6. Loading sets the link, a factory Load and Import clear it, and sound edits keep it. Undo and
   redo restore it with the sound.
7. Save preset is enabled only under the conditions above.
8. Closing waits for a running Save preset by the Save as rules, and a save that ends in a
   question never closes the window.
9. A project with no link serializes as before (no `preset` key).
10. No preset file is read or written on the UI thread.

Accepted (recorded, not fixed):

1. **Overwriting a preset cannot be undone.** No backup and no trash copy; the confirmation is
   the guard.
2. **A change made before this window knew the preset is not reported.** A link this window has
   neither loaded nor saved (a reopened project, a duplicated channel) takes the preset as first
   listed to be what was loaded. A change made before then is not reported as a conflict.
3. **Other programs are not locked out.** Another program, which does not take the library lock,
   can change the file between the revision check and the rename (the same kind of limit as
   ADR 0009's Scope).
4. **Network folders get no extra guarantee.** A preset folder shared by two computers over a
   network drive has only what the OS lock gives there.
5. **Copies renamed away from the hint stay ambiguous.** Two files with one id, neither carrying
   the linked file name, are ambiguous until one is removed or Save as preset is used.
6. **Only the synth is covered.** Links cover the native synth and its user presets, not the
   sampler, SF2, effect, rack or morph presets.
7. **The Compare view ignores links.** The recovery Compare view lists sound changes, not link
   changes.
8. **A Save as that ends a close does not link.** If Save as preset completes while the window
   closes for it, the instrument is not linked.
9. **A moved project does not resolve.** A link in a project moved to another machine or user
   account does not resolve there, and Save preset says why.
10. **Reset to Init and Start from count as edits.** They keep the link, so Save preset would
    replace the preset with that sound after asking.

## Alternatives

- **The link kept for this session only.** It needs no project format change, but undoing a Load
  then leaves Save pointing at the preset unless undo grows bookkeeping of its own. A reopened
  project would not offer Save preset. Rejected by owner decision 1.
- **The link stored in the synth patch** (a field of `Patch`). Undo would follow it for free, but
  every preset file and every exported plugin's state would carry where a sound was loaded from,
  and the sound comparisons would have to ignore it. It mixes bookkeeping into the DSP contract.
  Rejected.
- **Finding the preset by the path in the link.** A project file could then name any path.
  Resolving by preset id within the listed folder keeps writes inside it, and follows renames.
- **The expected revision kept in the project.** The window's own saves would then have to change
  the project (marking it unsaved) or leave a stale revision that reports false conflicts after
  reopening. Kept in the window instead (accepted limitation 2).
- **File modification times as the revision.** Too coarse (AGENTS.md), and blind to a rewrite
  within the same tick.
- **Overwriting at once, with the old version moved to the trash.** No question to answer, but the
  trash machinery (both OSes, ADR 0009) grows for a small file, and the preset would be missing
  between the trash move and the rename. Rejected by owner decision 2.

## Compatibility

- `project.json`: an optional `preset` object on an instance (`{"preset_id", "name", "file"}`),
  written only when set, so projects without links are unchanged. rawDAWg versions before this
  one ignore the field on open (the model does not deny unknown fields) and drop it on save.
- `.rawdawgpreset`: unchanged format. Saving into a preset keeps its `preset_id`, as
  PROJECT_FORMAT.md §4 asks ("save edited copy with new ID" applies to factory presets and Save
  as).
- The exported CLAP/VST3 plugins and their state are untouched.

## Verification

Each test was mutation-checked (the code it guards broken on purpose, the test seen failing,
the code restored); `PROGRESS.md` records the runs.

- `rawdawg-project`: `loading_a_preset_is_one_undo_step_that_restores_the_previous_link`,
  `a_preset_link_round_trips_and_an_unlinked_instance_saves_as_before`,
  `an_unknown_instance_field_is_ignored_on_open`,
  `a_revision_changes_with_the_manifest_and_not_with_recompression`,
  `with_synth_state_changes_only_the_sound`, `a_preset_open_for_reading_is_still_replaced` (on
  Ubuntu and the Windows CI runner).
- UI (`crates/app/src/ui/tests.rs`):
  `save_preset_writes_the_changed_sound_into_the_loaded_user_preset`,
  `previewing_does_not_link_but_the_preview_bars_load_does`,
  `a_question_about_one_preset_never_saves_into_another`,
  `a_preview_on_another_channel_blocks_save_preset_and_links_nothing_there`,
  `a_save_as_that_waited_does_not_relink_a_sound_loaded_meanwhile`,
  `without_a_preset_folder_save_preset_says_so`,
  `save_preset_waits_for_replace_and_cancel_writes_nothing`,
  `save_preset_is_not_offered_for_factory_presets_previews_or_unchanged_sounds`,
  `undoing_a_load_takes_the_preset_link_back`,
  `a_preset_changed_by_another_window_is_not_overwritten_without_asking`,
  `two_saves_into_one_preset_ask_the_second`, `a_preset_removed_from_the_folder_is_not_recreated`,
  `a_preset_renamed_in_the_folder_is_still_the_one_saved_into`,
  `copies_of_a_preset_save_into_the_one_that_was_loaded`,
  `a_hostile_preset_link_never_reaches_outside_the_library`,
  `save_preset_keeps_the_presets_embedded_assets`, `closing_waits_for_a_save_into_a_preset`,
  `a_save_into_a_preset_that_ends_in_a_question_keeps_the_window`,
  `save_as_preset_links_the_new_preset_and_undo_takes_it_back`,
  `a_save_as_answer_during_a_slider_drag_links_after_the_drag`,
  `a_reopened_project_still_offers_save_preset`, `the_preset_header_fits_at_1024_by_720`.
- Manual (GUI-01, open): on Windows 11 and an Ubuntu desktop, load a 👤 preset, change it, Save
  preset and Replace, then reload it and hear the change. With two windows on one preset, the
  second save asks. A file renamed in Explorer or Files is still saved into, and a deleted one is
  refused with Save as preset offered. The hover reasons read well, and the header fits at
  1024×720 at 100, 150 and 200 %.
