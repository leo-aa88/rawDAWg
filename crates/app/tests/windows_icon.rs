//! The icon resource Windows loads from `rawdawg.exe` (ADR 0014), checked through Windows
//! itself, and the resource script compiled from a folder with a non-ASCII name (rc.exe reads
//! scripts in the system's ANSI code page). Windows only.
#![cfg(windows)]

use std::path::Path;
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::{FindResourceW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW};
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, RT_GROUP_ICON};

const ICON_ID: u16 = 1; // rawdawg_ui::app_icon::RESOURCE_ID

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

#[test]
fn windows_loads_the_rawdawg_icon_from_the_built_exe() {
    let exe = Path::new(env!("CARGO_BIN_EXE_rawdawg"));
    let name = ICON_ID as usize as *const u16;
    // SAFETY: a NUL-terminated path; the module is mapped as resources only (no code runs) and
    // freed below; the icon handles are destroyed after the check.
    unsafe {
        let module = LoadLibraryExW(wide(exe).as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_AS_IMAGE_RESOURCE | LOAD_LIBRARY_AS_DATAFILE);
        assert!(!module.is_null(), "{} could not be opened as a resource image", exe.display());
        let group = FindResourceW(module, name, RT_GROUP_ICON);
        let icons: Vec<_> = [16, 32, 256].iter().map(|&s| (s, LoadImageW(module, name, IMAGE_ICON, s, s, LR_DEFAULTCOLOR))).collect();
        for &(_, icon) in &icons {
            if !icon.is_null() {
                DestroyIcon(icon as _);
            }
        }
        FreeLibrary(module);
        assert!(!group.is_null(), "{} has no icon group {ICON_ID}", exe.display());
        for (size, icon) in icons {
            assert!(!icon.is_null(), "Windows could not load the {size} px icon from {}", exe.display());
        }
    }
}

#[test]
fn the_icon_script_compiles_from_a_folder_with_a_non_ascii_name() {
    // set by build.rs on a Windows build (not under DOCS_RS, the type check from Linux)
    let Some(rc) = option_env!("RAWDAWG_RC_EXE") else { panic!("build.rs found no rc.exe") };
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("rawdawg-ícone-José-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // what build.rs stages in OUT_DIR
    std::fs::copy(root.join("rawdawg.rc"), dir.join("rawdawg.rc")).unwrap();
    std::fs::copy(root.join("../../assets/icons/favicon.ico"), dir.join("rawdawg.ico")).unwrap();
    let res = dir.join("rawdawg.res");
    let status = std::process::Command::new(rc).arg("/nologo").arg("/fo").arg(&res).arg("/I").arg(&dir).arg(dir.join("rawdawg.rc")).status().unwrap();
    assert!(status.success(), "rc.exe failed in {}", dir.display());
    let compiled = std::fs::read(&res).unwrap();
    let ico = std::fs::read(dir.join("rawdawg.ico")).unwrap();
    // the 256 px image is the last entry of the ICO; rc.exe stores it as it is
    let last = &ico[6 + 16 * (usize::from(ico[4]) - 1)..];
    let (len, at) = (u32::from_le_bytes(last[8..12].try_into().unwrap()) as usize, u32::from_le_bytes(last[12..16].try_into().unwrap()) as usize);
    let png = &ico[at..at + len];
    assert!(compiled.windows(png.len()).any(|w| w == png), "the compiled resources hold the 256 px image");
    let _ = std::fs::remove_dir_all(&dir);
}
