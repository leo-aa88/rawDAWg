# ADR 0014 — The app icon is one committed ICO

Status: accepted · Date: 2026-12-06 · Owner decisions of 2026-12-06 (artwork, master size,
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
- Made by `cargo xtask icon --source <png>` from a square master of at least 256 px. The
  256 px entry is the master's own pixels, and the smaller ones are Lanczos3 reductions.
  Nothing is upscaled. Only pixels are encoded, so the master's EXIF, ICC and XMP metadata are
  dropped. The same master gives the same bytes. The master is not committed: the 256 px entry
  is the master, so `xtask icon` run on that entry reproduces the committed file, which a test
  checks.
- Reader: `rawdawg_ui::app_icon` (the bytes, `entries`, `png(size)`). It is shared by the app
  and xtask and refuses a malformed file with a reason.
- **Main window:** `native_options()` sets the decoded 256 px entry as the viewport icon. Save As
  and Open set none and inherit it (eframe's wgpu integration copies the parent's icon). If
  decoding ever fails, the window gets the *empty* icon, which eframe treats as "no icon", and
  a warning is logged. `None` would bring the egui logo back.
- **`rawdawg.exe`:** `crates/app/build.rs` compiles `1 ICON "favicon.ico"` into the `rawdawg`
  binary with `embed-resource` (rc.exe from the Windows SDK) on Windows targets. It does not
  run under `DOCS_RS`, the Windows type check from Linux (ADR 0010). Resource id 1 is the first
  icon group, the one Explorer and shortcuts show.
- **Hosted plugin editor windows on Windows:** `Parent::TopLevel` windows get the exe's resource
  1 at the big and small system sizes through `WM_SETICON`. The handles are loaded once and
  kept for the life of the process. Child windows inside other hosts are not touched.
- **Packages:** the deb's hicolor PNGs (all seven sizes) and the Windows payload's `rawdawg.ico`
  and `rawdawg.png` are copied from the ICO, and the installed names stay `rawdawg.*`. Windows
  packaging refuses an exe that does not contain the 256 px entry (`require_icon`; rc.exe
  stores icon images as they are). `xtask verify`'s deb check compares every installed PNG with
  the ICO.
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
- A malformed ICO committed: `rawdawg-ui`'s tests fail on both OSes. At runtime the window has
  no icon and a warning is logged.
- A master that is not square or is under 256 px: `xtask icon` refuses it and names the size.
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

- Automated: `rawdawg-ui` `app_icon` tests (the committed sizes; malformed files refused);
  `rawdawg` `the_main_window_shows_the_rawdawg_icon`; xtask tests (the master rules, the
  committed file regenerating byte for byte, packages copying entries as they are, an exe
  without the resource refused); the deb check in `xtask verify`; lintian. Each new test was
  mutation-checked.
- Manual, open until run: Windows 11 (title bar, taskbar, Alt-Tab and Task Manager at 100 % and
  200 %; `rawdawg.exe` in Explorer; the Start-menu shortcut; Apps & features; the
  `.rawdawgpreset` file icon; Save As and Open; a hosted plugin's top-level editor window) and
  Ubuntu 24.04 GNOME on Wayland and X11 with the deb installed (dock, Activities, app grid,
  Alt-Tab). Screenshots from the WSL2 development machine are not GUI-01 evidence.
