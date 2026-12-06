//! Compiles the rawDAWg icon into `rawdawg.exe` on Windows (ADR 0014), so Explorer, shortcuts,
//! a pinned taskbar item and the portable zip show it before any window opens. Other targets
//! need nothing here: Linux takes the icon from the desktop entry and the window's own icon.

use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let ico = manifest.join("..").join("..").join("assets").join("icons").join("favicon.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    println!("cargo:rerun-if-env-changed=DOCS_RS");
    // DOCS_RS: the Windows code type-checked from Linux (ADR 0010) links nothing
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") || std::env::var_os("DOCS_RS").is_some() {
        return;
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let rc = out.join("rawdawg.rc");
    // id 1 is `rawdawg_ui::app_icon::RESOURCE_ID`: the first icon group, the one Explorer shows.
    // rc.exe reads forward slashes; a backslash in an .rc string would be an escape.
    let path = ico.to_string_lossy().replace('\\', "/");
    std::fs::write(&rc, format!("1 ICON \"{path}\"\n")).expect("writing rawdawg.rc");
    if let Err(e) = embed_resource::compile_for(&rc, ["rawdawg"], embed_resource::NONE).manifest_required() {
        panic!("{e}: the rawDAWg icon could not be compiled into rawdawg.exe. MSVC builds use rc.exe from the Windows SDK (CONTRIBUTING.md).");
    }
}
