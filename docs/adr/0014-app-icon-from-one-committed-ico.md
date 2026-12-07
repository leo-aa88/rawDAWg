# ADR 0014 — The app icon is one committed ICO

Status: accepted · Date: 2026-12-06 · Revised 2026-12-06 after review 6211260958 of PR #68
(the exe check reads the resource table; the resource script names no path; larger masters are
reduced to 256 px first; PNG entries are checked whole), and after review 6215093972 (one icon
group only; the non-ASCII check is a real build), and after review 6215554814 (one language
version per icon resource; the build test finds the exe from Cargo's report) · Owner decisions of 2026-12-06 (artwork, master size,
shape, 16 px, the UI_UX.md wording) · Amends UI_UX.md §1 ("Original, simple waveform-style
icon") · Plan: `docs/plans/app-icon.md` · Requirements PLAT-01, PLAT-04, spec "Product
identity" (original visual assets)

## Context

rawDAWg had no icon of its own on screen. The main window set none, so eframe 0.37 showed its
own egui logo (`load_default_egui_icon`), and the Save As and Open windows inherited that logo.
The packages carried a different icon, drawn by code at package time (`icon_rgba` in
`xtask/src/package.rs`: an orange saw on a dark rounded square), so that no binary asset lived
in git. `rawdawg.exe` had no icon resource, so Explorer, a pinned taskbar item and the portable
zip showed the generic program icon. Windows top-level windows that host a third-party plugin's
editor had a null class icon.

The owner drew an icon (a dog with headphones over a waveform, white on black) and supplied it
as a 256×256 PNG, asking for it as `favicon.ico`.

## Decision

**One committed file, `assets/icons/favicon.ico`, is the only icon. Everything rawDAWg shows or
installs is one of its entries, byte for byte, or that entry decoded.**

- Contents: PNG-compressed entries at 16, 24, 32, 48, 64, 128 and 256 px
  (`rawdawg_ui::app_icon::SIZES`): the Windows shell sizes plus the hicolor ones.
- Made by `cargo xtask icon --source <png>` from a square master of at least 256 px. A larger
  master is first reduced to 256 px. That 256 px image is the **canonical master**: it is the
  256 px entry, and every smaller entry is a Lanczos3 reduction of it, never of the original.
  So `xtask icon` run on the committed 256 px entry reproduces the committed file byte for
  byte, whatever master it came from; tests check this for the committed file and for a 512 px
  master. A 256 px master is used as it is. Nothing is upscaled. Only pixels are encoded, so the
  master's EXIF, ICC and XMP metadata are dropped. The master is not committed.
- Reader: `rawdawg_ui::app_icon` (the bytes, `entries`, `png(size)`), shared by the app and
  xtask. It is an index: it refuses a malformed file with a reason, including a PNG whose chunks
  do not run from IHDR to an IEND at its very end (a truncated or padded image), but checks no
  CRCs or pixels. Where an image is shown or installed it is decoded: the window icon by eframe,
  and every entry by `xtask` (`validated_icon`) before anything is packaged.
- **Main window:** `native_options()` sets the decoded 256 px entry as the viewport icon. Save As
  and Open set none and inherit it (eframe's wgpu integration copies the parent's icon). If
  decoding ever fails, the window gets the *empty* icon, which eframe treats as "no icon", and
  a warning is logged. `None` would bring the egui logo back.
- **`rawdawg.exe`:** `crates/app/build.rs` compiles `crates/app/rawdawg.rc`
  (`1 ICON "rawdawg.ico"`) into the `rawdawg` binary with `embed-resource` (rc.exe from the
  Windows SDK) on Windows targets. rc.exe reads a script in the system's ANSI code page, so the
  script names no path: the build copies the ICO into `OUT_DIR` as `rawdawg.ico`, which
  `embed-resource` passes to rc.exe as an include directory on the (Unicode) command line. A
  checkout under `C:\Users\José` therefore builds. It does not run under `DOCS_RS`, the
  Windows type check from Linux (ADR 0010). Resource id 1 is the first icon group, the one
  Explorer and shortcuts show.
- **Hosted plugin editor windows on Windows:** `Parent::TopLevel` windows get the exe's resource
  1 at the big and small system sizes through `WM_SETICON`. The handles are loaded once and
  kept for the life of the process. Child windows inside other hosts are not touched.
- **Packages:** the deb's hicolor PNGs (all seven sizes) and the Windows payload's `rawdawg.ico`
  and `rawdawg.png` are copied from the ICO, after every entry decodes, and the installed names
  stay `rawdawg.*`. Windows packaging reads the exe's PE resource table (`object`, read-only PE
  support) the way Windows does. Explorer shows the *first* icon group, and named groups sort
  before numbered ones, so the exe must hold **exactly one** icon group (`RT_GROUP_ICON`),
  numbered 1. Windows also picks among *language versions* of a resource by the user's UI
  languages, so the group and every image it lists must each exist in **exactly one** language
  (any one). That group must list exactly the committed sizes, each `RT_ICON` image byte for
  byte the committed entry (`require_icon`). The
  PNG bytes the app embeds for its own window (`include_bytes!`) do not count. `xtask verify`'s
  deb check decodes every installed PNG and compares it with the ICO.
- The procedural icon is removed.

## Alternatives

- **Keep the procedural icon.** Rejected: the owner supplied the brand icon.
- **Commit the PNG master and build the ICO at package time.** Rejected: the owner asked for
  `favicon.ico`, the window icon needs the bytes at compile time anyway, and two committed
  forms of one icon can drift. A test pins the ICO to its own master instead.
- **A hand-written `.res` file passed to the linker.** It needs no dependency and works
  cross-compiled. Rejected in favour of "use libraries for infrastructure"; `embed-resource`
  added only MSVC-host crates (`vswhom`, `vswhom-sys`, `winreg`, all MIT) to the lock file.
- **`winresource`.** It needs `windres` when cross-compiling and offers nothing more here.
- **Checking the exe by searching its bytes for the 256 px PNG** (the first version of this
  PR). Rejected by review 6211260958: the window icon embeds the same bytes, so an exe without
  the resource passed.
- **A hand-written PE resource reader.** Rejected for `object` (Apache-2.0 OR MIT, only
  `memchr` besides), following "use libraries for infrastructure".
- **Decode with `image`'s `ico` feature.** Not needed: the entries are PNGs, and the reader
  finds them in a few lines.

## Compatibility

The desktop entry (`Icon=rawdawg`), the MIME types, the WiX source and the installed file names
are unchanged. The deb gains `hicolor/24x24`. Windows builds now need rc.exe, which the Windows
SDK installs with the MSVC Build Tools that every Windows build already requires. No project
file, preference or plugin ABI changes.

**Amendment to UI_UX.md §1, agreed by the owner on 2026-12-06.** It read "Original, simple
waveform-style icon", and the owner's icon keeps a waveform but leads with the dog. It now reads
"The icon is the owner's rawDAWg icon (`assets/icons/favicon.ico`, ADR 0014): a dog with
headphones over a waveform".

## Scope

Changes: the icon file and its xtask command, the main window's icon, the exe resource, the
icon of Windows top-level editor windows, the package payloads and their checks.

Untouched: the in-app UI (no logo in the About dialog or menus), the exported CLAP/VST3
plugins, the desktop entry, MIME types, the WiX ProgIds, and the project format.

## Invariants

1. One icon in the repository. Every displayed or installed icon is an entry of
   `favicon.ico` or that entry decoded.
2. The ICO holds exactly `SIZES`. Each entry is a PNG whose own size equals its directory size.
3. No window rawDAWg creates shows eframe's egui logo.
4. A missing or undecodable icon never stops rawDAWg from starting or an editor from opening.
5. No Windows package is made from an exe without the icon resource.
6. The Windows type check from Linux (`DOCS_RS=1 … --target x86_64-pc-windows-msvc`) needs no
   resource compiler.

## Failure model

- rc.exe missing or failing on a Windows build: the build script panics with the reason and
  points to the Windows SDK. It never produces a silently iconless exe.
- A malformed ICO committed (a truncated or undecodable entry included): `rawdawg-ui`'s tests
  fail on both OSes, and `xtask` refuses to package it. At runtime the window has no icon and a
  warning is logged.
- A master that is not square or is under 256 px: `xtask icon` refuses it and names the size.
- An exe that carries the icon's bytes but no icon group 1, another icon group besides group 1
  (named or numbered), a second language version of the group or of an image, a group listing a
  missing image, or a group whose images differ from the committed ones: Windows packaging
  refuses it and says which.
- An executable without resource 1 (a test binary): `LoadImageW` returns null, and the editor
  window keeps the default icon.

## Accepted limitations

- `cargo run` on **Wayland** without the desktop entry installed shows the compositor's generic
  icon: winit 0.30 cannot set a Wayland window icon, and compositors read the desktop entry
  that matches `app_id = "rawdawg"`.
- 16 px is a shrunk copy of the full art and loses detail (owner decision).
- Nothing is larger than 256 px. Windows scales up for Explorer's extra-large view.
- X11 top-level editor windows get the icon only through the installed desktop entry
  (`WM_CLASS rawdawg`).
- Third-party plugin GUIs and OS-owned dialogs are not ours to change.

## Verification

- Automated: `rawdawg-ui` `app_icon` tests (the committed sizes; malformed, truncated and padded
  PNGs refused); `rawdawg` `the_main_window_shows_the_rawdawg_icon`; xtask tests (the master
  rules, a 512 px master and the committed file each regenerating byte for byte from their
  256 px entry, packages copying entries as they are, PE images built in the test: the icon
  group found, and refused when absent though the bytes are present, when an image is missing,
  wrong or the group truncated, and when a named group or a second numbered group comes with
  group 1, and when the group or an image has a second language version); the deb check in
  `xtask verify`; lintian. On Windows CI only, `crates/app/tests/windows_icon.rs`: Windows opens
  the built `rawdawg.exe` as a resource image, enumerates its icon groups (exactly one, numbered
  1) and the languages of the group and of each image (one each), loads every image's bytes and
  compares them with the committed entries, and loads the icon at 16, 32 and 256 px; and a real
  `cargo build` of this crate's `build.rs`, resource script and icon (the locked
  `embed-resource`, the same environment and so the same resource compiler) from a checkout
  under `rawdawg-ícone-José-…` produces an exe (found through Cargo's `compiler-artifact`
  report, so a configured build target does not move it out of sight) that passes the same
  Windows check. Each new test was mutation-checked where it runs (the
  Windows-only tests not: no Windows machine here).
- Manual, open until run: Windows 11 (title bar, taskbar, Alt-Tab and Task Manager at 100 % and
  200 %; `rawdawg.exe` in Explorer; the Start-menu shortcut; Apps & features; the
  `.rawdawgpreset` file icon; Save As and Open; a hosted plugin's top-level editor window) and
  Ubuntu 24.04 GNOME on Wayland and X11 with the deb installed (dock, Activities, app grid,
  Alt-Tab). Screenshots from the WSL2 development machine are not GUI-01 evidence.
