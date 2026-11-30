# ADR 0009 — Save As in a window of its own, and replacing a project after asking

Status: accepted · Date: 2026-11-28 · Implements PROJECT_FORMAT.md ("Save As handles collisions
with explicit confirmation; never overwrite project blindly"); no specification text changes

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
- **Helpers beside the target** are named by the transaction, never by the project's name
  itself: `.rawdawg-tx-<pid>-<unix ms>-<id>-<tag>` + `.saving` (the new copy), `.replaced` (the
  old project moved aside) or `.json` (the journal, which names the target). `<tag>` is 8 hex
  digits of the SHA-256 of the target's folder name (case folded): the reservation of that name,
  readable without the journal. The names stay short and parse unambiguously for any valid
  project name (up to 255 bytes, also ones containing `.saving-`).
- **Staging (every Save As).** The new project is written into a `.saving` folder beside the
  target that the save makes atomically (`create_dir`), locks (`ProjectLock::reserve`, a
  `create_new` lock file), reads back and syncs to disk (on Windows through a writable handle); a
  failure removes only that folder. A plain Save As (`persist::save_as_locked`) then publishes it
  with one rename onto the missing name or an empty folder (on Windows an empty folder is removed
  first, only while empty), never over a folder with anything in it: nothing at the target is
  overwritten or removed, also when a sync client or file manager adds files there meanwhile.
  The new project's lock moves with it and is handed to the app.
- **Replacing.** A target with a `project.json` may be replaced only after a question in the
  window, and only if `replace::check_replace` (run on a worker thread) finds a readable rawDAWg
  project that is not the open one, not nested with it either way, not locked by a live rawDAWg,
  and (Windows) on a fixed drive. Cancel has the keyboard; Enter and Escape answer no; only a click
  on Replace replaces; while the question is open it owns the window's input. **The question**
  takes the target's lock first, then reads `project.json` once: its facts and the fingerprint
  (SHA-256 of the manifest's bytes and of each autosave) come from the same bytes; the lock is held
  from then to the swap (a copy open in another rawDAWg is read-only and neither saves nor
  autosaves). **The journal** (rewritten atomically by a rename, synced) records the transaction,
  the target, a state and the **inventory** of the staged copy: every file but its lock, with size
  and SHA-256 (the manifest, media, plugin states). Its states are separate durable steps:
  *staged* (written after staging), *authorized* (written only after the folder actually moved
  aside passed the check against the confirmed fingerprint and lock), *installed* (after the copy
  is in place). The copy also carries a mark naming its transaction (`recovery/replaced-in-<tx>`,
  kept by later saves), the evidence that a folder in place is that copy. The sequence: staged → the target checked again → the old folder renamed aside →
  the folder moved checked (a write that landed in between puts it back; nothing is replaced and
  the question is asked again) → authorized → the copy renamed into place → installed. If that rename fails, the journal
  is first set back to staged (the abort, recorded) and only then the old folder moved back; the
  returned outcome always matches the journal: if the abort cannot be recorded nothing is undone
  and the error says the next tidy-up finishes the replace (`PersistError::ReplacePending`); if
  the old folder cannot be moved back the error says the next tidy-up puts it back. The journal stays
  until the old folder is in the OS trash (on a worker thread; never deleted outright).
- **Recovery.** A later save into that folder groups helpers by transaction. It keeps out of
  another live rawDAWg's transactions and of this process's running ones (a registry of active
  transaction ids; a replaced project stays registered until its trash step is done). For the
  rest: no journal → nothing was moved, a copy goes to the trash; target missing + old aside →
  the swap is finished only if authorized and the copy holds every listed file as listed,
  otherwise the old project is moved back (the copy goes to the trash if never authorized, or is
  kept and reported if authorized but incomplete or changed); target in place + old aside →
  the old one goes to the trash only once authorized and the folder in place is the copy (its
  mark), its manifest reads, and every file that manifest refers to now resolves as the loader
  requires (samples by length and content hash; out-of-line plugin states by name, declared
  length, the size limit and hash), except one with no file at all when the copy was staged: the
  journal records those references as `missing`, and only a reference on that list may be
  absent; any other failure keeps both. The same check runs on the staged copy before anything
  moves (a file present but not resolving refuses the replace: it could throw away a good copy of
  the same file) and before recovery finishes a swap, which then disposes of the old project
  through the same path as a live replace.
  Ordinary loading accepts a missing state with a stand-in, so it is not proof; later saves may
  change the references. Otherwise both are kept and reported (`dispose_replaced`, the one
  disposal path: the trash step right after a live save goes through it too); target in place +
  only a staged copy → the copy goes to the trash; anything else (both helpers beside a folder in
  place, a journal of another transaction or naming a path, an old project without its journal) is
  left alone and reported. Files that were already missing from the source are not in the
  inventory, so their placeholders behave as before.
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
  chunks (media can be gigabytes); a plain Save As lists no inventory.
- **Checks off the UI thread.** What Save would do with the typed name (the target's kind, a file
  in the path, the open project, the free "Song 2" name, at most 200 tries, checked arithmetic) is
  worked out on a worker thread per name and folder; Save pressed meanwhile saves once it is known,
  dispatched after that frame's input and dropped by any edit of the name or folder (the name
  field, a pick in the list, "Use …", a move), so a check that answers late never writes a name
  the user has edited away.
- **Dependency.** `trash` 5.4.0 (MIT), default features off except `freedesktop` and
  `coinit_apartmentthreaded` (no `jiff` dates, no D-Bus portal); new crates: `trash`,
  `urlencoding` 2.1.3 (MIT). Windows uses `IFileOperation` with allow-undo and no UI, which may
  delete for good on a drive without a Recycle Bin; hence the fixed-drive check
  (`GetDriveTypeW`). Linux uses the freedesktop trash (the drive's own trash, else the home
  trash; across drives it copies, then deletes the original).

One owner for a destination: the Save As worker (`replace::save_as_settled`) holds
`replace::settling` (recovery and publication one at a time in this process), settles what an
interrupted replace left in the folder, and only then publishes; if recovery put a project at a
name that was free, replacing it is asked again. The tidy-up after a save holds it too. A
transaction with a journal or a moved-aside project whose tag names the target reserves it, whether
its journal reads or not: Save As and Replace both refuse such a name (`ReplacePending`, naming
the folders), except for one case that ends instead. A transaction that is not running, whose
journal reads and names the target, and whose target is in place has only failed to throw its
replaced project away (the trash refused, or the folder in place no longer passes the check). It
ends when the name is needed again: its folders are renamed to visible project folders
(`<name> (kept by an unfinished replace).rawdawg`), its journal removed, and the save reports
them, also when the save itself then fails (`replace::SaveReport` carries them beside the
result). The reservation check fails closed: a folder, or an entry of it, that cannot be read
refuses the save (no name in it can be shown to be free); it runs before staging and again just
before publication. Every Save As in the crate goes this way, the plain `rawdawg_project::save_as`
included (it drops the lock it does not need). Staging also proves absence: the copy writer fails on any error reading a source file other
than "not found", and a reference the copy lacks is excused only when the source has no file there
either. Between processes, a replace of a running rawDAWg is never recovered.

The folder's claim (`replace::claim`): every change to a transaction target's name in a folder,
together with the check it relies on, happens under an exclusive OS file lock
(`std::fs::File::lock`: `flock` on Ubuntu, `LockFileEx` on Windows) on `.rawdawg-claim` in that
folder. A Save As holds it from its last reservation check through its publishing rename; a
replace from its re-check (the name not reserved by any other transaction, the target still the
one agreed to) through both renames and the journal states between them; recovery, the ending of
an unfinished replace (with its kept folders' names) and the trash step after a replace hold it
while they move anything. So no rawDAWg publishes into a name while another has the project there
moved aside, and recovery never meets a half-done swap of a running save. The lock goes with
the process however it ends, so a crash never leaves a folder claimed; the file stays (removing a
lock file others may wait on would admit two holders); it is hidden (a dot name, and the hidden
attribute on Windows). It is per folder, not per name: operations in one folder take turns, which
is short except for recovery that moves a large project to a trash on another drive. A claim
opens the file anew, so it also holds off other threads of the same process; it is never taken
while held (it would wait for itself), and inside the process it is taken after `settling`. A
folder where the claim cannot be taken (the lock is not supported there, or the file cannot be
made) refuses the save, and recovery there reports and leaves things as they are. Kept folders
of an unfinished replace take only a name that is free: nothing there and not reserved by
another transaction (one interrupted between its renames needs that name to finish); a name that
cannot be checked stops the ending instead of being taken.

Opening a project takes part too: `ProjectLock::acquire` takes the folder's claim (waiting at most
`lock::CLAIM_WAIT`, 5 s, so the UI thread never hangs on another rawDAWg's long trash move; past
it the open is read-only with the reason), checks that `project.json` is still there, and only
then writes its lock, making `recovery/` inside the folder that is there. Nothing that writes into
a project folder makes the folder itself any more (`persist::make_dirs_in`: Save in place
(`save_project_in_place`), autosave, sample import, plugin-state files, both lock paths): a
project folder that is gone, as between a replace's two renames, fails the write instead of being
made again as an empty shell that would block the install and the rollback. Only a per-user
working folder of a never-saved project is made if missing (`ProjectLock::acquire_working`).

Closing: while unsaved changes wait for an answer, every close request is cancelled; the prompt
being open is not an answer.

Deferred edits and leaving the project: edits that arrive while a save holds the project (a
MIDI controller, a plugin window outside the modal main window) are committed when the hold ends.
Every decision that leaves or saves the project (Save, Save As, opening another project,
closing, and the open or close that follows a "Save and …" Save As) first commits them, so an
unsaved change is either saved or asked about, never carried into the next project.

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

## Compatibility and limits

No file format changes. Preferences gain `last_save_folder` (optional, defaulted). Found while
checking under WSLg (not GUI-01 evidence): its window manager honours neither the app's raise
request nor the "above" level, so a Save As opened at startup (`--ui-preset save-as`) can sit
under the main window there; opened from the menu it is on top. Injected keyboard input does not
reach X windows there either. eframe 0.37 paints immediate viewports without screenshot
requests, so `--screenshot` captures the main window only. The stacking, dark title bar,
Recycle Bin and refused-drive behaviour on Windows 11 and an Ubuntu desktop are manual gates.
