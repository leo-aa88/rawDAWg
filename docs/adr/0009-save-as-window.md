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
- **Staging (every Save As).** The new project is written into a private folder beside the
  target (`.<name>.saving-<tx>`, `tx` = pid, time, id) that the save makes atomically
  (`create_dir`), locks (`ProjectLock::reserve`, a `create_new` lock file), reads back and syncs
  to disk; a failure removes only that folder. A plain Save As (`persist::save_as_locked`) then
  publishes it with one rename onto the missing name or an empty folder (on Windows an empty
  folder is removed first, only while empty), never over a folder with anything in it: nothing at
  the target is overwritten or removed, also when a sync client or file manager adds files there
  meanwhile. The new project's lock moves with it and is handed to the app.
- **Replacing.** A target with a `project.json` may be replaced only after a question in the
  window, and only if `replace::check_replace` (run on a worker thread) finds a readable rawDAWg
  project that is not the open one, not nested with it either way, not locked by a live rawDAWg,
  and (Windows) on a fixed drive. Cancel has the keyboard; Enter and Escape answer no; only a click
  on Replace replaces; while the question is open it owns the window's input. **The question**
  takes the target's lock first, then reads `project.json` once: its facts and the fingerprint
  (SHA-256 of the manifest's bytes and of each autosave) come from the same bytes; the lock is held
  from then to the swap (a copy open in another rawDAWg is read-only and neither saves nor
  autosaves). After staging, a **journal** `.<name>.replace-<tx>.json` is written and synced: the
  transaction id, the target and the SHA-256 of the staged manifest. **Commit point**, after the
  journal: the target is checked again by content and our lock must still be the one in its
  folder; then the old folder is renamed to `.<name>.replaced-<tx>` and **the folder actually
  moved** is checked against the same fingerprint and lock, so a write that landed in between
  (another program) puts it back and nothing is replaced (the question is asked again). Then the
  staged copy is renamed into place, rolled back if that fails. The old folder goes to the OS trash
  on a worker thread; it is never deleted outright.
- **Recovery.** A later save into that folder groups leftovers by transaction. It keeps out of
  another live rawDAWg's transactions and of this process's running ones (a registry of active
  transaction ids; a replaced project stays registered until its trash step is done). For the
  rest: folder missing + old aside + a copy matching a journal of the same transaction and target
  → the swap is finished; the same with a journal but a copy that does not match (damaged or
  changed) → the old project is moved back, the copy left in place and reported; folder missing
  without a journal → the old project is moved back; folder missing + only a copy (a Save As
  stopped before publishing) → the copy goes to the trash; folder in place + old aside + no copy →
  the old one goes to the trash; folder in place + only a copy → the copy goes to the trash (it
  may hold unsaved work, so it is not deleted); folder in place + both → left alone, reported.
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
