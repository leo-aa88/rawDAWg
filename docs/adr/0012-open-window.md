# ADR 0012 — File › Open in a window of its own

Status: accepted · Date: 2026-12-01 · Requirements: DATA-01, CORE-06; no specification text
changes · Builds on ADR 0009 (the Save As window)

(Numbers 0010 and 0011 belong to the ASIO and MIDI-route work of PR #43.)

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
  with a project selected) opens; a double click or Enter on a folder goes into it. The field
  takes a name in the shown folder (`Song`, `Song.rawdawg`), a relative or absolute path, `~/…`,
  also a `project.json` or marker path. A click on a recent project shows its folder and puts
  its path in the field; a double click opens it.
- **One judge.** The window never decides whether something is an openable project.
  `file_browser::resolve_open` only tells an existing folder without a `project.json` (a place
  to go) from a candidate (everything else, also a path that does not exist; a bare name gains
  `.rawdawg` when the name as typed is not there). Every candidate goes to `request_open`, and
  `open_project_checked` accepts or refuses it with the messages it had. `resolve_open` reads
  the disk, so it runs on a worker thread once per activation; until it answers the window takes
  only Cancel, Escape and its close button, and an answer is used only for the folder and text
  it was asked for.
- **Unsaved changes.** `request_open` asks as before (`files.open_prompt`). While the Open
  window is open the question is drawn **in it**, in place of the bottom row, and owns the
  window's input; otherwise in the main window as before. Cancel has the keyboard; Enter and
  Escape answer Cancel. **Save and open** and **Discard and open** take only a deliberate act (a
  pointer click, Space pressed anew on the button, an accessibility tool's click), and only
  0.7 s after the question appeared (`QUESTION_READY_AFTER`, the rule of Save As's Replace): the
  question is drawn where **Open** was, one answer throws work away and the other writes over
  the saved project. The question ends with its window.
- **After the choice.** Opened: the window closes, and the read-only notice, the recovery offer
  and the leftover notice appear in the main window as before. Refused (a recording, a save
  being written) or failed: the window stays and says why; the current project is untouched. A
  failed open that found Save As leftovers closes the window, so that notice (a main-window
  window, out of reach behind the modal layer) is in front.
- **The main window meanwhile** waits exactly as for Save As (`file_window_blocks_main_window`):
  a modal layer with **Show it** and **Cancel Open**, no shortcuts, no typed notes, held notes
  released, playback on; Escape there closes the Open window; closing the main window gives the
  Open window up first and then asks about unsaved changes.

## Scope

**Changes:** how File › Open… (and `--ui-preset open-dialog`) lets the user choose a project;
where the unsaved-changes question is drawn while that window is open; `save_as.rs` split into a
shared part and its own.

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
   answers it; Enter, Escape, a held key, and the later clicks of a double or triple click (on
   **Open** or on a row) do not.
4. **A choice that does not open changes nothing.** After a cancelled, refused or failed open
   the current project, its path, lock, history, session autosaves and Compare state are what
   they were.
5. **The window never waits for the disk to draw.** Folder reads, the sidebar's probe and
   `resolve_open` run on worker threads; only the latest answer is used; an answer for a folder
   or text the user has left is dropped and opens nothing.
6. **The main window waits.** While the Open window is an OS window, the main window takes no
   edit, shortcut or typed note; held notes are released; playback goes on. At most one file
   window (Open or Save As) exists.
7. **Save As is unchanged.** Its tests pass with field-path renames only.
8. **Enter on the frame the window opens confirms nothing.**
9. **Dark only**, in the window and its question.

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
- A worker thread cannot be started or ends without answering: an error line, never a window
  waiting forever.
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

### Verification

Headless UI tests in `crates/app/src/ui/tests.rs` (the `open_window_*` tests) drive the real
window through the harness's OS-window helpers, each mutation-checked; `file_browser`'s unit
tests cover `resolve_open`; the Save As suite passes with field-path renames only. The plan and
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

## Compatibility

No file format or preference changes. `--ui-preset open-dialog` keeps its name and opens the
window. `ProjectFilesState::path_input` is gone (the field's text lives in the window's state).
