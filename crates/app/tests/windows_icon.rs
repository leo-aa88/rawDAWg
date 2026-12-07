//! The icon Windows shows for `rawdawg.exe` (ADR 0014), checked through Windows itself: the
//! built exe, and an exe built for real from a checkout under a folder with a non-ASCII name
//! (rc.exe reads resource scripts in the system's ANSI code page). Windows only.
#![cfg(windows)]

use std::path::Path;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    EnumResourceLanguagesW, EnumResourceNamesW, FindResourceW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW, LoadResource, LockResource, SizeofResource,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, RT_GROUP_ICON, RT_ICON};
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

/// The language versions of resource `id` of type `kind`, as Windows enumerates them.
///
/// # Safety
/// `module` is a module loaded as a resource image.
unsafe fn languages(module: HMODULE, kind: PCWSTR, id: u16) -> Vec<u16> {
    unsafe extern "system" fn collect(_: HMODULE, _: PCWSTR, _: PCWSTR, language: u16, out: isize) -> BOOL {
        // SAFETY: `out` is the Vec passed below, alive for the enumeration
        unsafe { (*(out as *mut Vec<u16>)).push(language) };
        1
    }
    let mut found: Vec<u16> = Vec::new();
    // SAFETY: the callback only appends to `found`, which outlives the call
    unsafe { EnumResourceLanguagesW(module, kind, id as usize as PCWSTR, Some(collect), &mut found as *mut Vec<u16> as isize) };
    found
}

/// The bytes of resource `id` of type `kind`, as Windows loads them.
///
/// # Safety
/// `module` is a module loaded as a resource image, alive while the bytes are copied.
unsafe fn resource_bytes(module: HMODULE, kind: PCWSTR, id: u16) -> Option<Vec<u8>> {
    // SAFETY: the resource handles belong to `module`; LockResource points into its image, valid
    // for SizeofResource bytes, copied before returning
    unsafe {
        let info = FindResourceW(module, id as usize as PCWSTR, kind);
        if info.is_null() {
            return None;
        }
        let data = LockResource(LoadResource(module, info)) as *const u8;
        (!data.is_null()).then(|| std::slice::from_raw_parts(data, SizeofResource(module, info) as usize).to_vec())
    }
}

/// Windows shows the rawDAWg icon for `exe`: the exe holds one icon group, numbered 1, in one
/// language; each image it lists is in one language and is, byte for byte, the committed
/// icon's entry of that size; and Windows loads the icon at 16, 32 and 256 px.
fn assert_windows_shows_the_icon(exe: &Path) {
    let name = ICON_ID as usize as *const u16;
    // SAFETY: a NUL-terminated path; the module is mapped as resources only (no code runs) and
    // freed below; the icon handles are destroyed after the check.
    let (groups, group_langs, images, icons) = unsafe {
        let module = LoadLibraryExW(wide(exe).as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_AS_IMAGE_RESOURCE | LOAD_LIBRARY_AS_DATAFILE);
        assert!(!module.is_null(), "{} could not be opened as a resource image", exe.display());
        let groups = icon_groups(module);
        let group_langs = languages(module, RT_GROUP_ICON, ICON_ID);
        // GRPICONDIR: reserved, type, count; then 14-byte records: width, …, bytes (8..12), id (12..14)
        let group = resource_bytes(module, RT_GROUP_ICON, ICON_ID).unwrap_or_default();
        let count = group.get(4..6).map_or(0, |c| usize::from(u16::from_le_bytes([c[0], c[1]])));
        let images: Vec<(u32, Vec<u16>, Option<Vec<u8>>)> = (0..count)
            .filter_map(|i| group.get(6 + 14 * i..20 + 14 * i))
            .map(|r| {
                let id = u16::from_le_bytes([r[12], r[13]]);
                (if r[0] == 0 { 256 } else { u32::from(r[0]) }, languages(module, RT_ICON, id), resource_bytes(module, RT_ICON, id))
            })
            .collect();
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
        (groups, group_langs, images, icons)
    };
    assert_eq!(groups, [ICON_ID.to_string()], "{}: Explorer shows the first icon group, so group {ICON_ID} must be the only one", exe.display());
    assert_eq!(group_langs.len(), 1, "{}: icon group {ICON_ID} in languages {group_langs:x?}; Windows picks one by the user's language", exe.display());
    let committed = rawdawg_ui::app_icon::entries(rawdawg_ui::app_icon::ICO).unwrap();
    assert_eq!(images.iter().map(|i| i.0).collect::<Vec<_>>(), committed.iter().map(|e| e.size).collect::<Vec<_>>(), "{}: the icon's sizes", exe.display());
    for ((size, langs, bytes), entry) in images.iter().zip(&committed) {
        assert_eq!(langs.len(), 1, "{}: the {size} px image in languages {langs:x?}", exe.display());
        assert!(bytes.as_deref() == Some(entry.png), "{}: the {size} px image Windows loads is not the committed one", exe.display());
    }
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

    let out = std::process::Command::new(env!("CARGO"))
        .current_dir(&app)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .args(["build", "--offline", "--message-format=json", "--target-dir"])
        .arg(root.join("target"))
        .output()
        .unwrap();
    assert!(out.status.success(), "the build from {} failed:\n{}", root.display(), String::from_utf8_lossy(&out.stderr));
    // where Cargo put the exe (a configured build target, for one, adds a folder): its own report
    let exe = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "rawdawg" && m["target"]["kind"].as_array().is_some_and(|k| k.iter().any(|k| k == "bin")))
        .find_map(|m| m["executable"].as_str().map(std::path::PathBuf::from))
        .expect("cargo reported the rawdawg executable");
    assert!(exe.starts_with(&root), "{} is outside the non-ASCII checkout", exe.display());
    assert_windows_shows_the_icon(&exe);
    let _ = std::fs::remove_dir_all(&root);
}
