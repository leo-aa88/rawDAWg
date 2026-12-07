//! The icon Windows shows for `rawdawg.exe` (ADR 0014), checked through Windows itself: the
//! built exe, and an exe built for real from a checkout under a folder with a non-ASCII name
//! (rc.exe reads resource scripts in the system's ANSI code page). Windows only.
#![cfg(windows)]

use std::path::Path;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{EnumResourceNamesW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW};
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, RT_GROUP_ICON};
use windows_sys::core::{BOOL, PCWSTR};

const ICON_ID: u16 = 1; // rawdawg_ui::app_icon::RESOURCE_ID

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// The exe's icon groups, in the order Windows enumerates them (Explorer shows the first): a
/// number, or a quoted name.
///
/// # Safety
/// `module` is a module loaded as a resource image.
unsafe fn icon_groups(module: HMODULE) -> Vec<String> {
    unsafe extern "system" fn collect(_: HMODULE, _: PCWSTR, name: PCWSTR, out: isize) -> BOOL {
        // SAFETY: `out` is the Vec passed below, alive for the enumeration; a name above 0xFFFF
        // is a NUL-terminated string owned by the module
        unsafe {
            let out = &mut *(out as *mut Vec<String>);
            if (name as usize) <= 0xFFFF {
                out.push((name as usize).to_string());
            } else {
                let len = (0..).take_while(|&i| *name.add(i) != 0).count();
                out.push(format!("{:?}", String::from_utf16_lossy(std::slice::from_raw_parts(name, len))));
            }
        }
        1
    }
    let mut groups: Vec<String> = Vec::new();
    // SAFETY: the callback only appends to `groups`, which outlives the call
    unsafe { EnumResourceNamesW(module, RT_GROUP_ICON, Some(collect), &mut groups as *mut Vec<String> as isize) };
    groups
}

/// Windows shows the rawDAWg icon for `exe`: the exe holds one icon group, numbered 1, and
/// Windows loads it at 16, 32 and 256 px.
fn assert_windows_shows_the_icon(exe: &Path) {
    let name = ICON_ID as usize as *const u16;
    // SAFETY: a NUL-terminated path; the module is mapped as resources only (no code runs) and
    // freed below; the icon handles are destroyed after the check.
    let (groups, icons) = unsafe {
        let module = LoadLibraryExW(wide(exe).as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_AS_IMAGE_RESOURCE | LOAD_LIBRARY_AS_DATAFILE);
        assert!(!module.is_null(), "{} could not be opened as a resource image", exe.display());
        let groups = icon_groups(module);
        let icons: Vec<(i32, bool)> = [16, 32, 256]
            .iter()
            .map(|&s| {
                let icon = LoadImageW(module, name, IMAGE_ICON, s, s, LR_DEFAULTCOLOR);
                if !icon.is_null() {
                    DestroyIcon(icon as _);
                }
                (s, !icon.is_null())
            })
            .collect();
        FreeLibrary(module);
        (groups, icons)
    };
    assert_eq!(groups, [ICON_ID.to_string()], "{}: Explorer shows the first icon group, so group {ICON_ID} must be the only one", exe.display());
    for (size, loaded) in icons {
        assert!(loaded, "Windows could not load the {size} px icon from {}", exe.display());
    }
}

#[test]
fn windows_shows_the_rawdawg_icon_for_the_built_exe() {
    assert_windows_shows_the_icon(Path::new(env!("CARGO_BIN_EXE_rawdawg")));
}

/// The real build (this crate's build.rs, resource script and icon, the same embed-resource and
/// the same environment, so the same resource compiler) from a checkout whose path has
/// characters outside ASCII: the icon's source, OUT_DIR and the staged script all live under it.
#[test]
fn the_icon_resource_builds_from_a_checkout_under_a_non_ascii_folder() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let root = std::env::temp_dir().join(format!("rawdawg-ícone-José-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app = root.join("crates").join("app");
    std::fs::create_dir_all(app.join("src")).unwrap();
    std::fs::create_dir_all(root.join("assets").join("icons")).unwrap();
    // what build.rs reads, where it reads it, as it is; the toolchain pin applies there too
    for file in ["crates/app/build.rs", "crates/app/rawdawg.rc", "assets/icons/favicon.ico", "rust-toolchain.toml"] {
        std::fs::copy(repo.join(file), root.join(file)).unwrap_or_else(|e| panic!("copying {file}: {e}"));
    }
    // the workspace's locked versions of embed-resource and its dependencies
    std::fs::copy(repo.join("Cargo.lock"), app.join("Cargo.lock")).unwrap();
    let workspace = std::fs::read_to_string(repo.join("Cargo.toml")).unwrap();
    let embed_resource = workspace.lines().find(|l| l.starts_with("embed-resource =")).expect("the workspace pins embed-resource");
    std::fs::write(
        app.join("Cargo.toml"),
        format!("[package]\nname = \"rawdawg\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[[bin]]\nname = \"rawdawg\"\npath = \"src/main.rs\"\n\n[build-dependencies]\n{embed_resource}\n\n[workspace]\n"),
    )
    .unwrap();
    std::fs::write(app.join("src").join("main.rs"), "fn main() {}\n").unwrap();

    let target = root.join("target");
    let out = std::process::Command::new(env!("CARGO"))
        .current_dir(&app)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .args(["build", "--offline", "--target-dir"])
        .arg(&target)
        .output()
        .unwrap();
    assert!(out.status.success(), "the build from {} failed:\n{}", root.display(), String::from_utf8_lossy(&out.stderr));
    assert_windows_shows_the_icon(&target.join("debug").join("rawdawg.exe"));
    let _ = std::fs::remove_dir_all(&root);
}
