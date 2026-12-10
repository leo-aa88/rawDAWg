# Implementation plan — File › Open in a window of its own

Status: implemented on branch `feat/open-window`, the four owner decisions with their defaults
(ADR 0013 holds what was decided and what an independent review changed; the desktop gate is
open) · Date: 2026-12-01 · Requirements: DATA-01, CORE-06 (no specification text changes) ·
Builds on ADR 0009 (the Save As window, PR #37, merged as `a8c0120`)

## Goal

File › Open… is a single path field in an in-app dialog with a list of recent paths under it: the
user has to know and type a folder path. It becomes what Save As became: a dark OS window of its
own with the same folder browser, in which the user sees their folders and projects and opens one
with a double click.

The window **chooses a path and nothing else**. How a project is opened (lock first, load under
it, read-only when held elsewhere, the recovery offer, the leftover notice, the recent list) stays
what `App::request_open` and `App::open_project_checked` do today. This is the line that keeps
the change small: Save As needed a new write protocol; Open needs none.

## What exists today

| Piece | Where | State |
|---|---|---|
| Open dialog: path field + Recent buttons, in-app `egui::Window` | `crates/app/src/ui/project_files.rs` (`FileDialog::Open` arm of `show`) | replaced by this plan |
| Entry points: File › Open…, `--ui-preset open-dialog` | `crates/app/src/ui/mod.rs` (`menu`, `App::new`) | re-pointed |
| Other open routes: Browser › Projects list, `--open`, startup | `mod.rs` (`browser`), `App::new` | untouched |
| `request_open` → unsaved question (`files.open_prompt`) → `open_project_checked` | `project_files.rs` | untouched, except where the question is drawn |
| Save As window: viewport shell, modality, folder browser, name/replace logic, all in one module | `crates/app/src/ui/save_as.rs` (920 lines) | browser and shell extracted, behaviour unchanged |
| Folder listing on worker threads, places, name rules | `crates/app/src/ui/file_browser.rs` | reused; one function added |
| OS-window test helpers (`in_window`, `window_click`, `window_key`, `window_type`, `settle_workers`) | `crates/app/src/ui/tests.rs` | reused; `settle_workers` generalised |

## Design

### The window

- An egui immediate viewport like Save As (ADR 0009 "Window"): title **Open project**, viewport id
  `rawdawg-open`, 760×480, min 520×340, centred on the main window, X11 dialog type, out of the
  Windows taskbar, dark title bar requested, above rawDAWg's windows only while rawDAWg is the
  active app. Where the backend cannot open windows, egui draws the same contents embedded and
  Escape is routed by layer, as for Save As.
- Layout, top to bottom: path bar (Up, Refresh, crumbs, **Show hidden**; no **New folder**) ·
  sidebar and list · bottom row (**Project:** field, a status/error line, **Cancel**, **Open**).
- Sidebar: **Recent projects** (name; the path on hover) above the places Save As shows.
- List: folders, projects, files, as in Save As. Folders and projects take clicks; files are
  shown greyed (they say what a folder holds) and take none.
- It starts in the open project's folder; for a never-saved project in the folder of the most
  recent project, else `last_save_folder`, else Documents (never the hidden per-user working
  folder). Field empty, nothing selected. No new preference: after a successful open the opened
  project's folder *is* the next start folder.

### Choosing

- Double click on a folder, or Enter with a folder selected: go into it. Backspace: up. Up/Down:
  move the selection (all while no text field has the keyboard, as in Save As).
- Click on a project: selected, its name in the field. Double click on it, **Open**, or Enter (in
  the field, or in the list with a project selected): open it.
- The field takes what Save As's name field takes, read as something to open: a name in the shown
  folder (`Song`, `Song.rawdawg`), a relative or absolute path, `~/…`, also the path of a
  `project.json` or `project.rawdawg` marker (as `resolve_project_dir` accepts today). A typed
  path that is an existing folder without a `project.json` is a place to go: the browser goes
  there.
- Click on a recent project: the browser shows its folder and the field holds its path. Double
  click: open it.
- **One judge.** The window never decides whether something is an openable project. A new
  `file_browser::resolve_open(dir, typed) -> OpenTarget` only tells `Folder(path)` (an existing
  folder without `project.json`: navigate) from `Candidate(path)` (everything else, also a path
  that does not exist; a bare name gains `.rawdawg` when the name as typed is not there). Every
  candidate goes to `request_open`, and `open_project_checked` accepts or refuses it with the
  messages it has today. So a recent project that is gone still produces "Could not open …" and
  the leftover scan, as now.
- `resolve_open` reads the disk, so it runs on a worker thread, once per activation (not per key
  press: there is no "what Open would do" line to keep current). Until it answers the window
  shows "Checking …" and takes only Cancel, Escape and its close button, which drop the answer.
  An answer is used only if the folder and the field are still the ones it was asked for.

### Unsaved changes

`request_open` already asks (**Save and open** / **Discard and open** / **Cancel**) by setting
`files.open_prompt`; today the question is a window inside the main window. While the Open
window is up the main window is behind a modal layer, so:

- When `files.dialog == Some(FileDialog::Open)`, the question is drawn **in the Open window**, in
  place of the bottom row, and owns the window's input (the browser is disabled behind it), the
  way the replace question does in Save As. Otherwise (Browser › Projects list, a Save As that
  ended with late edits) it is drawn in the main window as today. One state, one place at a time.
- **Cancel** has the keyboard when the question appears; Enter and Escape answer Cancel and
  return to browsing. **Save and open** and **Discard and open** take only a deliberate act
  (pointer click, Space pressed anew on the button, an accessibility tool's click), and only
  0.7 s after the question appeared. That is PR #37's double-click finding applied here: the
  question is drawn where **Open** was, and one of its answers throws work away while the other
  writes over the saved project. The delay and the "deliberate act" test are lifted out of
  `save_as::confirm_row` and shared, not copied.
- The three answers do what they do today. **Save and open** on a never-saved project opens Save
  As (the Open window gives way to it: `files.dialog` holds one window) and opens the chosen
  project once that save is done (`open_after_save`). A save that is refused (read-only) keeps
  the question up with the reason.
- The question ends with its window: closing the Open window by any route clears
  `files.open_prompt`.

### After the choice

- Opened: the window closes (as `open_project_checked` closes the dialog today); the read-only
  notice, the recovery offer and the leftover notice appear in the main window, unchanged.
- Refused (`request_open` returns without opening: a recording is under way, a Save As is
  writing) or failed (`open_project_checked` returns false): the window stays open and shows the
  reason in its error line; the current project is untouched. `request_open` gains a return value
  for this (`Opened` / `Asked` / `Refused(reason)`); its other callers ignore it.
- Failed *and* the leftover scan found folders: the window closes, so the notice (a main-window
  window) is in front with the error in the status line. A notice behind the modal layer would be
  out of reach.

### The main window meanwhile

Exactly Save As's rule, made to cover both windows: `save_as_blocks_main_window` becomes
`file_window_blocks_main_window` (`dialog` is `SaveAs` or `Open`, and viewports are not embedded).
The modal layer reads "Open is in its own window" / **Show it** / **Cancel Open**; shortcuts,
Ctrl+S and the typing keyboard are off, held notes are released, playback, audio and MIDI go on;
a click on the main window or its coming to the front focuses the Open window; Escape there
closes it; a close request for the main window gives the Open window up first and then asks about
unsaved changes as before.

### Code shape

| File | Change |
|---|---|
| `crates/app/src/ui/file_window.rs` (new) | What both windows share, moved out of `save_as.rs`: `Browser` (folder shown, listing, `Lister`, places, selection, hidden toggle, fallback folder, scroll state; `go`, `refresh`, `poll`, `visible`, `move_selection`); drawing of path bar, places and list (returning events: picked, activated, went to a folder); list keys; the viewport shell (builder, centring, window level, close request, fresh Escape); `main_window_waits` with the window's name; `modified_label`; the armed-question helper (`REPLACE_READY_AFTER` becomes `QUESTION_READY_AFTER`, plus the click/Space/accessibility test). |
| `crates/app/src/ui/save_as.rs` | Keeps what is Save As's own: name, target check, new folder, replace question, actions. `SaveAsState` holds a `browser: Browser`. No behaviour change. |
| `crates/app/src/ui/open_window.rs` (new) | `OpenState` (browser, field text, the resolve job and its injectable function for tests, question timing), `App::show_open_window()` (start folder, places and recent on a thread), `show`, bottom row, question row, actions (`Cancel`, `Activate(text)`). |
| `crates/app/src/ui/file_browser.rs` | `resolve_open` and `OpenTarget`, with unit tests. Module comment: the browser of both windows. |
| `crates/app/src/ui/project_files.rs` | `FileDialog::Open` arm of `show` calls `open_window::show`; `path_input` goes; `request_open` returns its outcome; `close_file_dialog` clears `open_prompt` for the Open window; the in-main-window question is skipped while the Open window draws it; layer/field ids for Open; the close-request and Escape branches cover both windows. |
| `crates/app/src/ui/mod.rs` | File › Open… and `--ui-preset open-dialog` call `show_open_window()`; the four `save_as_blocks_main_window` uses and the focus forward use the shared rule. |
| `crates/app/src/ui/tests.rs` | New tests (below); Save As tests get the field path `save_as.browser.…` (23 mechanical references, no assertion changes); the tests that set `FileDialog::Open` or `path_input` (seven sets across five tests) drive the window instead; `settle_workers` waits for either window. |

## Scope, invariants, failure model, accepted limitations

Recorded in [ADR 0013](../adr/0013-open-window.md) ("Scope"); reviews judge findings against it.

## Slices

Each slice ends with the six checks of AGENTS.md green, tests mutation-checked, and a local
commit. Branch `feat/open-window` from `origin/main` (the checkout is on the merged
`feat/save-as-window`, nine commits behind).

1. **Record the decision.** ADR 0013 (0010–0012 are taken by PR #43; written as 0012 and renumbered when PR #43 was merged first): context,
   decision and alternatives from "Design"; the Scope, Invariants, Failure model and Accepted
   limitations sections move there, and this file keeps the slices and links to it. `PROGRESS.md`
   entry.
2. **Extract the shared window** (`file_window.rs`), no behaviour change. Evidence: the Save As
   tests pass with only `save_as.browser.` renames; `git diff` of `tests.rs` shows no changed
   assertion.
3. **Browse and open.** `open_window.rs`, `resolve_open`, entry points, the main window's wait,
   Escape and close routes, the embedded fallback; `path_input` removed. A clean project opens by
   double click, button, Enter, typed name and typed path. Tests 1–6, 10–12 below.
4. **Questions and refusals.** The unsaved question in the window with its armed answers; the
   `request_open` outcome; refused and failed opens; the leftover case. Tests 7–9, 13.
5. **Recent projects** in the sidebar. Test 14. The migrated tests that used the old Recent
   buttons land here.
6. **Records.** `docs/USER_GUIDE.md` (the project paragraph, "File › Open" in the desktop
   section and in troubleshooting), `docs/verification/requirements.md` (DATA-01, CORE-06
   evidence), `PROGRESS.md` (the gate "Save As window on desktops" becomes "File windows on
   desktops" and gains the Open steps; commands with exit statuses), the `--ui-preset` help text
   in `cli.rs`. Then one independent review that gets the diff and ADR 0013, not conclusions.

## Verification criteria

Headless UI tests in `crates/app/src/ui/tests.rs`, driving the real `App` through the window
helpers; each is mutation-checked (the guarded line broken, the test seen to fail, restored).

| # | Test | Guards |
|---|---|---|
| 1 | File › Open… opens an OS window (title, size, dialog type, centred) in the right start folder for a saved, a never-saved and a first-run project; never the per-user folder | design |
| 2 | Browsing: double click, Up, crumbs, places, Show hidden, arrows, Backspace; files are listed and take no click; no "New folder" is drawn | inv. 2 |
| 3 | A clean project opens by double click, by select + **Open**, by select + Enter, by typed `Song`, `Song.rawdawg`, a relative path, an absolute path, and a `project.json` / marker path (`~` and `~/…`: `resolve_open`'s unit test); a typed folder path navigates | design |
| 4 | After opening: window closed, lock held and the old one released, recent list updated; a held project opens read-only and a crashed one offers recovery, in the main window | inv. 1 |
| 5 | Enter on the opening frame, and Enter with nothing typed or selected, open nothing; Escape, the close button, **Cancel** and **Cancel Open** close without opening | inv. 4, 8 |
| 6 | The main window waits: its clicks edit nothing, shortcuts and typed notes are off, held notes released, playback continues; **Show it** and focusing the main window send `Focus` to the Open window; above only while active | inv. 6 |
| 7 | Unsaved changes: the question is in the window; Enter and Escape answer Cancel; a double click on **Open** and a triple click on a row answer nothing; **Discard and open** and **Save and open** are refused before the delay (the window's clock is injected) and taken after; never-saved goes through Save As and then opens; read-only keeps the question with the reason | inv. 3 |
| 8 | Failed opens (missing path, a folder that is no project, malformed `project.json`): reason in the window, window still open, project, lock, history, session autosaves and engine unchanged | inv. 4 |
| 9 | Refused while recording, with the reason in the window | failure model |
| 10 | A listing held on a gate does not stall the window and only the latest answer shows; a `resolve_open` held on a gate whose text is edited or whose window is cancelled meanwhile opens nothing when released | inv. 5 |
| 11 | Embedded fallback: drawn in the main window, Escape routed by layer; the field shares no text-undo history with Save As (migrated test) | design |
| 12 | A browse-and-cancel session leaves the folder tree as it was (names and modification times, set with `File::set_modified`) | inv. 2 |
| 13 | Closing the main window while the Open window (or its question) is up gives the window up and then asks about unsaved changes; a failed open with Save As leftovers closes the window and shows the notice | failure model |
| 14 | Recent: click shows the folder and fills the field, double click opens; a recent project that is gone says "Could not open" and lists its leftovers | design |
| — | `file_browser` unit tests for `resolve_open` (names, suffix, paths, folders, files, missing) | one judge |
| — | The whole existing Save As suite, unchanged in its assertions | inv. 7 |

Commands, all exit 0 before a push is proposed: `cargo fmt --all -- --check`, both `clippy`
invocations (host and `x86_64-pc-windows-msvc`), `cargo test --workspace --locked`,
`cargo xtask verify --suite headless`, `xvfb-run -a cargo xtask verify --suite plugins`.

**Not provable here (BLOCKED, stay open in `PROGRESS.md`):** on Windows 11 and an Ubuntu desktop,
the Open window appears dark-titled, centred and above the main window, out of the taskbar;
clicking the main window brings it back; typing, Enter, Escape, arrows and Backspace work in it;
a project on a network share lists without freezing the window.

## Owner decisions (defaults chosen above; say so to change one)

1. **Where the unsaved-changes question appears** when the choice was made in the Open window:
   in that window (planned), or the window closes and the existing main-window prompt asks. The
   second is less code but Cancel then leaves no window to choose again from.
2. **Recent projects:** click selects, double click opens (planned), or one click opens, as the
   Recent buttons and the Browser's Projects list do today.
3. **Ctrl+O** for File › Open…: not in this plan (no document asks for it); one line and one
   test if wanted.
4. **Loading off the UI thread:** left as an accepted limitation; worth an issue if large
   projects make the freeze noticeable.
