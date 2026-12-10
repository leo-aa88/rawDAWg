# ADR 0013 — File › Open in a window of its own

Status: accepted · Date: 2026-12-01 · Requirements: DATA-01, CORE-06; no specification text
changes · Builds on ADR 0009 (the Save As window)

(Numbers 0010, 0011 and 0012 belong to the ASIO, MIDI-route and sustain-pedal work of PR #43;
this decision was written as 0012 and renumbered when that work was merged first.)

## Context

File › Open… was a single path field in an in-app dialog, with the recent projects' paths as
buttons under it: the user had to know and type a folder path. ADR 0009 gave Save As a dark OS
window with a folder browser; the owner asked (2026-12-01) for the same for Open.

## Decision

- **The window chooses a path and nothing else.** How a project is opened stays what
  `App::request_open` and `App::open_project_checked` do: the lock first, the load under it,
  read-only when held elsewhere, the recovery offer, the leftover notice, the recent list. Save
  As needed a write protocol; Open needs none, and `crates/project` is not touched.
- **Window.** An egui immediate viewport like Save As (ADR 0009 "Window"): title "Open project",
  760×480, centred on the main window, an X11 dialog, out of the Windows taskbar, a dark title
  bar asked for, above rawDAWg's windows only while rawDAWg is the active app; embedded where the
  backend cannot open windows. Path bar (Up, Refresh, crumbs, Show hidden; no New folder), the
  sidebar (recent projects above the places Save As shows), the list (folders and projects take
  clicks; files are listed greyed), and a bottom row with a **Project:** field, **Cancel** and
  **Open**. It starts in the open project's folder; for a never-saved project in the folder of
  the most recent project, else the last Save As folder, else Documents; never the hidden
  per-user working folder. No new preference.
- **One shared browser.** What both windows share moved out of `save_as.rs` into
  `file_window.rs`: the browser's state and drawing, the viewport's builder, the main window's
  wait, and the rule for a question's answers (below). `save_as.rs` keeps what is Save As's own.
- **Choosing.** A double click on a project, **Open**, or Enter (in the field, or in the list
  with something in the field: a selected project's name, or what was typed) opens; a double
  click or Enter on a folder goes into it. The field takes a name in the shown folder (`Song`,
  `Song.rawdawg`), a relative or absolute path, `~/…`, also a `project.json` or marker path. A
  click on a recent project shows its folder and puts its path in the field; a double click
  opens it. Enter counts when pressed anew, in the field and in the list: the repeats of a held
  Enter would ask the unsaved-changes question, take its "no" and ask again. Enter in the field
  is the field's alone (the list does not also take it for a selected folder).
- **One judge.** The window never decides whether something is an openable project.
  `file_browser::resolve_open` only tells an existing folder without a `project.json` (a place
  to go) from a candidate (everything else, also a path that does not exist; a bare name gains
  `.rawdawg` when the name as typed is not there). "Not there" is what the file system says
  (`NotFound`); when it cannot say what is at the typed path (a link that loops, a folder that
  cannot be read: any other error), or at the name with `.rawdawg` added, that error is the
  answer (`OpenTarget::Unknown`): the window shows it and opens nothing, never the project
  beside the name. The same for a folder's project file: a folder is a place to go only when
  the file system says it has no `project.json` (`file_browser::has_manifest`); when that
  cannot be told (the project file a link that loops), typing it shows the error and keeps the
  text, and the Open window's list shows it as a project that is not opened from the list
  (its row's id is that error), never a folder to go into. (Save As's list shows it as a
  folder, as before.) A folder found through the suffix (`Song` typed, `Song.rawdawg` there) is
  judged exactly as if typed with it: a project, a place to go when it has no project file,
  and the lookup error, before anything is asked, when that cannot be told. Every candidate goes to `request_open`, and
  `open_project_checked` accepts or refuses it with the messages it had. A listed project or a
  recent one that the window put in the field (a click on its row) is no typed text: the
  window keeps that row's own path beside the field's text (`Chosen`) until the field is
  edited or the browser shows another folder, and opens that path without a lookup. So a name
  that typed text would be read differently (leading blanks), or that reads the same as
  another (on Ubuntu, bytes that are no UTF-8), opens what its row shows, and a project that
  stopped being one since it was listed is refused by the open instead of being gone into.
  Typed text keeps its `..` for the file system to follow: after a link, `..` is the link
  target's parent (as the system, `--open` and the recent list read it), never the folder by
  the text; only `.` and trailing separators are dropped. A folder gone into through `..` is
  shown without it (Ubuntu: its real path; Windows, which reads `..` by the text itself: folded
  by the text). On Windows a typed drive (`C:`, `C:\`) is that drive's root, never the drive's
  current folder.
- **A listed project is the one opened, or none.** The Open window's listing reads each
  project's id from its manifest, on the listing's worker thread, at most
  `MAX_PROJECT_JSON_BYTES` counted on the open file (Save As's listing reads none). A listed
  project whose id could not be read (a damaged or half-written manifest) is not opened from
  that listing: the window says why and asks for **Refresh**, which reads it again. Opening a
  listed project hands its id to `request_open_expecting`. The request is one value, the path
  with that id (`OpenChoice`): it is the unsaved-changes question (`files.open_prompt`), the open
  waiting for a "Save and open" through Save As (`files.open_after_save`), the question asked
  again when changes came in during that save, and every retry. Another request (Browser ›
  Projects while an embedded Save As waits, say) is a value of its own: it replaces a question
  that is up, never the id of a request waiting for its Save As. Every open of the request
  (`open_choice_checked`) compares the id with the project it loads, after the new project's
  lock is taken and before anything switches: another project at that path (the listed one
  moved away, another put there) is refused with "another project is there now", every time,
  and the user chooses again. **Discard and open** then changes nothing. **Save and open** does
  what it says in that order: it saves (as asked; through Save As for a project never saved),
  and only on that save's own result (`SaveResult::Saved`, never a history that was clean
  before: a failed save keeps the question with its reason) opens through the same checked
  open, which refuses a replaced project and finds the leftovers of an interrupted Save As
  there; the save stands and the status line says "Your project is saved." before the reason
  the open did not happen. (Checking the chosen project
  before saving would read its manifest on the UI thread and keep the open's own failure
  handling from it; the save is the user's own answer.) A recent project and typed text carry
  no id: they open what is at that path when they are opened.
  `resolve_open` reads
  the disk, so it runs on a worker thread once per activation; until it answers the window takes
  only Cancel, Escape and its close button, and an answer is used only for the folder and text
  it was asked for.
- **Unsaved changes.** `request_open` asks as before (`files.open_prompt`). While the Open
  window is open the question is drawn **in it**, in place of the bottom row, and owns the
  window's input; otherwise in the main window, as before, with the same rule for its answers
  (the question about a choice made in the window comes back there after a "Save and open"
  through Save As saw changes come in; one rule for both places). Cancel has the keyboard when
  the question appears; Escape answers Cancel, and so does Enter on any of the three buttons (Enter
  never chooses an answer). **Save and open** and **Discard and open** take only a deliberate act (a
  pointer click, Space pressed anew on the button, an accessibility tool's click), and only
  0.7 s after the question appeared (`QUESTION_READY_AFTER`, the rule of Save As's Replace): the
  question is drawn where **Open** was, one answer throws work away and the other writes over
  the saved project. That moment and Cancel's keyboard belong to each question put, not to the
  window showing it (`OpenPrompt`: the request with its own arming): a new request that takes
  the place of the question on screen (another project chosen in Browser › Projects meanwhile),
  or the same request asked again with a reason (a save or an open that did not happen), waits
  its own 0.7 s and gives Cancel the keyboard again. The question ends with its window, also where the window is embedded and
  another file dialog (New, Save As) takes its place.
- **After the choice.** Opened: the window closes, and the read-only notice, the recovery offer
  and the leftover notice appear in the main window as before. Refused (a recording, a save
  being written) or failed: the window stays and says why; the current project is untouched. A
  failed open that found Save As leftovers the notice did not list yet closes the window, so
  that notice (a main-window window, out of reach behind the modal layer) is in front; a notice
  that was already there closes nothing.
- **The main window meanwhile** waits exactly as for Save As (`file_window_blocks_main_window`):
  a modal layer with **Show it** and **Cancel Open**, no shortcuts, no typed notes, no dropped
  files (one dropped on it is not imported and the status line says so; that holds for Save As
  too, except while a Save As writes, when each import refuses with its own reason), held
  notes released, playback on; Escape there closes the Open window; closing the main window
  gives the Open window up first and then asks about unsaved changes. Each frame the main
  window answers first: what the Open window asked in the same frame (an open a lookup has
  just answered) is done only if **Cancel Open** did not give the window up.
- **The start folder** is looked up without a disk read on the UI thread: the open project's
  folder, the most recent project's, or the last Save As folder are known; the documents folder
  (where a never-saved project starts with no recent project, and the fallback when a
  remembered folder cannot be read) is found by the browser on a worker thread, because on
  Ubuntu that reads the desktop's folder settings from disk. Until it answers the window shows
  "Reading folder…", its path bar takes no click and a name means nothing yet (Enter and
  **Open** do nothing; in Save As no name is checked and Save saves nothing); a folder the user
  goes to meanwhile wins over the answer. Save As starts the same way (it read that folder on
  the UI thread too).

## Scope

**Changes:** how File › Open… (and `--ui-preset open-dialog`) lets the user choose a project;
where the unsaved-changes question is drawn while that window is open, and how its answers are
taken wherever it is drawn (also the question the main window asks for Browser › Projects and
after a Save As: owner review 6251683628); `save_as.rs` split into a shared part and its own.

**Leaves untouched:** `open_project_checked`, `open_project`, the project lock, recovery and
autosaves, the leftover notice's contents, the recent list's contents, Browser › Projects,
`--open` and startup, File › New (an in-app dialog), every Save As behaviour and its write path,
the preferences' schema, the project format.

### Invariants (a counter-example is a defect)

1. **One way in.** Every project the window opens goes through `request_open` and
   `open_project_checked`; the window has no load, lock or recovery code of its own.
2. **Read-only browsing.** Nothing in the Open window creates, renames, moves or deletes
   anything on disk. (A successful open writes what it wrote before: the lock, the preferences.)
3. **Unsaved work is never dropped or written unasked.** Only a deliberate act on **Discard and
   open** or **Save and open**, after the question has been up for `QUESTION_READY_AFTER`,
   answers it, in the Open window and in the main window alike; Enter, Escape, a held key, and
   the later clicks of a double or triple click (on **Open** or on a row) do not. The time counts
   from when that question about that request was first drawn: a question that replaced
   another one on screen, or was asked again, starts its own.
4. **A choice that does not open changes nothing** but the save the user asked for. After a
   cancelled, refused or failed open the current project, its path, lock, history, session
   autosaves and Compare state are what they were, except after **Save and open**: its save is
   done first, as asked, and stands (saved, clean, its autosaves cleared; through Save As in its
   new folder) whether the open follows or not, and the status line says so.
5. **The window never waits for the disk to draw.** Folder reads (with the listed projects'
   ids), the sidebar's probe, the documents folder and `resolve_open` run on worker threads;
   only the latest answer is used; an answer for a folder or text the user has left is dropped
   and opens nothing.
6. **The main window waits.** While the Open window is an OS window, the main window takes no
   edit, shortcut, typed note or dropped file; held notes are released; playback goes on. A
   frame's keys (shortcuts and the typing keyboard) and dropped files are taken as the main
   window was when the frame began, for Open and Save As alike: a file dropped, or a key of the
   typing keyboard pressed, in the frame whose Escape closes the window is not imported or
   played, and a shortcut (Ctrl+Z, Space, F6–F9) in the frame in which a Save As finishes does
   not reach the project just saved; Escape in such a frame is the waiting window's Cancel and
   nothing else (egui keeps that frame's pointer behind the modal layer of the frame before).
   One rule covers every reader of the main window's keys (`App::main_window_takes_keys`):
   Ctrl+S and the other shortcuts, the typing keyboard, and the editors that read keys while
   they are drawn (the playlist's and the piano roll's Delete, Ctrl+X, Ctrl+D, S, the arrows).
   A key counts only when no file window held the main window as the frame began (`step`'s
   snapshot `held_this_frame`) and none is open when it is read. So in the frame in which a
   file window opens, the readers that ran before it opened take their keys, and those after
   it none: the window opens from the File menu while the frame is drawn, after `step`, so a
   Ctrl+S in the frame File › Open… is clicked saves (the main window took it before Open
   existed) and then Open opens, while a Delete in that frame, read by an editor drawn after
   the menu, deletes nothing. A Save As that Ctrl+S opens (a project never saved) takes the
   typing keyboard's key of that frame. (egui gives no widget behind the wait box the keyboard
   focus; the wait box's own buttons keep it.) Accessibility actions (an AccessKit click, focus
   or value change, from a screen reader or a switch control) follow the same rule: egui hands
   them to any enabled widget, modal or not, so while a file window holds the main window
   `step` drops every one from the main window's input but those for the wait box's own buttons
   (`file_window::drop_background_accesskit_actions`), and in a frame in which a file window
   opens, those not yet read reach nothing drawn after it: one opened by the frame's logic
   (Ctrl+S on a project never saved) is fenced before the main window's first part (the menu
   bar), one opened while drawing after the part that opened it
   (`App::fence_accesskit_after_a_file_window_opened`, before and between the main window's
   parts). And in a frame that begins with the main window held, `step`'s first act (before any
   reader of the frame's input, the mixer rename's Enter-and-Ctrl+S splitter included, which
   also asks `main_window_takes_keys`) drops every key, typed text and clipboard event from the
   main window's input but Escape (`file_window::keep_keys_for_the_wait_box`), unless one of
   the wait box's buttons has the keyboard: a widget behind the box that still has the
   keyboard (from before the window opened, or given it by an AccessKit Focus, which egui
   applies as the frame begins) reads nothing. (Tab still reaches the wait box: egui moves the
   keyboard as the frame begins.) The same drop of keys and typed text happens at the transition, when a
   file window opens during a frame (`App::fence_input_after_a_file_window_opened`, before the
   main window's first part, between its parts and after the file dialogs): an Enter in a
   rename field in the frame Ctrl+S opens Save As commits nothing. And a draft in the main
   window is never committed by the keyboard being taken from it while the main window waits
   (Escape, which egui applies as the frame begins, Tab to the wait box, a click on it): the
   fields that commit when they lose the keyboard (a Math node's expression, a graph
   parameter's typed value, a pattern's, a track's and a channel's new name, the mixer's rename
   dialog, the project's (File › Rename project) and the effect search) commit only on a loss
   the user caused, and keep the draft otherwise, until the field is taken up again. The song
   tempo's typed number is egui's own (a `DragValue` that applies its text when it loses the
   keyboard, and gives it up on Escape): a loss the file window caused (Escape, a click on the
   waiting main window, which egui answers by taking the keyboard from the field) never
   applies it, and it is given up, as egui's Escape gives it up; nothing else of it is kept. egui reports a loss for two frames after it
   happened (`Response::lost_focus` looks back two frames), so a loss caused while held still
   reads as one in the free frames after the window closes; a per-frame gate would let that
   commit (or pair it with a fresh Enter pressed elsewhere). One record decides for every such
   field (`App::suspended_fields`, `SuspendedFields::left_by_the_user`, read in place of
   `lost_focus()`): a field that has or loses the keyboard in a held frame is suspended, and
   commits nothing on a loss until it has the keyboard again in a frame the main window takes
   keys (a click into it, or the keyboard it kept through the hold). While the wait box is up
   it owns the main window's keyboard: at the start of every held frame, before anything is
   drawn, any other widget there that has it gives it up (`wait_box_takes_the_keyboard`), so
   Tab reaches the box's buttons (egui passes the keyboard on with Tab only from a widget that
   can take input, and none behind the modal layer can); no widget behind the box asks for the
   keyboard by itself meanwhile (the playlist's track rename asks once, as the rename starts;
   the graph's node search only while the main window takes keys). A file window opens only
   from a main window at rest (`App::main_window_mid_gesture`, checked where Save As and the
   Open window open): not while a pointer button is held on it (a drag, or a press egui may
   still make one: egui keeps a drag going behind a modal layer) nor while an editor's drag has
   not ended (a note, clip or automation drag, a synth control or waveform stroke). Ctrl+S then
   opens nothing and the status line says to let go first; the drag stays the user's, and its
   release commits it as always. No drag outlives the button: at the end of a frame with no
   button down, a drag whose editor was hidden before its release (F6 to F9 or a view tab with
   the button still down) ends as its release would have, by its own editor (its undo gesture,
   auditioned notes and working copy with it), and an undo gesture still open in the frame egui
   ended a drag in, a control's whose release was not drawn (a fader, a knob, the tempo; a drawn
   one commits as it is drawn), is committed (`App::finish_abandoned_gestures`). The quantize
   preview holds an undo gesture without any drag, until its dialog applies or cancels it: it
   stays, and belongs to its project. Saving (in place, Save As: its window too), the Open
   window, opening another project, a new one and recovering wait until it is applied or
   cancelled, and say so (`App::project_busy`, with the waits for a Save As being written and a
   recording): no file holds a preview, and none carries it into the next project. A project
   switch closes the quantize dialog (`piano_roll::close_quantize`), so nothing it captured
   acts on the next project. No write records a preview: Save in place, an autosave and a
   never-saved project's first working manifest write the committed project
   (`History::committed`: the copy of the project the history keeps from the open gesture's
   first preview step, at the committed revision; one copy per gesture, so producing it costs
   one copy of the project however long the preview runs), so the revision Save marks saved
   describes the bytes written (Escape cancelling a drag after a Save leaves the project clean
   and as saved), a recovery offer holds committed work only, and no writer has to wait. The
   quantize preview takes a preview step only when its strength or grid changes: left open, it
   adds no step and recompiles nothing. That snapshot holds only while the open gesture stays
   its owner's until the owner applies or cancels it: the history's gesture has an owner
   (`GestureOwner`: the piano roll's drags, the quantize preview, the playlist's drags, and each
   control by its widget's id), and only that owner previews into it, commits or cancels it
   (`History::preview`, `commit_gesture`, `cancel_gesture`, refused for anyone else). A control
   dragged while another gesture is open (a fader during a quantize preview) cannot start its
   own, so it changes nothing and resolves nothing. A control's gesture is owned by the widget
   egui drags for it (`gesture_owner::of_control`: a slider's rail or its value field), and a
   control has that owner only while its own response is in that drag (egui reports it dragged,
   or its drag stopping this frame): any other control's change during the drag (a typed value,
   a key, a screen reader's Increment on the tempo or a pan, which egui applies without a drag)
   has no owner, takes the ordinary edit path, and is refused while the gesture is open, so the
   dragged control's undo step holds that control alone. A control's gesture is committed at
   the end of any frame in which egui no longer drags that widget
   (`App::end_control_gestures_left_open`, every frame): let go, or Escape, which ends egui's
   drag with the button still down, also while the control is hidden (no stop signal and
   button-up need land in one frame); no other owner's gesture is touched. An import (a
   sample, a SoundFont, a MIDI file, a relink) does not start while a gesture is open: its own
   edit would be refused, leaving a copied file behind; it copies nothing and says so. A pointer click is egui's: judged against the modal layer of the frame before, so a
   click of the frame in which a window opens is the main window's, as it was when the frame
   began. **Cancel Open** wins over an open the
   window asks for in the same frame. At most one file window (Open or Save As) exists.
7. **Save As is unchanged**, except for three defects of the shared browser that it had on
   `main` and that are fixed for both windows: Enter in the name field was also taken by the
   list (with a folder selected the browser went into it, dropping a Save still waiting for its
   name check); a held Enter repeated in the list; a sidebar lookup whose thread could not be
   started, or ended without answering, was waited for as long as the window lived. Its tests
   pass with field-path renames only.
8. **Enter on the frame the window opens confirms nothing.**
9. **Dark only**, in the window and its question.
10. **What the window names is what opens.** A project the window put in the field opens by its
    own path; a listed one only with the id read when it was listed, and only if that id is
    still the one at its path, on every try for that choice; typed text means what the file
    system makes of it, `..` after a link included.

### Failure model (must be withstood)

- A folder that is unreadable, gone or slow to answer: the list says why or "Reading folder…";
  the window stays responsive; a start folder that is gone falls back to Documents.
- A typed path that does not exist, is a file, or is a folder without a project: nothing opens,
  the reason is shown, the text stays for correcting.
- A project that disappears, stops being one or is replaced between the listing and the open; a
  manifest that is malformed, too large or from a newer version: "Could not open …" in the
  window, invariant 4 holds.
- The project is held by another rawDAWg: it opens read-only with the notice it had.
- A recording is under way or a Save As is writing: the open is refused with the reason in the
  window; File › Open… does not start while a save is being written.
- The Open window or the main window is closed at any point, also while a check runs or the
  question is up: nothing opens.
- A worker thread cannot be started or ends without answering: the lookup says so in an error
  line, the sidebar shows the places it has; never a window waiting forever.
- Save As leftovers beside a project that fails to open: the notice is reachable.

### Accepted limitations (recorded, not fixed here)

- **Loading runs on the UI thread**, as before: both windows stand still while a large project
  is read and compiled. Moving the load to a worker changes when the lock is taken, when the
  session changes and when the engine swaps; it is a change of its own.
- The list is a snapshot: a change in a folder is seen on Refresh, on coming back, or when the
  open is tried. Whether a listed project loads is known only on Open.
- A `.rawdawg` folder is opened, not entered, from the list; its inside is reachable by typing.
- Only projects are opened here: no `.rawdawgpreset`, no MIDI or audio files, no
  multi-selection, search, deleting or renaming, no audible preview of a project.
- Dates in the list are UTC, as in Save As.
- The project lock's guarantees and what a read-only window may do: ADR 0009 "Scope", issue #47.
- Stacking, the dark title bar, focus hand-over and the taskbar on real desktops are manual
  gates; `--screenshot` captures the main window only (eframe 0.37).
- Ctrl+O is not bound (no document asks for it).
- A project's identity is its manifest's id: a copy that keeps the id (a duplicated folder) put
  at a listed project's path counts as that project and opens. A recent project and a typed
  path carry no id and open what is at their path then.
- The Open window's listing reads each listed project's manifest for its id (at most the
  largest manifest a project may have, counted on the open file): a folder of many large
  projects lists more slowly there. A project whose manifest cannot be read is listed but not
  opened from the list; the reason shown is the listing's (typing its name lets the open say
  what is wrong with it).
- A project opened through `..` after a link keeps that spelling in its path (as `--open` and
  the recent list always did); the next Open window starts in a folder shown with `..`.

### Verification

Headless UI tests in `crates/app/src/ui/tests.rs` (the `open_window_*` tests) drive the real
window through the harness's OS-window helpers, each mutation-checked; `file_browser`'s unit
tests cover `resolve_open` (its Windows drive cases run on Windows only, so in CI); the Save As
suite passes with field-path renames only. An independent review of the first commit against
this document (2026-12-01) and the owner's review 6246066074 (2026-12-08: typed `..` after a
link, a recent project opened by its text, a listed project replaced before it opened, a
lookup winning over **Cancel Open**, files dropped on the waiting main window, the documents
folder read on the UI thread) and its later reviews (6248809107 to 6254018862: one request
value through Save As and its retries, Enter on the main window's question, a save result, a
question replacing another on screen armed afresh, shortcuts in the frame a Save As finishes,
the playlist's and piano roll's own keys behind a file window, a typed name that cannot be
looked up, the keys of the frame in which a file window opens, accessibility actions behind the
wait box and in the frame Ctrl+S opens Save As, a project file that cannot be looked up, by
either spelling, the mixer rename's save behind the wait box, drafts committed by an
opening frame's Enter or by Escape while held, and by that loss still reported in the free
frames after it, in the project's rename and the song tempo too, a drag going on behind a
file window opened in its middle, a track rename keeping the keyboard from the wait box, a
drag whose editor was hidden before its release blocking both windows, a quantize preview
carried into the next project or refused only by Save As's Save, an autosave or a first
working manifest recording a preview, Save in place recording a drag that Escape then took
back, a recovery snapshot growing with an idle preview, a fader committing the quantize
preview)
found the defects recorded in `PROGRESS.md` ("File › Open window"); their fixes are part of this decision's text above, each with a test that fails
without it. The plan and
its test table: `docs/plans/open-project-window.md`.

## Alternatives

- *The window closes on a choice and the main-window prompt asks about unsaved changes*: less
  code, but Cancel then leaves no window to choose again from, and the answer buttons would not
  have the armed delay.
- *One click on a recent project opens it* (as the old dialog's buttons did): one click fewer,
  but a list in a file window that acts on a single click surprises; the Browser panel's
  Projects list keeps the one-click route.
- *A continuous "what Open would do" line under the field* (as Save As has for Save): another
  worker check per key press and its late answers to drop, for information the list already
  shows.
- *Native OS file dialogs*: rejected in ADR 0009 (not dark, a platform dependency).
- *A file window opened in the middle of a drag ends the drag* (cancelling it, or committing
  it, at the handoff): a drag's state is spread over egui's pointer capture, the history's
  undo gesture, each editor's own gesture and the app's drag states (a wire, a channel being
  moved); ending all of them at the handoff is one more place to miss one. The window waits
  for a main window at rest instead, as Save As already waits for an edit to finish before it
  writes ("Finish the edit first").
- *A control's owner read from egui's dragged widget whatever the response* (the previous
  version): it found the slider's inner widget egui drags, but every other control drawn
  during the drag read the same owner, so a change it reported without a drag of its own (the
  tempo's screen-reader Increment) passed the ownership check and joined the dragged fader's
  undo step. The drag id now counts only for the response egui reports dragged.

## Compatibility

No file format or preference changes. `--ui-preset open-dialog` keeps its name and opens the
window. `ProjectFilesState::path_input` is gone (the field's text lives in the window's state).
