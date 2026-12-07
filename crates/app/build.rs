//! Compiles the rawDAWg icon into `rawdawg.exe` on Windows (ADR 0014), so Explorer, shortcuts,
//! a pinned taskbar item and the portable zip show it before any window opens. Other targets
//! need nothing here: Linux takes the icon from the desktop entry and the window's own icon.

use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let ico = manifest.join("..").join("..").join("assets").join("icons").join("favicon.ico");
    // the resource script, ASCII only and naming no path: `1 ICON "rawdawg.ico"`; id 1 is
    // `rawdawg_ui::app_icon::RESOURCE_ID`, the first icon group, the one Explorer shows
    let script = manifest.join("rawdawg.rc");
    println!("cargo:rerun-if-changed={}", ico.display());
    println!("cargo:rerun-if-changed={}", script.display());
    println!("cargo:rerun-if-env-changed=DOCS_RS");
    // DOCS_RS: the Windows code type-checked from Linux (ADR 0010) links nothing
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") || std::env::var_os("DOCS_RS").is_some() {
        return;
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    // rc.exe reads the script in the system's ANSI code page, so the script names no path: the
    // icon is copied next to it under an ASCII name, and embed-resource passes OUT_DIR to rc.exe
    // as an include directory (`/I`, on the command line, which is Unicode).
    std::fs::copy(&ico, out.join("rawdawg.ico")).unwrap_or_else(|e| panic!("copying {} into OUT_DIR: {e}", ico.display()));
    let rc = out.join("rawdawg.rc");
    std::fs::copy(&script, &rc).unwrap_or_else(|e| panic!("copying {} into OUT_DIR: {e}", script.display()));
    // the resource compiler, for the test that compiles this script from a non-ASCII folder
    if let Some(rc_exe) = std::env::var_os("RC").map(PathBuf::from).or_else(|| embed_resource::find_windows_sdk_tool("rc.exe")) {
        println!("cargo:rustc-env=RAWDAWG_RC_EXE={}", rc_exe.display());
    }
    if let Err(e) = embed_resource::compile_for(&rc, ["rawdawg"], embed_resource::NONE).manifest_required() {
        panic!("{e}: the rawDAWg icon could not be compiled into rawdawg.exe. MSVC builds use rc.exe from the Windows SDK (CONTRIBUTING.md).");
    }
}
