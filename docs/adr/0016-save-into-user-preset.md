# ADR 0016 — Save changes into an existing user preset

Status: accepted · Date: 2026-12-07 · Owner decisions of 2026-12-06 on issue #67 · Amended
2026-12-07 after the owner's review 6226219651 on PR #69 (file identity by exact name, the source
revision in the link, one audition per instrument, unchanged against the source sound) · Plan:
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
  (`{preset_id, name, file, revision}`) records the user preset an instance's state was last
  loaded from or saved as, and the revision of that file the sound came from. Loading a 👤 preset
  (double-click, or the preview bar's **Load**) writes the sound and the link in one batch, one
  undo step labelled "Load preset". Loading a factory preset, **Import** and opening a
  `.rawdawgpreset` from outside clear the link. Sound edits (every editor, Randomize, Evolve,
  Start from, Reset to Init) never change it. The link changes through
  `Command::SetInstancePreset`, so undo and redo restore it, revision included, with the sound
  (review 6226219651: a revision kept per instrument in the window was overwritten by a later
  load, and undo did not bring it back). A reopened project still offers Save preset.
- **The file is named exactly, never by content.** The preset is the file in the user preset
  folder whose name is exactly the link's `file` (compared as an `OsStr`, never after a lossy
  conversion) and which carries the link's id. A renamed file and a copy whose original was
  deleted look alike by id and content, so neither is taken for the preset: if the named file is
  gone or carries another id, nothing is written (review 6226219651). A file name that is not
  valid Unicode cannot be named exactly in the project, so such a preset loads without a link.
  `file` is only compared with listed names, never used as a path.
- **A preset's revision** is the SHA-256 of its `manifest.json` entry as stored. The manifest holds
  the sound, the name, the tags, the id and every asset's hash. Readers return it
  (`PresetFile::revision`, `read_preset_manifest_with_revision`), and `manifest_revision` gives
  the revision of a written manifest. File times are not used, because they are coarse.
- **A save advances only its own source.** After a successful save, the instrument's link takes
  the revision written, without an undo step (the file write cannot be undone, and undoing to
  before it must not hide the window's own change from a later save), but only if the instrument
  still has the link the save started from. Any other source (a sound an undo or a load brought
  back meanwhile) keeps its own revision, so a save from it asks first.
- **A save's answer is a project change like any other** (review 6228537919). The advance, and
  Save as's new link, are queued (`AfterSave`) and made by `settle_saved_presets` at the first
  frame the project takes edits: never inside a project a Save As holds, never during a slider
  gesture. The advance goes through `History::apply_without_undo`, which numbers it as a new
  revision without an undo entry, so a project Save As of the snapshot taken before it leaves the
  project unsaved. A Save As settles the queue as soon as it lets the project go, before it
  decides on a close waiting for it, and a preset answer settles it before sending a waiting
  close; the close then asks about the unsaved project.
- **A save belongs to the project session it started in** (review 6228537919). A Save As copy
  keeps instrument ids and links, so after File › Open of the original a late answer would have
  matched it. The pending save records `App::session`; an answer in another session keeps the
  library write (the status says another project is open) but changes no link and opens no
  question there. The Save preset row records its session too and is not shown in another.
- **Unchanged means: the sound of the linked revision.** The window keeps a 32-byte print of the
  sound of every revision it has read or written (`PresetBrowserState::prints`: the SHA-256 of
  the sound's JSON with its name left out, `sound_print`), never the sound itself: a four-layer
  wavetable sound holds over 500 KiB of samples, and keeping one per revision grew without bound
  (review 6228537919). Library reads and saves take prints on their own threads. The instrument's
  print is worked out again only when its sound changes (`sound_print_memo`, one sound). The
  instrument is unchanged when its print is its link's revision's, never a newer listing's, which
  another window's save may have changed (review 6226219651). When the window has not read that
  revision (a reopened project whose file changed since), the button stays enabled and the save
  asks.
- **An audition is not a project change** (owner decision 2026-12-07, review 6230765277). A
  preview (a preset clicked once, an Evolve card or parent, the morph pad) never writes the
  project. It is one slot in the window (`SynthPanelState::audition`: the instrument, the sound,
  the panel that started it); the engine plays it in place of the instrument's sound as a
  listening-only overlay (`App::engine_project`, like the Evolve level match), and the panel shows
  it. The project always holds the kept sound, so project Save, Save As, autosave and every undo
  step see only kept sounds, without knowing about auditions. **Load** and **Use sound** (and
  Freeze, Import) commit it as one undo step; **Cancel** drops it. There is one audition per
  window: starting one ends the one playing, on any instrument, and the preview bar's Load acts on
  the audition's own instrument (which also fixes #72). Undo and Redo end it first; an audition
  belongs to the document it was started in (opening, New or recovering ends it).
  - The two earlier designs wrote the audition into the project and kept a backup to restore
    (reviews 6226219651, 6228537919, 6230137826, 6230765277 found a sound paired with another
    preset's link through Cancel after a Load, Import, Use sound, Undo, a project Save and a
    slider's undo baseline).
- **An audition is read-only** (owner decision 2026-12-07). While it plays, its instrument's sound
  edits are held: the synth panel's sound controls, Reset to Init, Randomize and Save as preset…
  are disabled ("Load or Cancel the preview to edit this sound"), and a mapped controller's
  changes to it are ignored, not kept for later (replayed after the audition they would move the
  sound unexpectedly). The instrument's controls are where its edits are committed from, so an
  audition starts only when no edit of the instrument waits to be committed: a controller change
  is committed first, and if it cannot be now (another edit's drag or a hold has the history), or
  a drag on the instrument's own controls is under way, the audition does not start and the status
  line says why (review 6231593768). The preset browser, Evolve and the keyboard stay usable, and
  every other instrument stays fully editable. No edit commits an audition implicitly.
- **The morph pad installs what it plays** (review 6231593768). Its audition has a source of its
  own (`AuditionSource::Morph`). Every move, its first one included (which starts the audition
  through `make_way_for_audition`), goes live onto the running synth when it can, and the whole
  morphed sound is installed otherwise: when the synth's state is not known (the engine holds no
  fingerprint for it, e.g. after a table it never got) or the change is one the live path cannot
  carry (another structure, such as a card's layer count). After a complete live delivery the
  synth is recorded as holding the morph, so a plan of the audition (another instrument's audition
  ending) or of the morph kept by Freeze carries it over: notes sound on through the pad's moves
  and Freeze (SYN-05, review 6232287901), so a held note sounds on through the move (SYN-05; DSP.md §
  waveforms: no retrigger). The live path sends parameters as events, and every changed wavetable
  frame (each into its own slot) and granular source as a table, built as the synth builds its
  tables; when that would not leave the running synth playing the morph (additive partials, the
  modular graph, another field, numbers compared up to rounding) or the table queue is full, the
  whole patch is published instead, so what plays is what Freeze keeps (review 6231751933).
  - **The synth's table handoff is frame-aware** (`voice.rs`, reviews 6232165594 and 6232287901).
    Each replaced frame keeps its old table with a fade progress of its own (room for one per
    frame is allocated when the layer is built: nothing allocates on the audio thread). A read
    blends old and new only for the frames the Motion position reads, so a frame Motion is not on
    is never heard while it fades, and frames updated in different callbacks each fade from their
    own table, without a jump. A table arriving for a frame that is still fading waits in a
    one-per-frame slot (a newer one replaces it) and the frame fades on to it once the running
    fade ends, so the sound never jumps (review 6232603691). Retiring never allocates on the audio
    thread (QUAL-01, reviews 6232603691 and 6234068339): the tables the synth holds for
    retirement, parked or still owed by its fades, stay within the room reserved when it is built
    (`RETIRE_ROOM`, one old and one waiting table per frame of every layer). Fades only move
    tables from owed to parked and an update adds at most one, so an update is taken only while
    that one fits; the room the retire queue has does not count, as the collector frees it at any
    moment. An update that is stale or names no frame comes back the same way instead of being
    freed in the callback; one the synth has no room for waits in the queue, where the app keeps
    the newest and sends it again. Its parameters go through the reported path (`App::send`, `settle_params`): one the
  engine's full queue refuses, or drops, is sent again until the synth reports it applied. A live
  change also drops the synth's fingerprint (`App::live_fingerprints`), so the next plan (Cancel,
  Freeze, a full publish) builds it anew instead of carrying over a synth it changed in place
  (review 6232015963). An audition starting on a synth forgets a wave editor table still waiting to
  reach it (`waveform::drop_pending_table`): the synth is built anew from the auditioned sound, and
  the waiting table (the project's already) would overwrite it (review 6232165594). Dropping it also
  drops the synth's fingerprint: the stroke's commit recorded the synth as holding the edit it
  never got, so no plan may carry that synth over (review 6232287901). A waiting table belongs to
  the sound it was cut from: it keeps the cycle it was built from, and when a plan builds a new
  synth for its instrument it goes on to that synth only while the instrument's sound still holds
  that cycle at its layer and frame (`waveform::forget_superseded_table`). That keeps a stroke
  under way when the synth is rebuilt (the audio device restarting); a sound that replaced it (a
  preset loaded or imported, Undo or Redo, a frame moved, another project) has not got that cycle
  there, and the new synth already plays that sound, so the table is dropped. A frame index alone
  cannot tell them apart: it is valid in both sounds (review 6234247120). The frame is the one the
  synth plays (`Generator::frames`: the base cycle is frame 0 of a wavetable without frames, and
  no frame of one with them), and the synth retires a table for a frame its layer does not have
  instead of clamping it onto the last one, so a stale index never edits a neighbouring frame.
  While the engine's plan plays a recovery autosave being compared (`App::senders_play_autosave`,
  set when a plan is taken, so it also covers the document's plan still waiting after Compare
  ends), nothing of the document's reaches its synths: every live table producer gets its synth's
  sender through `App::document_table_sender`, which has none then (reviews 6234443166,
  6234620738). The wave editor's newest table waits, as its parameter changes do, and is checked
  against the document when a plan of the document builds its synth. The morph pad does not go
  live: before it changes or records anything (a parameter, a table, the synth's fingerprint) it
  leaves the move to its audition, which the document's next plan plays; the autosave's synth
  keeps its fingerprint and plays on, notes included. A stroke's commit records the running synth
  as holding it while its last table may still wait, so a waiting table must reach that synth or
  its synth must not be reused (review 6234939784): tables wait one per instrument, layer and
  frame (a newer one for the same frame replaces the older; one for another frame no longer
  does, which lost the older for good), and a synth a table has still to reach is not carried
  over into the plan of an autosave being compared (its table is held back there). Every table
  is built from `voice::table_source` (the cycle as the synth reads its frames, normalized, with
  the layer's DC removal) by `voice::build_table`, the recipe the synth builds its own with: the
  wave editor's, the morph pad's and the synth's tables are the same, and a waiting table is
  kept across a rebuild only while the instrument's sound has the same source for it, DC removal
  included. A table sender and a native processor's fingerprint belong to the engine that built
  the synth: when that engine stops or another replaces it (a device or buffer change,
  `App::forget_engine_bindings`), the senders go and so do the native fingerprints, so the next
  engine's first plan builds every native processor anew and hands out its senders, and the
  waiting tables reach those (hosted plugins keep theirs: one live instance outlives engines).
  A waiting table belongs to the document and the instrument it was cut for: it goes when
  another document is opened, created or recovered (with its synth's fingerprint), and when its
  instrument leaves the project (review 6235180368). A stroke or harmonics drag still under way is
  not in the project, and the tables the synth took for it go with that synth: when a plan builds
  a new synth for its instrument (an engine restart, any rebuild), every wave the controls show
  and the project has not got is queued for the new synth (`waveform::replay_open_edit`), so the
  edit goes on sounding and its release, which records the synth as holding it, is true (review
  6235356384).
- **Save preset asks each time** (owner decision 2): "Replace the sound saved in 👤 My Bass with
  this one? This can't be undone." Nothing is written without **Replace**. The question goes
  away as soon as the instrument no longer links to the preset it names (a Load or an undo since),
  so its answer never goes to another preset. When Replace is clicked, the conditions are checked
  again.
- **The save** (`save_into`) runs on the `preset-save` thread under the folder's lock. It finds the
  file of the link's exact name, reads it whole and compares its revision with the expected one
  (the link's revision, or the one found for **Replace it anyway**). On a mismatch it
  answers **Changed** with nothing written. Otherwise it writes the old manifest with only
  `state`, `mutation` and `generator` replaced (`PresetManifest::with_synth_state`), carries the
  embedded assets over, and replaces the file with the existing staged write and rename
  (`write_preset`). It never creates a file.
- **Changed elsewhere: ask, and offer to keep both** (owner decision 3). The row offers **Save as
  new preset…** (the Save as row, with the unique-name rule unchanged), **Replace it anyway** (a
  save that expects the revision just found, so a further change is asked about again) and
  **Cancel**. When the preset is gone, the row offers **Save as preset…** and **Cancel**, and
  the link stays.
- **Save as links the new preset** (owner decision 4). A Save as answer links the instrument it
  was for with `SetInstancePreset` (undo label "Current preset"), without touching the sound. It
  does so only if the instrument's source was not replaced while the save waited: History counts
  every set of an instance's link (`History::preset_link_sets`: a load of any preset, a factory
  load that leaves no link, an import, the undo or redo of one), and the answer links only if the
  count is the one at the save's start (review 6231751933: a factory load is `None → None`). Sound
  edits meanwhile do not count; they read as changes to the new preset. Save preset's revision
  advance follows the same rule. A slider gesture or a Save As hold refuses edits, so the
  link waits for the first frame that takes them.
- **Save preset is enabled only when it would do what it says.** That means:
  - the instrument has a link, there is a preset folder and it has been read, and the link
    resolves in the listing;
  - no audition plays (Load or Cancel it first);
  - no preset save is running;
  - the sound differs from the linked revision's sound, or that sound is unknown. Names are
    ignored in that comparison (the print leaves the name out).

  Otherwise the button is disabled and its hover text gives the reason. The preview bar's
  **Load** links the 👤 preset auditioned, on the instrument it plays on.
- **The header** shows "Current: 👤 My Bass", with "• changed" or "(not found)" when they apply.
  The label is capped at 180 points, so the row fits a 1024-point window.
- **Closing** waits for a running Save preset as it does for Save as. **One place decides a close
  that waited for saves** (`App::decide_close`, owner decision 2026-12-07, review 6230765277):
  neither the project Save As nor a preset save sends Close; each reports its outcome. At the end
  of the frame, after both answers and the frame's input, the close goes on only if it is still
  asked for, no save it waited for is running (a Save As that is done while a preset answer is
  unread leaves the close to that answer), and no question or Save As window it opened is open.
  An answer that needs the user (a question, a taken name, a failure) takes back the whole close
  (review 6230137826). The close then passes the close guard like any other, so unsaved changes
  are asked about.

## Scope

Must hold (a counter-example is a defect):

1. Save preset writes only into the existing file in the user preset folder whose name is
   exactly the link's and whose manifest carries the link's preset id, chosen under the folder's
   lock. It never writes into another file (a copy, a renamed file, a file whose name only looks
   the same), never into a factory preset, never creates a file, and never uses a path or file
   name from the project as a path.
2. Only the sound changes (`state`, `mutation`, `generator`). The preset id, name, kind, type,
   tags, author, description and embedded assets are kept, so a save cannot make a second preset
   with a taken name.
3. The preset's path holds the complete old archive or the complete new one at every moment. A
   failure leaves the old one and no staging file.
4. Every write follows this window's **Replace** or **Replace it anyway** for that save.
5. If the revision under the lock differs from the expected one, nothing is written. The expected
   revision is the one the instrument's current sound came from (after undo and redo too), or
   the one the user chose to replace.
6. Loading sets the link, a factory Load and Import clear it, and sound edits keep it. Undo and
   redo restore it, revision included, with the sound. The project (and so every save, autosave
   and undo step) never holds an auditioned sound; only Load, Use sound, Freeze and Import commit
   one, Cancel never changes the project, and an auditioned instrument's sound cannot be edited;
   an audition never starts over an edit of its instrument still to be committed, and the engine
   runs the sound the panel says is auditioned.
7. Save preset is enabled only under the conditions above; a listing refreshed after another
   window's save never makes an untouched sound read as changed.
8. Closing waits for a running Save preset by the Save as rules, and a save that ends in a
   question never closes the window, whichever save answers first or whether both answer in one
   frame. Only `App::decide_close` sends the Close a waiting close ends in.
9. A project with no link serializes as before (no `preset` key).
10. No preset file is read or written on the UI thread.
11. A save's answer changes only the project session it was started in, never a project a Save
    As holds, and its link change is a project revision: a project saved before it is unsaved
    after it, and a close waiting for either save asks before dropping it.
12. Memory kept per preset revision is bounded by a fixed small size (a print, not a sound).

Accepted (recorded, not fixed):

1. **Overwriting a preset cannot be undone.** No backup and no trash copy; the confirmation is
   the guard.
2. **A file renamed outside rawDAWg is no longer the preset.** A renamed file cannot be told from
   a copy whose original was deleted, so a save into it is refused (Save as preset is offered,
   or the renamed file can be loaded again).
3. **Other programs are not locked out.** Another program, which does not take the library lock,
   can change the file between the revision check and the rename (the same kind of limit as
   ADR 0009's Scope).
4. **Network folders get no extra guarantee.** A preset folder shared by two computers over a
   network drive has only what the OS lock gives there.
5. **Names that are not Unicode, and undoing past a save, ask more than needed.** A preset whose
   file name is not valid Unicode loads without a link (Save as preset only). An undo or redo that
   brings back a link with a revision older than this window's own later save into that file
   (rare: the link changed while the save ran) asks before saving, as for a change made
   elsewhere.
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
11. **Prints are kept for the window's life.** One print (32 bytes and its revision's name) per
    revision read or written stays until the window closes. Two different sounds with equal
    prints (a SHA-256 collision) would read as unchanged.
12. **A morph the live path cannot carry restarts sounding notes.** When the pad's corners differ
    in additive partials or the modular graph's parameters, a move publishes the whole patch, which
    rebuilds the synth: notes sounding stop until played again. Wavetable, granular and parameter
    differences go live (review 6232287901).

## Alternatives

- **Mutate the project for an audition and restore it** (the first two designs). Every path that
  reads the project (persistence, undo, edits, controllers) had to know about auditions; four
  review rounds found one more each time. Replaced by the engine-only overlay.
- **An edit during an audition keeps it first** (an implicit Load or Use sound). It would change
  the link and the undo history without a click that says so. Rejected for holding the edits.
- **Controller changes during an audition kept and replayed after it.** They would move the sound
  unexpectedly after Cancel. Rejected: they are ignored.
- **Each save sending Close when it finishes, the other taking it back.** A Close already sent
  cannot be taken back (review 6230765277). Replaced by the one decision at the end of the frame.

- **The link kept for this session only.** It needs no project format change, but undoing a Load
  then leaves Save pointing at the preset unless undo grows bookkeeping of its own. A reopened
  project would not offer Save preset. Rejected by owner decision 1.
- **The link stored in the synth patch** (a field of `Patch`). Undo would follow it for free, but
  every preset file and every exported plugin's state would carry where a sound was loaded from,
  and the sound comparisons would have to ignore it. It mixes bookkeeping into the DSP contract.
  Rejected.
- **Finding the preset by the path in the link.** A project file could then name any path. The
  link's name is only compared with listed names, so writes stay inside the folder.
- **Following renames by preset id** (the first version). A rename and a copy whose original was
  deleted are the same to that rule, so it could overwrite a surviving copy without asking
  (review 6226219651). File system identity (inode, file index) would tell them apart within one
  session but not after reopening. Rejected for the exact name.
- **The expected revision kept per instrument in the window** (the first version). A later load
  of a copy, or of the same file at a newer revision, overwrote it, and undo did not restore it,
  so a save after undo could overwrite another window's change unasked (review 6226219651).
  Replaced by the revision in the link, which history restores.
- **An undo step for each save's revision advance.** Undo would then say it undid "Save preset"
  while the file stays changed. Rejected for a change without an undo step.
- **The advance written straight into the instrument, marking the project unsaved** (the second
  version). It changed a project a Save As held, and the Save As then marked it saved at the
  snapshot's revision, without the advance (review 6228537919). Replaced by the queued change
  through the history.
- **Keeping each revision's whole sound** (the second version). Exact, but it held every revision's
  waveforms for the window's life (review 6228537919). Pruning to the revisions still reachable
  from links and undo history would need the history to be walked; a print is as exact up to a
  hash collision, and 32 bytes. Replaced by prints.
- **File modification times as the revision.** Too coarse (AGENTS.md), and blind to a rewrite
  within the same tick.
- **Overwriting at once, with the old version moved to the trash.** No question to answer, but the
  trash machinery (both OSes, ADR 0009) grows for a small file, and the preset would be missing
  between the trash move and the rename. Rejected by owner decision 2.

## Compatibility

- `project.json`: an optional `preset` object on an instance (`{"preset_id", "name", "file",
  "revision"}`; a missing `revision` reads as unknown, and a save from it asks first),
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
  Ubuntu and the Windows CI runner), `a_state_fingerprint_is_the_hash_of_its_json`,
  `a_change_without_undo_is_a_new_revision_and_waits_for_a_hold`.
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
  `a_preset_renamed_outside_rawdawg_is_not_saved_into`,
  `copies_of_a_preset_save_into_the_one_that_was_loaded`,
  `deleting_the_loaded_file_never_saves_into_an_identical_copy`,
  `file_names_that_a_lossy_conversion_makes_equal_are_never_confused` (Linux),
  `undo_brings_back_the_revision_the_sound_came_from`,
  `cancelling_an_evolve_preview_after_a_preset_load_changes_nothing`,
  `rescanning_after_another_window_saved_keeps_an_untouched_sound_clean`,
  `a_hostile_preset_link_never_reaches_outside_the_library`,
  `save_preset_keeps_the_presets_embedded_assets`, `closing_waits_for_a_save_into_a_preset`,
  `a_save_into_a_preset_that_ends_in_a_question_keeps_the_window`,
  `save_as_preset_links_the_new_preset_and_undo_takes_it_back`,
  `a_save_as_answer_during_a_slider_drag_links_after_the_drag`,
  `a_reopened_project_still_offers_save_preset`, `the_preset_header_fits_at_1024_by_720`,
  `committing_a_sound_ends_the_preview_playing_on_its_instrument`,
  `a_preset_save_from_another_project_leaves_the_project_open_now_alone`,
  `a_save_as_preset_from_another_project_links_nothing_in_the_project_open_now`,
  `a_question_row_from_another_project_is_not_shown`,
  `a_preset_save_that_finishes_during_a_project_save_as_leaves_the_project_unsaved`,
  `a_close_that_waited_for_save_preset_asks_about_the_project_it_left_unsaved`,
  `the_sound_cache_keeps_a_print_per_revision_not_the_sound`,
  `undo_during_a_preview_steps_through_the_committed_sounds`,
  `a_preset_question_takes_back_a_close_that_also_waited_for_a_project_save_as`,
  `an_audition_is_never_saved_with_the_project`,
  `an_auditioned_synth_cannot_be_edited_until_it_is_kept_or_cancelled`,
  `a_save_as_and_a_preset_question_answered_in_one_frame_do_not_close_the_window`,
  `an_audition_does_not_start_over_an_edit_waiting_to_be_kept`,
  `the_morph_pad_installs_the_whole_morphed_sound_when_it_takes_over` (reads the engine's running
  processor), `a_live_morph_plays_every_wavetable_frame_freeze_keeps` (listens to the engine:
  two-frame wavetable and additive corners, live against frozen),
  `a_live_morph_reaches_the_running_synth_and_cancel_rebuilds_it` (the running synth's gain after a
  live move, after Cancel, and after a move made while the engine's queue was full),
  `a_table_left_waiting_never_reaches_an_audition`,
  `a_morph_move_on_a_frame_motion_is_not_on_stays_silent` (the audio during the change itself),
  `a_waveform_edit_left_waiting_plays_once_an_audition_of_the_same_sound_starts`,
  `a_waveform_edit_left_waiting_never_reaches_the_sound_an_import_replaced_it_with` (the
  panel's Import with a full table queue, rendered audio after the retry),
  `a_waveform_edit_left_waiting_never_reaches_the_sound_undo_brings_back`,
  `a_waveform_edit_left_waiting_reaches_a_synth_rebuilt_while_the_stroke_goes_on`,
  `a_waveform_edit_left_waiting_never_reaches_a_frame_an_import_does_not_have`,
  `comparing_an_autosave_holds_a_waiting_waveform_edit_until_the_document_plays_again`,
  `the_morph_pad_never_changes_an_autosave_being_compared`,
  `comparing_an_autosave_never_plays_it_on_a_synth_a_waiting_edit_has_not_reached`,
  `waveform_edits_to_two_frames_left_waiting_both_reach_the_synth`,
  `a_waveform_edit_plays_live_as_a_rebuild_of_its_sound_does`,
  `a_waveform_edit_left_waiting_never_reaches_an_import_of_its_samples_built_another_way`,
  `a_waveform_edit_left_waiting_reaches_the_engine_that_replaced_the_one_it_was_cut_for`,
  `a_waveform_edit_made_while_audio_is_stopped_reaches_the_next_engine`,
  `waveform_edits_waiting_without_audio_go_with_their_document_and_their_instrument`,
  `a_stroke_under_way_keeps_sounding_on_the_engine_that_replaced_the_one_that_played_it`;
  `rawdawg-synthesizer` `a_table_for_a_frame_the_layer_does_not_have_edits_no_other_frame`,
  `the_morph_pad_installs_its_sound_whole_on_a_synth_that_missed_an_edit`,
  `a_held_note_sounds_on_through_a_morph_move_of_several_frames`; `rawdawg-synthesizer`
  `a_frame_that_motion_does_not_read_is_never_heard_while_it_fades`,
  `frames_updated_one_after_the_other_each_fade_from_their_own_table`,
  `a_frame_replaced_again_while_it_fades_moves_on_without_a_jump`,
  `a_burst_of_table_updates_never_allocates_on_the_audio_thread` (allocation guard, variable
  callbacks, nothing collecting),
  `a_table_update_naming_no_frame_comes_back_instead_of_being_freed_in_the_callback`,
  `synth::retire_tests::a_collector_freeing_room_mid_callback_never_grows_the_parked_tables`
  (review 6234068339's schedule, the collector freeing a queue slot after the callback's
  hand-on failed),
  `a_save_that_waited_links_nothing_after_any_load_even_one_that_leaves_the_link_as_it_was`;
  `rawdawg-project` `every_set_of_a_preset_link_is_counted_and_sound_edits_are_not`;
  `evolve_previews_are_level_matched_for_listening_only` also checks the document keeps its
  sound.
- Manual (GUI-01, open): on Windows 11 and an Ubuntu desktop, load a 👤 preset, change it, Save
  preset and Replace, then reload it and hear the change. With two windows on one preset, the
  second save asks. A file renamed or deleted in Explorer or Files is refused with Save as preset
  offered, and an identical copy of it is never written. The hover reasons read well, and the header fits at
  1024×720 at 100, 150 and 200 %.
