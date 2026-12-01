# ADR 0009 — Save As in a window of its own, and replacing a project after asking

Status: accepted · Date: 2026-11-28 (amended 2026-11-30 and 2026-12-01) · Implements
PROJECT_FORMAT.md ("Save As handles collisions with explicit confirmation; never overwrite project
blindly"); no specification text changes

## Context

File › Save As was a single path field in an in-app dialog: the user had to type a whole folder
path, could not see what was there, and learned only after clicking that a folder already held
something (Save As refused every non-empty folder). The owner asked for a standard Save As: a
dedicated OS window with a folder browser, and chose (2026-11-28) a **separate OS window** over an
in-app one, and **replacing an existing project after confirmation** over never replacing, with
the old project going to the system trash through the `trash` crate.

Slice 1 of M6 had chosen dark in-app dialogs with no OS dialog dependency; that stays (no native
file dialog, no `rfd`). UI_UX.md requires our dialogs to be dark and never to block the UI.

## Decision

- **Window.** Save As is an egui *immediate viewport* (`Context::show_viewport_immediate`): an OS
  window drawn in the main window's frame, its closure borrowing the app directly (no shared
  state behind a lock). It opens centred on the main window (where the system lets apps place
  windows), as an X11 dialog type, 760×480, out of the Windows taskbar; egui asks for a dark
  title bar. Where the backend cannot open windows, egui draws the same contents in an embedded
  window, which keeps the layer-based Escape routing of the other dialogs.
- **Modality.** egui cannot make the main window the owner of another (no `WM_TRANSIENT_FOR`, no
  Win32 owner), so the app does it: while Save As is open in its own window, the main window
  draws a modal layer near its top ("Save As is open in its own window", **Show it**, **Cancel
  Save As**) that takes every click; its shortcuts, Ctrl+S and the typing keyboard are off (held
  notes released; audio and MIDI go on); a click on it, or its coming to the front, asks the
  system to focus Save As. While rawDAWg is the active app (either window has the keyboard) Save
  As asks to stay above (`WindowLevel::AlwaysOnTop`), and becomes an ordinary window while another
  app is used. Escape in the main window closes Save As first; closing the main window gives up
  Save As, then asks about unsaved changes as before.
- **Browser.** Folders are listed on a worker thread per request (only the latest answer is
  kept), so a slow or network folder never stalls either window; the sidebar's places (user
  folders, the project's folder, recent projects' folders, Windows drives) are probed on a thread
  too. Names follow Windows' rules on both systems (forbidden characters, reserved names,
  trailing dot/space, length); the name field also takes a path.
- **Helpers beside the target** are named by the save, never by the project's name itself:
  `.rawdawg-tx-<pid>-<unix ms>-<id>` + `.saving` (the new copy) or `.replaced` (the old project
  moved aside). The names stay short and parse unambiguously for any valid project name (up to
  255 bytes, also ones containing `.saving-`).
- **Staging and checking (every Save As).** The new project is written into a `.saving` folder
  beside the target that the save makes atomically (`create_dir`), locks
  (`ProjectLock::reserve`, a `create_new` lock file), and checks there before the target is
  touched: it reads back, and every file its manifest refers to resolves as the loader requires
  (samples by length and content hash; out-of-line plugin states by name, declared length, the
  size limit and hash). A file the copy lacks is accepted only when the source has no file there
  either (it plays a stand-in already); a file present but not resolving, or one the source could
  not be read for, fails the save, so a damaged copy never replaces a good one. The copy is then
  synced to disk (on Windows through a writable handle). A failure removes only that folder.
- **A new project** (`persist::save_as_locked`) is published with one rename (`replace::publish`,
  nothing else) onto the missing name, or on Ubuntu onto an empty folder, which that rename
  takes in the same step; never over a folder with anything in it. Nothing at the target is
  overwritten, removed or made again, also when the rename fails or a sync client, a file
  manager or another rawDAWg puts something there meanwhile. Windows renames onto no folder, so
  there an existing folder, even an empty one, is not a Save As target
  (`persist::classify_save_target`: "a folder named … is already here"): taking it would mean
  removing the user's folder before the move, and a move that then failed could only put a
  different folder back. The new
  project's lock moves with it and is handed to the app.
- **Replacing.** A target with a `project.json` may be replaced only after a question in the
  window, and only if `replace::check_replace` (run on a worker thread) resolves the canonical
  paths of the target, its parent folder and (when saved) the open project before taking the
  target's lock — refusing if any path cannot be resolved (such as a Windows volume mounted
  without a DOS drive letter) rather than assuming they are separate — and finds a readable
  rawDAWg project that is not the open one, not nested with it either way (directly or through
  a symbolic link), not locked by a live rawDAWg, and (Windows) on a fixed drive. Cancel has the keyboard when the question appears, so Enter answers
  no, as Escape does; Replace is chosen only by a deliberate act on Replace itself: a pointer click,
  Space pressed anew while Replace has the keyboard (not the repeats of a Space held from before),
  or an accessibility tool's click (UI_UX.md: keyboard navigation, accessible controls). Enter
  never replaces: with the keyboard on Replace it answers no too (egui's `Response::clicked()`
  would count Enter there as a click, so the three ways are told apart explicitly). Replace
  takes any of them only 0.7 s after the question appeared
  (`REPLACE_READY_AFTER`; it is drawn where Save was, so the second click of a double click on
  Save would otherwise answer a question nobody has read); while the question is open it owns
  the window's input. **The question**
  takes the target's lock first, then reads `project.json` once: its facts and the fingerprint
  (SHA-256 of the manifest's bytes and of each autosave) come from the same bytes; the lock is held
  from then to the swap (a copy open in another rawDAWg is read-only and neither saves nor
  autosaves). The sequence: the copy staged and checked → the target checked against the
  fingerprint and lock → the old folder renamed aside → the folder moved checked again (a write
  that landed in between puts it back: nothing is replaced and the question is asked again) → the
  copy renamed into place → the copy checked in place as it was staged. Any failure after the
  first rename puts the old project back (moving the copy back out first if it was in place); if
  a rename back fails, nothing more is tried: both projects are kept where they are and the error
  (`PersistError::BothKept`) says where each one is. **The trash.** Only after that does the old
  project go to the OS trash (`OldProject::trash`, never deleted outright), and only if the
  folder in its place is still the copy this replace installed (a mark written into the staged
  copy, `recovery/replaced-by-<save id>`, holding a random token the live replace keeps; any other
  project at that name, however whole, is no proof) and still checks out as a whole project then;
  the identity is read on both sides of the integrity check, so both are of one copy. Otherwise,
  or if the trash refuses, it is kept where it is and the user is told where
  (`replace::Disposal::Kept`). The mark is removed once the trash was tried. Before
  it goes, the old project is renamed beside it to `<name> (replaced).rawdawg` (on a free name),
  so it can be found in the trash under that name (the status line says it), or, kept, as an
  ordinary visible project folder. A trash implementation that panics is caught and reported as
  kept, where it is. Files the open project lacks (it plays stand-ins for them) but the project
  being replaced holds whole are copied into the staged copy, so a replace never throws away the
  only good copy of a sample. A Save As into the folder of the project being saved (or below it)
  is refused (that folder may go once the save is done).
- **One operation** (owner directive, 2026-12-01): staging, checking, the replace and the trash
  step are one worker operation (`replace::save`, run by the app's `run_save` on a worker thread,
  which then lists leftovers in that folder). The new project's lock is held by it throughout
  (taken before the manifest existed) and handed to the app at the end, so nothing opens or
  replaces the copy while its old project is decided about, and nothing needs to share or pin
  that lock. Until the operation answers, the project is held: editing, opening or starting
  another project, every other save (Save, another Save As, autosave) and recovery wait; playback
  goes on. **Closing** waits for the operation (the close request is held back and rawDAWg closes
  once it answered); "Save and close" closes once it answered, unless the old project had to be
  kept: then rawDAWg stays open and says where it is (also when a close request arrives in the
  very frame that brings that answer). The same holds for a replace that failed and could not be
  undone (`PersistError::BothKept`): both locations are said before anything closes.
- **No automatic recovery.** rawDAWg never finishes, undoes or disposes of an interrupted Save As
  on its own: after a crash or a failure it cannot undo, the state on disk may be ambiguous, and
  guessing is what risks a project. `replace::leftovers` lists the `.saving` and `.replaced`
  folders in a project's folder (not those a save of this process uses, nor another running
  rawDAWg's, judged by the folder's own lock record when it has one, so another machine's save
  on a shared drive is not taken for a crash) with what each is and the project's name in it; the app shows them in a notice when
  a project in that folder is opened, when an open fails (the project itself may be what is
  missing: the folder of the requested path is scanned, also when it names a `project.json` or
  marker file; at startup too), and after every Save As there, also a failed one. Notices from
  several folders add up; a new scan replaces only its own folder's entries. The notice
  moves nothing. **Keep as project folders** (the user's choice) renames each to an ordinary,
  visible project folder beside it, `<project name> (left by Save As).rawdawg` on a name that is
  free (`replace::keep_visible`), to open, compare or delete by hand; **Not now** leaves them and
  the notice comes back next time. A Save As or an open never depends on them: a new project's
  name is free or not, and a project folder that is gone (as between a replace's two renames)
  is never made again: nothing that writes into a project folder makes the folder itself
  (`persist::make_dirs_in`: Save in place (`save_project_in_place`), autosave, sample import,
  plugin-state files, both lock paths), and taking a project's lock (`ProjectLock::acquire`)
  checks that `project.json` is there first. Only a per-user working folder of a never-saved
  project is made if missing (`ProjectLock::acquire_working`).
- **The project lock is the one rawDAWg already had** (`lock.rs`: an advisory owner record,
  `recovery/lock.json`, with pid, host and time; a second opener is read-only until it takes the
  lock over). Save As adds only what it needs: `ProjectLock::reserve` (a `create_new` lock file
  in a staging folder this save just made), `moved_to` (the lock follows its folder through a
  rename), and no lock path makes a project folder (`acquire` checks `project.json` is there
  first). One rule changed because Replace depends on it: on this machine a record is live as
  long as its process runs and started before it, **however old the record is** (`is_live`;
  before, a project open for more than six hours read as free, and could then have been
  replaced under its writer). Another machine's record is still judged by its age
  (`STALE_AFTER`, 6 h). For that rule every window on a computer has to name the computer
  alike, so the host name is read from the system (`/proc/sys/kernel/hostname` on Linux,
  `COMPUTERNAME` on Windows) and not from `HOSTNAME`, which only some windows of a desktop
  session inherit. Startup takes the lock first and reads the project under it, as
  File › Open does. A never-saved project's working folder is locked before anything is
  written into it, and its autosaves need that lock too. The lock's own hardening is not part
  of this change (see "Scope").
- **Switching projects waits for a recording** (`recording_blocks`): opening, starting or
  recovering another project while a take is recorded is refused (the take belongs to this
  project's folder). Takes a crash left are recovered only once this window holds the project
  (never while another rawDAWg may be recording into it).
- **Two rawDAWg in one folder** need no coordination beyond that: a publication never overwrites,
  a replace checks its target right before the swap, and a collision in between makes a rename
  fail, which ends as above (the old project back, or both kept and said). Nothing is lost; the
  user decides.
- **Off the UI thread.** The Save As window's save (staging, checking, swapping) runs on a worker
  thread on a snapshot of the project; the window shows "Saving to
  …" and takes no input until it is done; nothing dismisses it from either window, opening another
  project or starting a new one waits for it, and closing rawDAWg waits and then closes. The save
  belongs to the project session it started in (`App::session`, counted up by every project
  switch): a completion in another session leaves the open project's path, lock and history as
  they are and reports the copy. **The project is held** while it writes (`History::hold`): every
  edit, gesture, undo and redo is refused (`CommandError::Held`), imports, drops and recording
  starts wait. Edits still in flight are never dropped: Save As does not start while an edit
  gesture, a control or waveform drag, a recording or an automation Write/Touch pass is under
  way; producers outside the modal main window keep their data until it can be committed (MIDI
  controller changes, plugin windows' edits, an automation pass), also while another edit's drag
  holds the history, and report success only after the commit. So the snapshot written is the open project,
  and nothing has to be carried over afterwards. Playback goes on. Files are hashed in 64 KiB
  chunks (media can be gigabytes).
- **Checks off the UI thread.** What Save would do with the typed name (the target's kind, a file
  in the path, the open project, the free "Song 2" name, at most 200 tries, checked arithmetic) is
  worked out on a worker thread per name and folder; Save pressed meanwhile saves once it is known,
  dispatched after that frame's input and dropped by any edit of the name or folder (the name
  field, a pick in the list, "Use …", a move), so a check that answers late never writes a name
  the user has edited away.
- **Dependency.** `trash` 5.4.0 (MIT), used on Windows only (a Windows-only dependency of
  `crates/project`; default features off except `freedesktop`, which is unused now, and
  `coinit_apartmentthreaded`); new crates in the lock file: `trash`, `urlencoding` 2.1.3 (MIT).
  On Linux `crates/project` uses `libc` (already in the workspace) for the local date in the
  trash's info file, `renameat2(RENAME_NOREPLACE)` and `geteuid`. Windows uses `IFileOperation` with allow-undo and no UI, which may
  delete for good on a drive without a Recycle Bin; hence the fixed-volume check
  (requiring `fs::canonicalize` — matching `trash` 5.4.0's `parent.canonicalize()`, so volumes
  mounted without a DOS drive letter are refused rather than falling back to a host drive letter
  or admitting a target `trash` cannot recycle — then `GetVolumePathNameW` on the canonical path
  followed by `GetDriveTypeW`, checked for both the target and its parent folder and refusing
  network paths or any unidentifiable volume). **On Ubuntu rawDAWg moves the
  folder into the freedesktop home trash itself, by one no-overwrite rename**
  (`replace::move_into_trash`, as the trash specification asks: the name reserved by its
  `info/….trashinfo` file with the original path and the local date, then `renameat2` with
  `RENAME_NOREPLACE` straight to `files/<name>`, never creating an empty placeholder folder
  in `files/` that an interrupted move could leave looking like a trashed project with no
  `project.json`). The `trash` crate is not used there, because it answers a rename across file
  systems by copying the folder and deleting the original entry by entry, and a deletion that
  fails half-way leaves the project rawDAWg reports as kept incomplete, with its whole copy
  unlisted in the trash. No check beforehand can rule that out for every layout (another
  drive, a `Trash/files` redirected by a link, Btrfs subvolumes in one mount), so the
  guarantee is in the operation: a rename that fails, for whatever reason (another file system,
  or a file system that does not support `RENAME_NOREPLACE`), has moved nothing;
  the info file is removed again and the old project is kept beside the
  new one as `<name> (replaced).rawdawg`, said to the user (`Disposal::Kept`). A project on
  another drive or file system than the home trash is therefore replaced but not trashed
  (drives' own trash folders are not used).
  Desktop discoverability and privacy are preserved across the move: `XDG_DATA_HOME` is used
  when absolute, and falls back to `$HOME/.local/share/Trash` only when unset or empty; a
  non-empty relative `XDG_DATA_HOME` (or relative `HOME`) is refused (`Disposal::Kept`) rather
  than falling back, because Ubuntu 24.04's GLib 2.80 (`g_get_user_data_dir`) keeps a non-empty
  relative `XDG_DATA_HOME` verbatim (resolved against GVfs's working directory) while the XDG
  Base Directory specification ignores it, so falling back could place the project where
  Ubuntu's Trash does not look. `Trash`, `Trash/files` and `Trash/info` must be real directories
  rather than symbolic links (`lstat` check, since GVfs 1.54 checks `Trash/files` with `lstat`
  and omits symlinked layouts from Ubuntu's Trash);
  every trash directory rawDAWg creates is made with mode `0700` from its first syscall (and
  `.trashinfo` with `0600`), and before writing or moving anything both `Trash/files` and
  `Trash/info` (with ancestors above `Trash` resolved) must sit behind an effective owner-only
  (`0700` or stricter, owned by this account, on the same file system) boundary (and `Trash`
  itself owned by this account and not group/world-writable without a sticky bit); otherwise
  the old project is kept beside the new one (`Disposal::Kept`).
  What a power cut finds is part of the guarantee: the info file, its entry in `info/` and
  every trash folder the step made are flushed (`fsync` of the file and of each parent folder)
  before the rename, so a rename that reaches the disk never leaves the project in
  `Trash/files` without the record that restores it (possible when `Trash/info` and
  `Trash/files` are on different storage); a flush that fails there stops the step with nothing
  moved. After the rename both folders it changed (`Trash/files` and the folder the project
  left) are flushed before it counts as trashed; if that fails, the project is reported where
  it is now, in the trash folder with its record kept (`Disposal::Unconfirmed`, said to the
  user like a kept project), not as trashed and not as beside the new one. A file system that
  cannot flush a folder therefore refuses the trash step (the project is kept beside the new
  one).

**Amendment (2026-11-30, owner): no automatic recovery.** Review rounds 4–14 of PR #37 built a
journal (staged/authorized/installed states, a file inventory, an install mark), recovery that
finished or undid interrupted swaps on its own and disposed of old projects, name reservations,
the ending of unfinished replaces under new names, and a per-folder lock file shared by Save As,
Replace, recovery and opening. Each round's findings were races and ambiguous states of that
machinery itself. The owner set these constraints instead, which this ADR now records: Save As
holds the project (no edits, no project switching; playback goes on); the new project is saved
into a private staging folder and checked before the destination is touched; the original is
preserved if the replace fails; an ambiguous interrupted save keeps both copies and tells the user
rather than recovering or disposing of anything automatically; the old project goes to the trash
only after a successful replace and check. The machinery above was removed with it (`replace.rs`
from about 2,460 to about 1,250 lines with its tests).

**Amendment (2026-12-01): the lock protocol is not part of this change.** The owner asked for a
diagnosis of why the review did not converge, and then for whatever the PR needs to be approved;
this supersedes the directive of the same day that the lock gets one protocol in this PR. After the 2026-11-30 redesign, rounds 15–22 moved from
Save As to the project lock: a pinned and shared lock, then a new protocol (`lock.sync` held
under an OS file lock, `lock.json` published by a rename, conditional take-over, refresh), then
a session fingerprint checked before every Save, autosave and take-over ("Project changed on
disk"). Each round's findings were again about the newest mechanism: of the eleven findings of
rounds 19–22, ten were about `lock.rs`, the session check or the order of locking and reading
(the last round also failed Windows CI on a new lock test), and those ten concerned behaviour
`main` has had since before this PR: how a lock is taken, taken over and released, and what an
ordinary Save checks. That work is removed from this PR and kept
on `feat/project-lock-protocol`; the "Scope" section below records what Save As answers and
what it accepts. Kept from those rounds, because they belong to Save As or do not depend on the
protocol: Save As as one held operation through the trash step; the close decisions (a kept old
project or `BothKept` is said before rawDAWg closes); startup locking before reading; the
same-machine liveness rule and the host name read from the system; the visible `(replaced)` name in the trash; a panicking trash; a
missing sample kept from the replaced project; no Save As into the project being saved;
project switches waiting for a recording; takes recovered only by the window that holds the
project; a save worker that stops unexpectedly listing its folders.

Closing: while unsaved changes wait for an answer, every close request is cancelled; the prompt
being open is not an answer.

Deferred edits and leaving the project: edits that arrive while a save holds the project (a
MIDI controller, a plugin window outside the modal main window) are committed when the hold ends.
Every decision that leaves or saves the project (Save, Save As, opening another project,
closing, and the open or close that follows a "Save and …" Save As) first commits them, so an
unsaved change is either saved or asked about, never carried into the next project.

## Scope: what Save As is built and reviewed against

A Save As that replaces a folder is a sequence of file operations by path, on two operating
systems, with no step that swaps two folders at once. Every check in such a sequence is followed
by a moment in which another program could change what was checked. Review rounds 1–22 of PR #37
kept finding such moments, and each fix added a mechanism with moments of its own. This section
says which of them the design answers and which it accepts, so that a finding can be judged
against it.

**Must hold** (a counter-example is a defect):

- *One person, one computer, any number of rawDAWg windows, every action the UI offers.* The
  open project is never replaced; a project that another running rawDAWg on this computer
  holds (has open for saving) is read-only in a second window and is refused as a Replace
  target, however long it has been held; nothing is replaced without the question, only by a
  click on Replace, and not by a click that was on its way before the question could be read.
- *rawDAWg, the computer or the power stops at any point of a Save As.* Every project that
  existed before is whole on disk afterwards: at its name, in a folder the leftover notice
  lists, or (a stop during the trash step itself) beside the new project under the visible
  name `<name> (replaced).rawdawg` or in the system trash with the record that restores it
  there. Nothing is finished, undone or thrown away without the user.
- *A file operation fails* (a full disk, a permission, a refused rename, a trash that refuses
  or panics). The old project is back at its name, or both are kept and the error says where
  each is. A failed save never removes anything it did not make.
- *The project being saved is damaged* (a sample or plugin state that is missing, unreadable
  or does not match its hash). A copy that does not check out never replaces a good project.
- *Something already is at a new project's name*, also when it appears while the save runs (a
  sync client, a file manager, another rawDAWg): it is never overwritten or removed
  (publication is one rename onto a missing name or an empty folder).
- *The old project is never deleted.* It goes to the system trash, or stays in a folder the
  user is told about.

**Accepted** (known limits; a finding that needs one of these is recorded, not fixed here):

- *Another process changes the folders between two consecutive file operations of one Save As*
  (it moves, renames or swaps a project folder, or writes its manifest, in the moment between
  rawDAWg's check and its next step). The replace checks its target right before the swap and
  again right after it, and the trash step checks the copy it installed; what can still slip
  between two system calls is accepted. Closing those windows needs handle-based or
  transactional file operations that Windows and Ubuntu do not offer for folders in a portable
  way. The cost stays bounded: the replaced project is in the trash, not gone.
- *Two computers working in one folder on a shared drive.* The lock is advisory there and a
  record older than six hours reads as free, as before this change.
- *A window that shows a project read-only holds no lock.* Once the window that held the
  project lets go, the project can be replaced while the read-only window still shows it. That
  window writes nothing unless the user takes the lock over (next item).
- *The project lock's own guarantees*, unchanged by this change and tracked on their own
  (issue #47):
  taking it is a read followed by a write (two windows opening the same project in the same
  instant can both get it); **Take over** makes this window the writer by the user's choice,
  and its next Save writes this window's version over whatever is in the folder then, also
  when the other copy saved since or the project was replaced meanwhile (the manifest it
  replaces is kept as `recovery/project.previous.json`); a lock write that fails or is cut
  short can leave a partial record (read as free) or one naming a window that did not get it;
  on one computer a lock is judged by comparing its time with its process's start time, so a
  system clock set forward by more than that margin while a project is held makes its lock
  read as free. A redesign that answers these
  (an owner record published by a rename under an OS file lock, a session bound to the
  manifest it read, lock refresh for other machines) was built in this PR's rounds 19–22 and
  is kept on the branch `feat/project-lock-protocol` (commit `7c93f7a`) for a change of its
  own; see the 2026-12-01 amendment.

## Alternatives

- *Native OS file dialogs (`rfd`)*: standard look, but not dark, a new platform dependency the
  M6 decision avoided, and no control over replacing (the OS overwrite prompt would delete).
- *Embedded egui window* (in-app): no modality or stacking problems and simpler tests; the owner
  chose a separate OS window.
- *Deferred viewport*: repaints independently, but needs the dialog state behind a lock shared
  with the main window's pass; the immediate viewport's cost (both windows repaint together) is
  small for a dialog.
- *Never replace, offer "Song 2"*: safest, but PROJECT_FORMAT.md allows replacing with explicit
  confirmation and the owner asked for it; "Use “Song 2”" stays beside Replace.
- *Keep the old project as a visible `…replaced-<date>` folder instead of trashing it*: no new
  dependency, but leaves clutter the user must clean up; the owner chose the trash.
- *Journal-driven recovery of interrupted replaces* (built and removed, see the amendment): it
  needed name reservations and a cross-process folder lock to stay safe, and every review found a
  new interleaving; the owner chose to keep both copies and ask.

## Compatibility and limits

Limits that come from keeping the guarantees above with the file operations there are: on
Ubuntu the old project of a replace on another drive or file system than the home trash is kept
visible instead of trashed; on Windows an existing empty folder is not a Save As target (before
this change Save As wrote into one).

No file format changes. Preferences gain `last_save_folder` (optional, defaulted). Found while
checking under WSLg (not GUI-01 evidence): its window manager honours neither the app's raise
request nor the "above" level, so a Save As opened at startup (`--ui-preset save-as`) can sit
under the main window there; opened from the menu it is on top. Injected keyboard input does not
reach X windows there either. eframe 0.37 paints immediate viewports without screenshot
requests, so `--screenshot` captures the main window only. The stacking, dark title bar,
Recycle Bin and refused-drive behaviour on Windows 11 and an Ubuntu desktop are manual gates.
