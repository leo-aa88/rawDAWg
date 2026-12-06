# Implementation plan — the rawDAWg app icon

Status: implemented on branch `feat/app-icon` (ADR 0014 records the decision; the desktop gates
are open). Owner decisions 1–4 were answered on 2026-12-06 ·
Date: 2026-12-06 · Requirements: PLAT-01, PLAT-04 (spec §"Product identity": original visual
assets) · Decision record: ADR 0014 · Source artwork: made by the owner,
`/home/leonardo/favicon_rawdawg.png` (256×256 master)

Implementation note: the ICO reader landed in `crates/ui` (`rawdawg_ui::app_icon`), not in the
app, because xtask needs the same reader for packaging. ADR 0014 describes what was built.

## Goal

rawDAWg shows its own icon everywhere the OS shows one: the main window's title bar, the taskbar
or dock, Alt-Tab, the Save As and Open windows, `rawdawg.exe` in Explorer, the Start-menu
shortcut, Apps & features, the Ubuntu app grid, and the `.rawdawg`/`.rawdawgpreset` file types.
There is one icon, committed once as `assets/icons/favicon.ico`, and everything else is derived
from it.

"Favicon" is the file name the owner asked for. rawDAWg is a native app with no web page, so the
file serves as the application icon. The **installed** names stay `rawdawg.ico` / `rawdawg.png`,
because the desktop entry (`Icon=rawdawg`), the WiX source and the deb check already use them.

## What exists today

| Piece | Where | State |
|---|---|---|
| Main window | `crates/app/src/ui/mod.rs:87` (`ViewportBuilder`, no `with_icon`) | eframe 0.37 falls back to **its own egui logo** (`load_default_egui_icon`) |
| Save As / Open windows | `crates/app/src/ui/file_window.rs:189` | no icon; eframe's wgpu integration inherits the parent's (`wgpu_integration.rs:1405`), so they show the egui logo too |
| Package icon | `xtask/src/package.rs:85` `icon_rgba()` | **drawn by code** (orange saw on a dark rounded square), "rendered at package time (no binary assets in git)" (PROGRESS.md) |
| Windows ICO | `xtask/src/package.rs:126` `write_icon_ico()` | PNG-in-ICO, 16/32/48/256, written into the payload as `rawdawg.ico` |
| MSI | `packaging/windows/rawdawg.wxs` | `<Icon>` for the shortcut and `ARPPRODUCTICON`; installed `RawdawgIcoFile` for the ProgIds. Reads `$(var.Payload)\rawdawg.ico`, so it needs no change |
| deb | `xtask/src/package.rs:393` | hicolor PNGs 16–256; `verify.rs:1166` requires the 256×256 one |
| `rawdawg.exe` resources | none (no `build.rs`) | Explorer, a pinned taskbar item and the portable zip show the generic exe icon |
| Hosted plugin editor windows (top level) | `crates/ui/src/window/win32.rs:71` (`hIcon: null`); `x11.rs:100` sets `WM_CLASS rawdawg` | default icon on Windows; on Linux the dock matches `WM_CLASS` to the desktop entry once installed |
| `.gitattributes` | already lists `*.ico binary`, `*.png binary` | nothing to add |

## The source image

`/home/leonardo/favicon_rawdawg.png`: a 256×256 RGBA PNG, **fully opaque** (black background,
no rounded corners), with white line art of a dog with headphones over a waveform. The first
version was 128×128 and carried EXIF, an ICC profile and Adobe XMP metadata. The ICO is
re-encoded from pixels, so any metadata in the master is dropped. Downscaled with Lanczos,
24 px and up stay readable, while 16 px loses the headphones and the waveform.

## Owner decisions

Answered by the owner on 2026-12-06:

1. **Provenance: the owner made the artwork.** It satisfies the spec's "original visual assets"
   and ARCHITECTURE.md's "owned" rule for `assets/`. No other licence was named, so it ships
   under the project's AGPL-3.0, and the Debian `copyright` file and `THIRD-PARTY-LICENSES.txt`
   need no extra entry. ADR 0014 and `assets/README.md` record that the owner made it.
2. **Master size: the owner supplied a 256×256 master** (the same path, replacing the 128×128
   version). Nothing is upscaled. The 256 px entry
   is the master's own pixels, and every other size is a reduction of it. `xtask icon` refuses
   a master under 256 px, so a 128 px file cannot slip back in.
3. **Shape: used exactly as supplied.** It stays a full black square with no rounded corners or
   transparency, and code does not reshape it.
4. **16 px: a shrunk copy of the art**, derived like the other sizes (accepted limitation below).

Still open, proposed in ADR 0014 for the owner to accept:

5. **Spec wording.** UI_UX.md §1 says "Original, simple waveform-style icon". The new art keeps a
   waveform but leads with the dog. Proposed amendment: "the owner's rawDAWg icon
   (`assets/icons/favicon.ico`): a dog with headphones over a waveform". This is an explicit
   amendment recorded in ADR 0014, not a silent rewrite.

## Design

### One committed asset

- `assets/icons/favicon.ico`: PNG-compressed entries at **16, 24, 32, 48, 64, 128 and 256 px**
  (the Windows shell set plus the hicolor sizes). The pixels are re-encoded from the master, so
  the EXIF, ICC and XMP metadata are dropped.
- Produced by a new **`cargo xtask icon --source <png>`**. It loads the master, requires it to be
  square, resizes it to each size with `image::imageops` Lanczos3, and writes the ICO through the
  existing PNG-in-ICO writer (generalised from `write_icon_ico`). The master must be at least
  256 px. An entry the same size as the master is re-encoded without resampling. Output is
  deterministic: the same master gives identical bytes. Renaming the PNG would only produce a PNG with an `.ico`
  name, which rc.exe and the Windows shell reject, so the ICO has to be generated.
- The procedural `icon_rgba()` and its test are removed. A second, different icon must not
  survive anywhere.
- Documented in `docs/TESTING.md` (xtask interface) and `packaging/README.md`. `assets/` gets a
  short README saying where the icon comes from and how to regenerate it.

### Runtime (main window and its child windows)

- New module `crates/app/src/ui/app_icon.rs`:
  `pub(crate) const ICO: &[u8] = include_bytes!("../../../../assets/icons/favicon.ico");` and
  `fn app_icon() -> Option<egui::IconData>`. It decodes the 256 px entry. The ICO directory
  (6-byte header, 16-byte entries) is read in a few lines, and the entry's PNG goes to
  `eframe::icon_data::from_png_bytes`. This needs no new dependency and no `image` `ico` feature.
- `run` (`mod.rs:87`) moves its `NativeOptions` construction into `fn native_options()` and adds
  `.with_icon(Arc::new(icon))` when decoding succeeds. Save As and Open keep `icon: None` so
  eframe gives them the parent's icon.
- On Windows, eframe sets `ICON_BIG` and `ICON_SMALL` itself (`app_icon.rs` in eframe, sized by
  `GetSystemMetrics`). On X11, winit sets `_NET_WM_ICON`. On Wayland the compositor takes the
  icon from the desktop entry that matches `app_id = "rawdawg"`.

### Windows executable resource

- New `crates/app/build.rs`. Only when `CARGO_CFG_TARGET_OS == "windows"` and `DOCS_RS` is unset
  (the Linux-side Windows clippy, ADR 0010), it writes `OUT_DIR/rawdawg.rc` containing
  `1 ICON "<absolute path to favicon.ico>"` and compiles it into the `rawdawg` binary. It also
  emits `cargo:rerun-if-changed` for the ICO.
- Resource compiler: **`embed-resource`**, following "use libraries for infrastructure". Before
  pinning, check its current version, licence (MIT expected, allowed by `deny.toml`) and
  transitive crates. It uses `rc.exe` from the Windows SDK, which every MSVC build already needs,
  so Windows developers and CI install nothing new. It links into the `rawdawg` binary only
  (`compile_for`), not the plugin DLLs.
- Alternative recorded in the ADR: a ~60-line `.res` writer in `build.rs` passed to `link.exe`
  (no dependency, works cross-compiled). It is rejected unless the audit of `embed-resource` turns
  up a problem.
- Resource ID 1 is the first icon group, which Explorer and shortcuts use. It also lets the
  editor windows load the icon without decoding it (next section).

### Hosted plugin editor windows (Windows top level only)

- In `crates/ui/src/window/win32.rs`, for `Parent::TopLevel` only: after `CreateWindowExW`, load
  `LoadImageW(GetModuleHandleW(null), MAKEINTRESOURCEW(1), IMAGE_ICON, …, LR_SHARED)` at the big
  and small system sizes and send them with `WM_SETICON`. Each call gets a `SAFETY:` comment. A
  null handle (a process without that resource) leaves the default icon in place and is not an
  error. Child windows inside other hosts are never touched.
- X11 top-level editor windows keep relying on `WM_CLASS rawdawg` and the installed desktop
  entry (accepted limitation).

### Packaging

- deb: the hicolor PNGs **are the ICO's entries**, copied byte for byte at 16, 32, 48, 64, 128 and
  256, and not re-rendered. The desktop entry and MIME XML stay unchanged.
- Windows payload: `favicon.ico` is copied as `rawdawg.ico`, plus its 256 px entry as
  `rawdawg.png`. `rawdawg.wxs` stays unchanged.
- `xtask package --format msi|portable` gets a `require_icon(exe)` next to `require_asio`. RT_ICON
  data is stored raw in `.rsrc`, so the check confirms that `rawdawg.exe` contains the 256 px
  entry's bytes. It refuses to package an exe without the icon.

## Scope

Changes: the committed icon, the xtask command that produces it, the runtime window icon, the
Windows exe resource, the Windows top-level editor window icon, the package payloads and their
checks, and the records listed below.

Untouched: the in-app UI (no logo in the About dialog, menus or README, following "keep branding
unobtrusive"), the exported CLAP/VST3 plugins' binaries and editors, the desktop entry, the MIME
types, the WiX ProgIds, and the project format.

## Invariants

1. Exactly one icon exists in the repository. Every installed or displayed icon is
   byte-for-byte an entry of `assets/icons/favicon.ico` or derived from it at runtime.
2. The ICO holds exactly the sizes 16, 24, 32, 48, 64, 128, 256. Each entry is a PNG whose
   decoded size equals its directory size.
3. No window rawDAWg creates shows eframe's egui logo.
4. A missing or undecodable icon never stops rawDAWg from starting or a plugin editor from
   opening. The window then has no icon and a warning is logged once.
5. Windows packages are never produced from an exe without the icon resource.
6. The Linux-side Windows clippy (`DOCS_RS=1 … --target x86_64-pc-windows-msvc`) keeps passing
   with no resource compiler installed.

## Failure model

- `rc.exe` missing on a Windows build: the build fails, and the message names the Windows SDK. A
  silently iconless exe is not acceptable (invariant 5 catches it again at packaging).
- A malformed ICO committed by mistake: unit tests fail in CI on both OSes before anything
  ships. At runtime the app starts without an icon (invariant 4).
- A master that is not square, or smaller than 256 px: `xtask icon` refuses it, and the message
  gives the size it got and the size it needs.
- `LoadImageW` failing in a process without resource 1: the default icon stays and nothing is
  reported to the user.

## Accepted limitations

- Running from `cargo run` on **Wayland** without the desktop entry installed shows the
  compositor's generic icon. winit 0.30 cannot set a Wayland window icon.
- 16 px is a shrunk copy of the full art and reads as a blob (owner decision 4).
- Nothing is larger than 256 px. Windows scales the 256 px entry up for Explorer's extra-large
  view and high-DPI Alt-Tab, and those look slightly soft.
- X11 top-level editor windows get the icon only through the installed desktop entry.
- Third-party plugin GUIs and OS-owned dialogs are not ours to change.

## Slices (each one tested and recorded before the next)

The working branch `feat/open-window` has a merge in progress. This work goes on its own branch
from `main` (`feat/app-icon`) after that merge is done.

1. **Asset and xtask.** `cargo xtask icon --source /home/leonardo/favicon_rawdawg.png` writes
   `assets/icons/favicon.ico`. Remove `icon_rgba()`. Packaging derives every PNG from the ICO.
   ADR 0014. `assets/README.md`, `docs/TESTING.md`, `packaging/README.md`.
2. **Window icon.** `app_icon.rs`, `native_options()`, tests. User guide: one line in the
   install/start section about where the icon appears.
3. **Exe resource.** `build.rs` + `embed-resource` (dependency audit, `deny.toml`, ADR 0001
   table), `require_icon` in xtask, CONTRIBUTING note on the Windows SDK.
4. **Windows editor windows.** `WM_SETICON` for top-level editor windows.
5. **Records.** PROGRESS.md (decision, commands with exit statuses, open gates),
   `docs/verification/requirements.md` (PLAT-04 evidence), the UI_UX.md amendment if the owner
   agrees.

## Verification criteria

Automated (every new test mutation-checked: break the code, see the test fail, restore it):

- `crates/app`: the committed ICO parses, holds exactly the seven sizes, each entry is a PNG with
  matching dimensions (mutation: drop a size from the xtask list and regenerate).
  `native_options().viewport.icon` is `Some`, is 256×256, and differs from eframe's default egui
  icon (mutation: remove `with_icon`).
- `xtask`: `icon` is deterministic (two runs give identical bytes), refuses a non-square master
  and a master under 256 px (mutation: drop the size check), and writes the 256 px entry
  decoding to exactly the master's pixels. The payload `rawdawg.ico` equals the committed bytes. Each hicolor PNG equals the
  matching ICO entry. `require_icon` accepts bytes containing the entry and refuses bytes
  without it (mutation: make it always pass).
- `xtask verify` deb check: the packaged `hicolor/256x256/apps/rawdawg.png` equals the ICO's
  256 entry (not just "exists").
- lintian: still 0 errors and 0 warnings, including `--pedantic` (icon size matches its
  directory).
- CI on both OSes: the six checks in AGENTS.md, plus `xtask package --format msi|portable` with
  `require_icon` passing on `windows-2022`.

Manual gates (BLOCKED on this WSL2 machine, which has no Windows desktop and is not GUI-01
evidence; they stay open in PROGRESS.md until run):

- Windows 11: the title bar, taskbar, Alt-Tab and Task Manager show the icon at 100 % and 200 %.
  So do `rawdawg.exe` in Explorer (portable zip), the Start-menu shortcut, Apps & features, the
  `.rawdawgpreset` file type, the Save As / Open windows, and a hosted plugin's top-level editor
  window.
- Ubuntu 24.04 (GNOME, Wayland and X11), deb installed: the dock, Activities, the app grid and
  Alt-Tab. On X11, `cargo run` shows the icon without the deb.
