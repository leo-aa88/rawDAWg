# Implementation plan — save changes into an existing user preset (issue #67)

Status: implemented on `feat/save-into-preset` (PR #69, 2026-12-07); GUI-01 desktop checks open. Owner decisions 1–4 were answered on 2026-12-06 ·
Date: 2026-12-06 · Issue: [rawdawg-audio/rawDAWg#67](https://github.com/rawdawg-audio/rawDAWg/issues/67) ·
Requirements: SYN-08 (save/favorite/rename), DATA-02 (save/load native patches), UI_UX.md
("Avoid modal dialogs except destructive irreversible actions"; "visibly disabled with reason") ·
Decision record to write: ADR 0016 (0013 is `feat/open-window`; 0014 is claimed by both
`feat/oscillator-transpose` and `feat/app-icon`, so one of those will move to 0015) · Branch:
`feat/save-into-preset` from `main`

## Goal

After you load one of your own presets (👤) and change the sound, **Save preset** writes the
change back into that preset: the same file, name, character and preset id. Factory presets stay
read-only, so for them only **Save as preset…** is offered. Overwriting a file cannot be undone, so
rawDAWg asks first. If the preset changed somewhere else since you loaded it, rawDAWg tells you and
offers to keep both copies.

## What exists today

| Piece | Where | State |
|---|---|---|
| Save as preset | `crates/app/src/ui/presets.rs:261` `save_unique` | Under the library lock: refuses a taken name (factory or 👤), then publishes a **new** file with `write_preset_new` (hard link, never replaces). Runs on the `preset-save` thread. The row is held, and closing waits for it (`take_save_answer` :317, `close_wait_window` :362). |
| Library listing | `presets.rs:171` `read_library` | On the `preset-library` thread, reads every archive whole (`read_preset`). `UserPreset` (:18) keeps the path, name, file badge, character and patch, but **not** the `preset_id`. |
| Load / preview | `presets.rs:420` `load`, :403 `preview`, the preview bar's **Load** (:627) | `load` calls `synth_panel::commit_patch` (`synth_panel.rs:757`), which is one `SetInstanceState` undo step labelled "Edit sound". Nothing records which preset the sound came from. |
| Import / `--open` | `presets.rs:540`, :643 `import_preset_file` | Loads through `load` as well. |
| Replace writer | `crates/project/src/preset.rs:204` `write_preset` | Stages in a fresh, exclusively created file, then renames it over the path. It never writes through a link, and a failure leaves the old file. Today it is used only for exports, with `write_preset_outside` keeping it out of the library. |
| Folder lock | `preset.rs:460` `lock_preset_dir` | An OS lock on `.library.lock`, released when the process dies. |
| Preset identity | `PresetManifest::preset_id` (`preset.rs:36`), `PresetId` (`crates/types/src/ids.rs:116`) | `new_synth` gives every Save as a new id. PROJECT_FORMAT.md §4: "Original factory presets read-only, save edited copy with new ID." |
| Instance model | `crates/project/src/model.rs:107` `Instance` | No field says which preset the state came from. Unknown fields are ignored on read (no `deny_unknown_fields`). |
| Undo | `crates/project/src/commands.rs` `History`, `Command::Batch` (:960, label :1046) | A batch is one undo entry whose label comes from its contents. |

## Owner decisions

Answered by the owner on 2026-12-06:

1. **The link to the preset lives in the project.** Each instrument instance records the user
   preset its sound was last loaded from (or saved as). The record is saved with the project and
   is part of undo: undoing a Load also takes the link back, and a reopened project still offers
   **Save preset**.
2. **Ask each time.** **Save preset** opens an inline row: "Replace the sound saved in 👤 My Bass
   with this one? This can't be undone." with **Replace** and **Cancel**. Nothing is written
   without **Replace**.
3. **Changed elsewhere: ask, and offer to keep both.** If the file changed since this window loaded
   or last saved it, nothing is written. The row says so and offers **Save as new preset…** (keeps
   both), **Replace it anyway** and **Cancel**.
4. **Save as links the new preset.** After **Save as preset…**, the instrument is linked to the new
   preset, as Save As works for documents. That is one undo step, and undoing it takes the link
   back. The new file stays.

Decided in this plan, following the decisions above:

5. **A preset that is gone is never recreated.** If no file in the folder carries the linked preset
   id (it was deleted, moved out or replaced by another preset), nothing is written. The row offers
   **Save as preset…**. A file renamed inside the folder is still found by its preset id.
6. **The button is labelled "Save preset", not "Save".** The Save as row right below it already has
   a **Save** button, and the File menu has **Save (Ctrl+S)**. "Save preset" pairs with "Save as
   preset…" and is unambiguous for screen readers and for the tests' `preset_save_button` helper.
7. **Rename is not part of this work.** Renaming an existing preset is a separate action (issue #67
   says so), proposed as a follow-up issue.

## Design

### The link (project model)

- `crates/project/src/model.rs`: new `PresetRef { preset_id: PresetId, name: String, file: String }`
  and `Instance::preset: Option<PresetRef>`, with
  `#[serde(default, skip_serializing_if = "Option::is_none")]`. `name` is for display only (it names
  the preset when it is gone). `file` is the file name the preset had in the library when it was
  linked. It is only a hint for telling copies apart (see Resolution) and is **never** joined to a
  path.
- `crates/project/src/commands.rs`: new `Command::SetInstancePreset { instance_id, preset }`.
  Its inverse restores the old value. Its label is "Current preset", which is used for the
  Save-as link alone. A `Batch` holding both `SetInstanceState` and `SetInstancePreset` is
  labelled "Load preset".
- Sound edits (`SetInstanceState` from every editor, Randomize, Evolve, Start from, Reset to
  Init, waveform and graph edits) never touch the link: the sound "changed since it was loaded".
- Loading writes the sound and the link together, in one batch and one undo step, through a new
  `synth_panel::commit_preset(app, instance, patch, link: Option<PresetRef>)`, which takes over
  `commit_patch`'s mirror update:
  - Load, double-click, or the preview bar's **Load** of a 👤 preset: `Some(link)`.
  - A factory preset, **Import** or `--open`/file association (`import_preset_file`): `None`.
    This clears any earlier link.
- Duplicating a channel (`channels.rs:22`) clones the instance, link included. Both instruments then
  save into the same preset, and each has its own baseline (below).
- Undo and redo need no code of their own: the link changes only through commands.

### The preset's revision (project crate)

- A preset's **revision** is the SHA-256 of its `manifest.json` entry exactly as stored. The
  manifest holds the sound, the name, the tags, the id and every asset's hash, so any change that
  matters changes it. Recompressing the same content does not. It costs no extra I/O: the bytes are
  already read while the archive is parsed. File modification times are not used, because they are
  coarse (AGENTS.md).
- `crates/project/src/preset.rs`:
  - `PresetFile` gains `revision: String`, filled in by `read_preset_from`.
  - `read_preset_manifest_with_revision(path)` reads only the manifest, as `read_preset_manifest`
    does, and also returns its revision.
  - `manifest_revision(&PresetManifest)` hashes exactly the bytes `write_archive` writes. Both use
    one `manifest_bytes` function, so the revision of a written file is known without reading the
    file back.
  - `PresetManifest::with_synth_state(self, patch)` replaces `state`, recomputes `mutation` and
    stamps `generator`, and changes nothing else. `new_synth` is built on it.
- `read_library` (`presets.rs:171`) adds `preset_id` and `revision` to each `UserPreset`. Both come
  from the same read as the listed patch, so the sound you load is exactly that revision.

### Baselines: what this window knows (app, session memory)

- `PresetBrowserState::known: HashMap<(InstanceId, PresetId), String>` maps an instrument and a
  preset to the revision this window last loaded into, or saved from, that instrument. It is
  recorded on Load (the listed revision), after Save preset or Save as preset (the revision
  written), and when **Replace it anyway** is pressed (the revision just found).
- A link with no entry gets one from the listing the first time the panel resolves it. That happens
  for a reopened project or a duplicated channel (accepted limitation 2).
- The key includes the instance, so two instruments linked to one preset are guarded against each
  other.
- The map is never cleared on New or Open. Instance ids are UUIDs and cannot collide, and
  reopening the same project in this window keeps what the window knows. It holds a few entries per
  Load.

### Resolution: which file is the preset

The same rule applies on the UI thread (against the listing) and on the save thread (against
the folder, read under the lock):

1. Candidates are the readable synth presets whose manifest `preset_id` equals the link's.
2. With exactly one candidate, that is the preset, wherever it now sits in the folder (a renamed
   file is followed).
3. With several (copies made in a file manager share an id), the candidate whose file name equals
   the link's `file` hint is the preset. Without one, the result is **ambiguous**.
4. With none, the preset is **gone**. On the save thread, if some files in the folder could not be
   read, the result is **cannot tell**, not gone, because one of them could be the preset (the same
   rule as `name_in_folder`).

### Save preset (app)

**Header row** (`presets.rs:478`): **Save preset** goes right before **Save as preset…**. After the
"Presets" title, a small secondary label shows the linked preset ("Current: 👤 My Bass", "Current: 👤 My
Bass • changed" or "Current: 👤 My Bass (not found)"; the "Current:" keeps it apart from the
list's 👤 entries). It is truncated (`.truncate()`, at most about 180 points) so the row never grows at
1024×720.

**Save preset is enabled** only when all of these hold. Otherwise it is disabled, and its hover text
gives the first reason that applies:

| Condition | Reason shown when it fails |
|---|---|
| The instrument has a link | "Load one of your presets (👤) to save changes into it. Factory presets can't be changed: use Save as preset…" |
| The library has been read | "Reading your presets…" |
| The link resolves in the listing | "👤 My Bass is no longer in your preset folder. Use Save as preset…, or Rescan if you put it back." / "Several files in your preset folder are copies of 👤 My Bass…" |
| No preset or Evolve preview is playing (on any instrument: the window keeps one preview backup) | "Load or cancel the preview first" |
| No preset save is running | (the row is held, as today) |
| The sound differs from the listed preset's sound, ignoring the name | "No changes since 👤 My Bass was loaded or saved" |

- The sound compared is the mirror's patch (`synth_mirrors[&instance].patch()`), the same sound Save
  as preset writes. The comparison is `same_sound(a, b)`: an exhaustive destructuring of `Patch`
  that skips `name`, so adding a field to `Patch` fails to compile until it is compared. It runs
  only for the instrument shown, and stops at the first difference. Equal patches are compared in
  full, which is at most a few hundred KB of wavetable data per frame.

**The confirmation row** (`st.confirm: Option<ConfirmRow>`), opened by **Save preset**:

- "Replace the sound saved in 👤 My Bass with this one? This can't be undone."
  **[Replace] [Cancel]**
- **Replace** takes the mirror's patch at that moment and starts the save. The row is held while it
  runs, exactly like the Save as row.

**The save**, `save_into(dir, link, expected, patch, ticket, checked) -> SaveOutcome`, runs on
the `preset-save` thread:

1. Take the library lock.
2. List the folder and read each manifest (`read_preset_manifest_with_revision`). Resolve the
   target as above. **Gone**, **ambiguous** and **cannot tell** each end here with nothing written.
3. Read the target whole (`read_preset`), which gives its assets and its revision from one read. If
   that revision differs from `expected`, end with **Changed** (carrying the revision found) and
   write nothing. If the target is no longer a synth preset carrying the id, end with **Gone**.
4. `checked()` runs here (tests interleave a second writer). Then `ticket.start_writing()`, or end
   with **Cancelled**.
5. The new manifest is the old one `.with_synth_state(patch)`, where the patch's `name` is set to
   the manifest's current name. It keeps the preset id, name, kind, type, tags (the character),
   author, description and asset references, and carries the old archive's asset bytes over
   unchanged.
6. `write_preset(target, …)` stages the archive and renames it over the preset. The revision written
   is `manifest_revision` of that manifest. End with **Saved**.

`SaveOutcome` becomes `Saved(SavedPreset { path, preset_id, name, revision })`, `Taken`,
`Changed { revision }`, `Gone`, `Ambiguous(Vec<String>)`, `Cancelled` and `Failed(String)`.
`PendingSave` gains `kind: SaveKind::{New { instance }, Into { instance, link }}`. The close-wait
machinery (`take_save_answer`, `close_wait_window`, `close_after_save`) stays shared, and its
"Saving preset" window wording already fits both kinds.

**Answers** (`take_save_answer`):

- **Saved** (Into): the baseline becomes the revision written, the status bar says "Saved 👤 My Bass",
  the row closes and the library is read again. The listed sound then equals the current one, so
  **Save preset** turns off.
- **Changed**: the row becomes "👤 My Bass was changed elsewhere since you loaded it (another rawDAWg
  window may have saved into it). Nothing was saved." with **[Save as new preset…] [Replace it
  anyway] [Cancel]**.
  - **Save as new preset…** opens the existing Save as row, whose name field takes the keyboard.
    The unique-name rule applies unchanged, so the taken name must be changed.
  - **Replace it anyway** starts a new save whose `expected` is the revision just found, so a third
    change made meanwhile is caught again.
- **Gone / Ambiguous**: the row says why (for Ambiguous, it names the files) and offers **[Save as
  preset…] [Cancel]**. The link is kept, so a file put back and found by **Rescan** can be saved
  into again.
- **Failed**: the row shows "Not saved: …" under **[Replace] [Cancel]**, like the Save as row's
  error.
- Closing: an answer other than **Saved** never closes the window. The status bar says "Not closed:
  the preset was not saved (…)", as the Save as answers do today.

### Save as links the new preset (decision 4)

- `save_unique` returns `Saved(SavedPreset { … })` with the new preset id, name, file and revision.
- On **Saved** (New), the app records the baseline and links the instrument the save was started
  for, with `SetInstancePreset`. The link is not applied when that instrument no longer exists, or
  when the window is closing because of this save (accepted limitation 8).
- `History::apply` refuses commands during a slider gesture and while the project is held (Save As
  writing a snapshot). So the link waits in `st.link_after_save` and is applied at the first frame
  with no gesture and no hold.
- The sound is not touched. The instrument may have been edited while the save waited, and the link
  then correctly reads "changed".

## Scope

Changes: the `Instance::preset` field and `SetInstancePreset` command, the manifest revision and
`with_synth_state` in the preset module, the preset browser (`UserPreset` fields, the header label,
**Save preset**, the confirmation, conflict and gone rows, `save_into`, the outcomes and kinds of a
save, baselines), the Load, preview Load, factory Load, Import and `--open` paths writing or
clearing the link, Save as linking the new preset, PROJECT_FORMAT.md §3, the user guide, ADR 0016
and the records.

Untouched: the Save as name rule and its no-replace publication (`write_preset_new`), Export and its
library check (`write_preset_outside`), effect and rack preset files, the `.rawdawgpreset` format
(no new manifest field), factory presets, favorites (still matched by name), the sampler, SF2,
morph and effect presets, the exported CLAP/VST3 plugins and their state, the recovery Compare
view, and renaming presets.

## Invariants

1. **Save preset writes only into its own preset.** It writes only into an existing file in the
   user preset folder whose manifest carries the link's preset id, chosen under the folder's lock
   by the resolution rule. It never writes into a factory preset, never creates a file, and never
   uses a path or file name from the project as a path.
2. **Only the sound changes.** Save preset changes only `state`, `mutation` and `generator`. The
   preset id, name, kind, type, tags, author, description and embedded assets come out unchanged, so
   a Save can never produce a second preset with a taken name.
3. **No partial file.** At every moment the preset's path holds the complete old archive or the
   complete new one. A failure leaves the old one, and no staging file.
4. **Nothing is written without being asked.** Every write is preceded by this window's **Replace**
   or **Replace it anyway** for that save.
5. **A change made elsewhere is never overwritten unasked.** If the revision under the lock differs
   from the expected one, nothing is written.
6. **The link follows undo.** Loading sets it, factory Load and Import clear it, and sound edits
   keep it. Undo and redo restore it with the sound they restore.
7. **Save preset is enabled only when it would do what it says.** That means a resolvable link, no
   preview playing on any instrument, no save running, and a sound that differs from the preset's.
8. **Closing behaves as it does for Save as.** Closing waits for a running Save preset by the same
   rules as Save as, and a save that ends in a question never closes the window.
9. **Unlinked projects are unchanged.** A project with no link serializes byte for byte as before:
   an unlinked instance writes no `preset` key.
10. **No preset file is read or written on the UI thread.**

## Failure model

The implementation must withstand:

- **Another window saved into the preset after this one loaded it.** Detected through the
  revision; the user is asked.
- **Two windows press Replace on one preset at the same moment.** The lock orders them, and the
  second finds the first one's revision and is asked.
- **The file was deleted, moved out of the folder, or replaced by another preset.** Gone: nothing
  is written and nothing is recreated.
- **The file was renamed inside the folder.** It is followed by its preset id.
- **Copies share an id.** The file hint picks the one that was loaded; otherwise Ambiguous, with
  nothing written.
- **Another file in the folder cannot be read** (damaged, or a named pipe, which `open_archive`
  never waits on). If the target is found, the save goes ahead. If it is not found, the answer is
  "cannot tell" and nothing is written.
- **The target itself is damaged or not a synth preset at save time.** Failed or Gone, with nothing
  written.
- **The disk is full or an I/O error occurs while staging.** Failed. The old preset is intact and
  the staging file is removed.
- **The OS refuses the replace.** For example, on Windows another program holds the file without
  delete sharing, or the file is read-only. Failed, and the old preset is intact.
- **The preset is a symbolic link.** The rename replaces the link inside the folder, and the file it
  pointed to is untouched (no writing through links, as in `30f786f`).
- **The window is closed while the save waits for the lock or writes.** The close-wait rules of
  Save as apply.
- **The instrument is deleted, or the project replaced, while its save runs.** The file save
  completes and nothing is linked to an instrument that no longer exists.
- **A hand-made or hostile project carries an arbitrary link** (id, name, or a file such as
  `../../x`). It can only reach a file in the local library that carries that id.
- **A Save as answer arrives during a slider drag or a Save As hold.** The link is applied right
  after.

## Accepted limitations

1. **Overwriting a preset cannot be undone.** No backup and no trash copy. The confirmation is the
   guard (decision 2).
2. **A change made before this window knew the preset is not reported.** When this window has
   neither loaded nor saved the linked preset itself (a reopened project, a duplicated channel), it
   takes the preset as first listed to be what was loaded, so a change made before that moment is
   not reported as a conflict.
3. **Another program can still change the file between the revision check and the rename.** Other
   programs do not take the library lock (the same kind of limit as ADR 0009's Scope).
4. **Shared network folders get no extra guarantee.** A folder shared by two computers on a network
   drive has only what the OS lock gives there.
5. **Copies renamed away from the hint stay ambiguous.** Two files with one id, neither carrying the
   linked file name, are ambiguous until one is removed or **Save as preset…** is used.
6. **Only the synth is covered.** Links cover the native synth and its user presets. The sampler,
   SF2, effect, rack and morph presets are not covered.
7. **The Compare view ignores links.** The recovery Compare view lists sound changes, not link
   changes.
8. **A Save as that ends a close does not link.** If Save as preset completes while the window is
   closing because of it, the instrument is not linked. The window closes as it does today.
9. **A moved project does not resolve.** A link in a project moved to another machine or user
   account does not resolve there, and **Save preset** says why.

## Slices (each one tested and recorded before the next)

1. **Link in the project.** `PresetRef`, `Instance::preset`, `SetInstancePreset`, the batch label,
   the PROJECT_FORMAT.md §3 amendment (an optional `preset` on an instance: a hint resolved by
   preset id in the local library, never a path), ADR 0016. Project-crate tests.
2. **Revisions.** `PresetFile::revision`, `read_preset_manifest_with_revision`, `manifest_bytes`,
   `manifest_revision` and `with_synth_state`; `new_synth` built on the latter. Project-crate tests.
3. **Linking in the UI.** `UserPreset::{preset_id, revision}`, `commit_preset`, preview and Load
   remembering the 👤 preset, factory Load and Import clearing the link, the header label,
   `same_sound`, and **Save preset** enabled or disabled with its reasons (no writing yet). UI tests.
4. **Save into.** `save_into`, the outcomes and kinds, the confirmation, conflict and gone rows,
   baselines, and the close-wait wording. UI and project tests, including Windows CI.
5. **Save as links.** `SavedPreset`, the link through `link_after_save`. UI tests.
6. **Records.** The user guide's Presets paragraph, `docs/verification/requirements.md` (SYN-08,
   DATA-02 evidence), `PROGRESS.md` (decision, commands with exit statuses, open gates), and the
   Rename follow-up issue (labelled `enhancement`, filed with the owner's go-ahead).

## Verification criteria

Automated. Every new test is mutation-checked: break the code it guards, see the test fail, then
restore it.

Project crate (`model.rs`, `commands.rs`, `preset.rs`):

- `a_preset_link_round_trips_and_an_unlinked_instance_saves_as_before`. Mutation: drop
  `skip_serializing_if`, and an unlinked instance writes `"preset": null`.
- `an_unknown_instance_field_is_ignored_on_open`: the same policy that lets an older rawDAWg open a
  linked project.
- `loading_a_preset_is_one_undo_step_that_restores_the_previous_link`. Undo, then redo. Mutation:
  have `SetInstancePreset`'s inverse keep the new value.
- `a_revision_changes_with_the_manifest_and_not_with_recompression`, and
  `manifest_revision_matches_what_is_read_back`. Mutation: hash something other than the written
  bytes.
- `with_synth_state_changes_only_the_sound`: id, name, tags, author, description and asset
  references are unchanged.
- `a_preset_open_for_reading_is_still_replaced`: on Ubuntu and on the Windows CI runner (Rust opens
  files with read, write and delete sharing).

UI (`crates/app/src/ui/tests.rs`, driven through the Harness):

- `save_preset_writes_the_changed_sound_into_the_loaded_user_preset`: same path, id, name and
  character; new sound; one 👤 entry in the list; **Save preset** off afterwards.
- `save_preset_waits_for_replace_and_cancel_writes_nothing`. Mutation: write on the first click.
- `save_preset_is_not_offered_for_factory_presets_previews_or_unchanged_sounds`: checks each
  hover reason.
- `undoing_a_load_takes_the_preset_link_back`: after undo, **Save preset** is off and nothing can
  be written into the preset. Mutation: keep the link outside history.
- `a_preset_changed_by_another_window_is_not_overwritten_without_asking`: the file is rewritten
  between Load and **Replace**. Then **Changed**, with nothing written. **Replace it anyway**
  writes. **Save as new preset…** keeps both.
- `two_saves_into_one_preset_ask_the_second`, interleaved through the `checked` hook. Mutation:
  check the revision before taking the lock.
- `a_preset_removed_from_the_folder_is_not_recreated`. Mutation: fall back to the hinted path.
- `a_preset_renamed_in_the_folder_is_still_the_one_saved_into`.
- `copies_of_a_preset_save_into_the_one_that_was_loaded`, and the ambiguous case writing nothing.
- `a_hostile_preset_link_never_reaches_outside_the_library`: `file: "../../x"`, a foreign id.
- `save_preset_keeps_the_presets_embedded_assets`.
- `closing_waits_for_a_save_into_a_preset`, and
  `a_save_into_a_preset_that_ends_in_a_question_keeps_the_window`.
- `save_as_preset_links_the_new_preset_and_undo_takes_it_back`.
- `a_save_as_answer_during_a_slider_drag_links_after_the_drag`. Mutation: apply at once, and the
  link is lost to `GestureActive`.
- `a_reopened_project_still_offers_save_preset`: save the project, open it again, change the
  sound.
- `the_preset_header_fits_at_1024_by_720`: **Save preset** is drawn and not clipped.
- The six checks in AGENTS.md, on Ubuntu 24.04 and Windows 2022 CI.

Manual gates (BLOCKED on this WSL2 machine, which is not GUI-01 evidence; they stay open in
PROGRESS.md until run):

- **Windows 11 and an Ubuntu desktop.**
  - Load a 👤 preset, change it, **Save preset**, **Replace**; the change is heard after reloading.
  - Two rawDAWg windows on one preset: the second save is asked.
  - Rename the file in Explorer or Files: it is still saved into.
  - Delete it: Gone, with **Save as preset…** offered.
  - Hover reasons are readable, and the header fits at 1024×720 at 100, 150 and 200 % scale.
- **Windows only.** The preset file open in another program (for example, a ZIP viewer) is
  reported as "Not saved", and the old preset stays.
