//! Save As, onto a new folder or over an existing project the user confirmed (PROJECT_FORMAT.md:
//! "Save As handles collisions with explicit confirmation; never overwrite project blindly";
//! ADR 0009).
//!
//! Every Save As writes the project into a private staging folder beside the target and checks it
//! there (it reads back, and every sample and plugin-state file it refers to is whole) before the
//! target is touched. A new project is then published with one rename onto a missing name or an
//! empty folder, so nothing is ever overwritten. A replace (only of a readable rawDAWg project
//! that is not the open one, not nested with it and not open in another running rawDAWg; its lock
//! is held from the question to the swap) checks the target is still the one confirmed, moves it
//! aside and moves the copy in, then checks the copy in place. Any failure puts the old project
//! back; if even that fails, both are kept and the error says where each is. The old project goes
//! to the OS trash only after that (`OldProject::trash`, off the UI thread), never deleted
//! outright: on a drive without a trash the replace is refused before anything is written
//! (`volume_has_trash`).
//!
//! Nothing is recovered automatically. Folders an interrupted Save As left beside a project are
//! listed (`leftovers`) for the user to decide about, and turned into ordinary project folders
//! only when asked (`keep_visible`).

use crate::lock::{LockInfo, ProjectLock};
use crate::model::Project;
use crate::persist::{PROJECT_FILE, PersistError, SaveTarget, candidates_against, classify_save_target, load_project_dir, parse_project};
use std::fs;
use std::path::{Path, PathBuf};

/// Why an existing project cannot be replaced (each is shown to the user as is).
#[derive(Debug, thiserror::Error)]
pub enum ReplaceRefusal {
    #[error("there is no project in {0}")]
    NotAProject(PathBuf),
    #[error("{0} is not a rawDAWg project that can be read ({1})")]
    Unreadable(PathBuf, String),
    #[error("this is the project you have open; use Save")]
    IsOpenProject,
    #[error("the open project is inside it, or it is inside the open project")]
    Nested,
    #[error("could not confirm the path of {0} ({1})")]
    UnresolvedPath(PathBuf, String),
    #[error("it is open in another rawDAWg (pid {} on {})", .0.pid, .0.host)]
    OpenElsewhere(LockInfo),
    #[error("could not lock it: {0}")]
    LockFailed(String),
    #[error("{0}")]
    NoTrash(String),
}

/// What the confirmation shows about the project to replace, and the lock that keeps another
/// rawDAWg from opening it until the replace is done or given up.
pub struct ReplaceCheck {
    pub target: PathBuf,
    /// The replaced project's own name.
    pub name: String,
    /// When its `project.json` was last written (unix ms).
    pub saved_unix_ms: Option<u64>,
    /// Media files it holds.
    pub samples: usize,
    /// Its autosaves with work its saved version lacks (lost with it).
    pub unsaved_autosaves: usize,
    fingerprint: Fingerprint,
    /// Held from the question to the swap: released when the replace is done or given up.
    lock: ProjectLock,
}

/// What may change on disk while the question is open.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fingerprint {
    /// SHA-256 of the manifest's bytes (an edit that keeps its length and time still differs).
    manifest: Option<[u8; 32]>,
    /// The autosaves by name, each with the SHA-256 of its bytes.
    autosaves: Vec<(std::ffi::OsString, Option<[u8; 32]>)>,
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

/// The fingerprint of `dir`, its manifest given as already read (`None`: unreadable).
fn fingerprint_with(dir: &Path, manifest: Option<&[u8]>) -> Fingerprint {
    // by name, so the folder can be compared after it was moved aside
    let mut autosaves: Vec<(std::ffi::OsString, Option<[u8; 32]>)> = fs::read_dir(dir.join(crate::persist::AUTOSAVE_DIR))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| {
            let hash = fs::read(e.path()).ok().map(|b| sha256(&b));
            (e.file_name(), hash)
        })
        .collect();
    autosaves.sort();
    Fingerprint { manifest: manifest.map(sha256), autosaves }
}

fn fingerprint(dir: &Path) -> Fingerprint {
    let manifest = fs::read(dir.join(PROJECT_FILE)).ok();
    fingerprint_with(dir, manifest.as_deref())
}

fn entry_parent(path: &Path) -> Option<&Path> {
    path.file_name()?;
    Some(match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    })
}

/// Whether `dst` may be replaced by the project open from `src` (None: never saved). Takes the
/// target's lock on success; the confirmation keeps it.
pub fn check_replace(src: Option<&Path>, dst: &Path) -> Result<ReplaceCheck, ReplaceRefusal> {
    check_replace_with(src, dst, &|p| fs::canonicalize(p), &volume_has_trash)
}

fn check_replace_with(
    src: Option<&Path>,
    dst: &Path,
    canonicalize: &dyn Fn(&Path) -> std::io::Result<PathBuf>,
    volume_check: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<ReplaceCheck, ReplaceRefusal> {
    if classify_save_target(dst) != SaveTarget::Project {
        return Err(ReplaceRefusal::NotAProject(dst.to_path_buf()));
    }
    // Establish real path identity and ancestry before touching the target lock: a target, its
    // parent folder (where staging, renaming and `trash` 5.4.0's `parent.canonicalize()` operate),
    // or an open source whose path cannot be canonicalized (such as a Windows volume mounted
    // without a DOS drive letter) cannot be proven disjoint from the open project.
    let dst_real = canonicalize(dst).map_err(|e| ReplaceRefusal::UnresolvedPath(dst.to_path_buf(), e.to_string()))?;
    let dst_parent = entry_parent(dst);
    if let Some(parent) = dst_parent {
        canonicalize(parent).map_err(|e| ReplaceRefusal::UnresolvedPath(parent.to_path_buf(), e.to_string()))?;
    }
    if let Some(src) = src {
        let src_real = canonicalize(src).map_err(|e| ReplaceRefusal::UnresolvedPath(src.to_path_buf(), e.to_string()))?;
        if src_real == dst_real {
            return Err(ReplaceRefusal::IsOpenProject);
        }
        let under = |path: &Path, root: &Path| {
            path.ancestors().skip(1).map(|a| if a.as_os_str().is_empty() { Path::new(".") } else { a }).any(|a| canonicalize(a).is_ok_and(|ar| ar.starts_with(root)))
        };
        if src_real.starts_with(&dst_real) || dst_real.starts_with(&src_real) || under(src, &dst_real) || under(dst, &src_real) {
            return Err(ReplaceRefusal::Nested);
        }
    }
    volume_check(dst).map_err(ReplaceRefusal::NoTrash)?;
    if let Some(parent) = dst_parent {
        volume_check(parent).map_err(ReplaceRefusal::NoTrash)?;
    }
    // the lock first, then one read of the manifest: what the question shows and what the swap
    // later checks against are the same bytes
    let lock = ProjectLock::acquire(dst, false).map_err(|e| match e {
        crate::lock::LockError::Held(info) => ReplaceRefusal::OpenElsewhere(info),
        e => ReplaceRefusal::LockFailed(e.to_string()),
    })?;
    let unreadable = |e: String| ReplaceRefusal::Unreadable(dst.to_path_buf(), e);
    let manifest = dst.join(PROJECT_FILE);
    let meta = fs::metadata(&manifest).map_err(|e| unreadable(e.to_string()))?;
    if meta.len() > crate::MAX_PROJECT_JSON_BYTES as u64 {
        return Err(unreadable(format!("project.json is too large ({} bytes)", meta.len())));
    }
    let bytes = fs::read(&manifest).map_err(|e| unreadable(e.to_string()))?;
    let mut project = parse_project(&bytes).map_err(|e| unreadable(e.to_string()))?;
    let _ = crate::plugin_state::inline(dst, &mut project);
    let saved_unix_ms = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64);
    let fingerprint = fingerprint_with(dst, Some(&bytes));
    Ok(ReplaceCheck {
        target: dst.to_path_buf(),
        name: project.name.clone(),
        saved_unix_ms,
        samples: project.assets.len(),
        unsaved_autosaves: candidates_against(dst, Some(&project), saved_unix_ms).len(),
        fingerprint,
        lock,
    })
}

impl ReplaceCheck {
    /// Whether the project is still as it was when the question was asked, and still ours (no
    /// other rawDAWg took its lock over).
    pub fn still_current(&self) -> bool {
        classify_save_target(&self.target) == SaveTarget::Project
            && fingerprint(&self.target) == self.fingerprint
            && ProjectLock::read(&self.target).as_ref() == Some(&self.lock.info)
    }
}

/// Whether a replaced project can go to the OS trash on the drive of `path`. Windows recycles
/// only on fixed local drives with a resolvable DOS path (elsewhere the shell deletes for good or
/// `trash` 5.4.0's `parent.canonicalize()` fails), so others — and any path whose canonical path
/// or target volume cannot be identified — are refused.
pub fn volume_has_trash(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        check_windows_volume(path, &WindowsVolumeOps { canonicalize: &|p| fs::canonicalize(p), volume_path_name: &win_volume_path_name, drive_type: &win_drive_type })
    }
    #[cfg(not(windows))]
    {
        // the freedesktop trash: the drive's own trash folder, else the home trash
        let _ = path;
        Ok(())
    }
}

/// Windows `DRIVE_FIXED` constant (`Win32::System::WindowsProgramming::DRIVE_FIXED`).
#[cfg(any(windows, test))]
const WIN_DRIVE_FIXED: u32 = 3;

#[cfg(windows)]
const _: () = assert!(WIN_DRIVE_FIXED == windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED);

#[cfg(any(windows, test))]
struct WindowsVolumeOps<'a> {
    canonicalize: &'a dyn Fn(&Path) -> std::io::Result<PathBuf>,
    volume_path_name: &'a dyn Fn(&Path) -> std::io::Result<String>,
    drive_type: &'a dyn Fn(&str) -> u32,
}

/// Resolve the canonical path and actual volume containing `path` on Windows (`GetVolumePathNameW`)
/// and require `DRIVE_FIXED`. Never reconstructs a host drive letter or admits driveless volumes
/// whose canonical DOS path cannot be established (and which `trash` 5.4.0 cannot recycle).
#[cfg(any(windows, test))]
fn check_windows_volume(path: &Path, ops: &WindowsVolumeOps<'_>) -> Result<(), String> {
    let unknown = || "Could not identify the drive or volume for this folder: the old project could not be kept in the Recycle Bin".to_owned();
    let network = || "This is a network location, which has no Recycle Bin: the old project could not be kept there".to_owned();
    if is_windows_unc(&path.to_string_lossy()) {
        return Err(network());
    }
    let full = (ops.canonicalize)(path).map_err(|_| unknown())?;
    if is_windows_unc(&full.to_string_lossy()) {
        return Err(network());
    }
    let mut vol = (ops.volume_path_name)(&full).map_err(|_| unknown())?;
    if vol.is_empty() {
        return Err(unknown());
    }
    if !vol.ends_with('\\') {
        vol.push('\\');
    }
    if is_windows_unc(&vol) {
        return Err(network());
    }
    let query = normalize_windows_volume_root(&vol);
    if (ops.drive_type)(query) != WIN_DRIVE_FIXED {
        let label = query.strip_prefix(r"\\?\").unwrap_or(query);
        return Err(format!("Drive {label} has no Recycle Bin (removable or network drive): the old project could not be kept there"));
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn is_windows_unc(s: &str) -> bool {
    if let Some(rest) = s.strip_prefix(r"\\?\") { rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(br"UNC\") } else { s.starts_with(r"\\") && !s.starts_with(r"\\.\") }
}

#[cfg(windows)]
fn volume_guid_root(s: &str) -> Option<&str> {
    let prefix = r"\\?\Volume{";
    let rest = s.strip_prefix(prefix)?;
    let close = rest.find('}')?;
    let end = prefix.len() + close + 1;
    if s[end..].starts_with('\\') { Some(&s[..=end]) } else { None }
}

/// Strip `\\?\` from a `<letter>:\...` volume mount path shorter than `MAX_PATH` so
/// `GetDriveTypeW` receives standard root syntax (`C:\`, `C:\Mount\USB\`); leave
/// `\\?\Volume{...}\` and long mount paths intact.
#[cfg(any(windows, test))]
fn normalize_windows_volume_root(vol: &str) -> &str {
    if let Some(rest) = vol.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' && rest.encode_utf16().count() < 260 {
            return rest;
        }
    }
    vol
}

#[cfg(windows)]
fn win_volume_path_name(path: &Path) -> std::io::Result<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_FILENAME_EXCED_RANGE, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA};
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    if wide.len() <= 1 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty path"));
    }
    let mut cap = (wide.len() + 2).max(261);
    loop {
        let mut buf = vec![0u16; cap];
        // SAFETY: `wide` is NUL-terminated UTF-16 living across the call; `buf` is a writable
        // buffer of `cap` UTF-16 code units.
        let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if ok != 0 {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            if len == 0 {
                return Err(std::io::Error::other("GetVolumePathNameW returned an empty volume path"));
            }
            return Ok(String::from_utf16_lossy(&buf[..len]));
        }
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error().map(|c| c as u32);
        let too_small = matches!(raw, Some(ERROR_FILENAME_EXCED_RANGE | ERROR_INSUFFICIENT_BUFFER | ERROR_MORE_DATA));
        if too_small && cap < 32_768 {
            cap = (cap * 2).min(32_768);
            continue;
        }
        return Err(err);
    }
}

#[cfg(windows)]
fn win_drive_type(root: &str) -> u32 {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeNameForVolumeMountPointW};
    let wide: Vec<u16> = std::ffi::OsStr::new(root).encode_wide().chain(Some(0)).collect();
    if root.starts_with(r"\\?\") && volume_guid_root(root).is_none() {
        let mut guid = [0u16; 64];
        // SAFETY: `wide` is NUL-terminated UTF-16 living across the call; `guid` is a writable
        // buffer of 64 UTF-16 code units.
        let ok = unsafe { GetVolumeNameForVolumeMountPointW(wide.as_ptr(), guid.as_mut_ptr(), guid.len() as u32) };
        if ok != 0 {
            // SAFETY: `guid` was NUL-terminated by `GetVolumeNameForVolumeMountPointW` on success.
            return unsafe { GetDriveTypeW(guid.as_ptr()) };
        }
    }
    // SAFETY: `wide` is a NUL-terminated UTF-16 root path that outlives the call;
    // `GetDriveTypeW` only reads it.
    unsafe { GetDriveTypeW(wide.as_ptr()) }
}

/// Moves a folder to the OS trash.
pub trait Trash: Send + Sync {
    fn trash(&self, path: &Path) -> Result<(), TrashFailure>;
}

/// Why a folder is not safely in the trash, and where it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashFailure {
    pub why: String,
    /// `None`: nothing was moved, the folder is where it was. `Some`: it was moved there (into
    /// the trash folder), but the move could not be confirmed on disk.
    pub moved_to: Option<PathBuf>,
}

impl From<String> for TrashFailure {
    fn from(why: String) -> Self {
        Self { why, moved_to: None }
    }
}

impl From<&str> for TrashFailure {
    fn from(why: &str) -> Self {
        why.to_owned().into()
    }
}

/// The operating system's trash: the Recycle Bin on Windows (the `trash` crate), the freedesktop
/// home trash on Ubuntu (`move_into_trash`).
pub struct SystemTrash;

impl Trash for SystemTrash {
    fn trash(&self, path: &Path) -> Result<(), TrashFailure> {
        #[cfg(target_os = "linux")]
        {
            trash_with_env(path, std::env::var_os("XDG_DATA_HOME").as_deref(), std::env::var_os("HOME").as_deref())
        }
        #[cfg(windows)]
        {
            trash::delete(path).map_err(|e| e.to_string().into())
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = path;
            Err("this system's trash is not supported".into())
        }
    }
}

/// Resolve the home trash from `XDG_DATA_HOME` / `HOME` and move `path` into it.
#[cfg(target_os = "linux")]
fn trash_with_env(path: &Path, xdg_data_home: Option<&std::ffi::OsStr>, home: Option<&std::ffi::OsStr>) -> Result<(), TrashFailure> {
    let trash = home_trash_from(xdg_data_home, home)?;
    move_into_trash(path, &trash, &TrashOps::real())
}

/// The home trash folder where both the XDG Base Directory specification and Ubuntu's GLib 2.80
/// (`g_get_user_data_dir`) agree: an absolute `XDG_DATA_HOME`, else an absolute `HOME/.local/share`
/// when `XDG_DATA_HOME` is unset or empty. A non-empty relative `XDG_DATA_HOME` is refused instead
/// of falling back to `HOME`, because GLib 2.80 keeps it verbatim (resolved against GVfs's own
/// working directory) while the XDG spec ignores it — so falling back could put the project where
/// Ubuntu's Trash does not look.
#[cfg(target_os = "linux")]
fn home_trash_from(xdg_data_home: Option<&std::ffi::OsStr>, home: Option<&std::ffi::OsStr>) -> Result<PathBuf, String> {
    if let Some(d) = xdg_data_home.filter(|s| !s.is_empty()).map(PathBuf::from) {
        return if d.is_absolute() {
            Ok(d.join("Trash"))
        } else {
            Err(format!("XDG_DATA_HOME ({}) is a relative path, so rawDAWg cannot tell where your desktop trash looks; the old project is kept", d.display()))
        };
    }
    let Some(h) = home.filter(|s| !s.is_empty()).map(PathBuf::from) else {
        return Err("there is no home folder to keep a trash in".into());
    };
    if !h.is_absolute() {
        return Err(format!("HOME ({}) is a relative path, so rawDAWg cannot tell where your desktop trash looks; the old project is kept", h.display()));
    }
    Ok(h.join(".local/share/Trash"))
}

/// The file-system operations `move_into_trash` relies on (tests record or fail each one).
#[cfg(target_os = "linux")]
struct TrashOps<'a> {
    rename: &'a dyn Fn(&Path, &Path) -> std::io::Result<()>,
    sync_file: &'a dyn Fn(&fs::File) -> std::io::Result<()>,
    sync_dir: &'a dyn Fn(&Path) -> std::io::Result<()>,
}

#[cfg(target_os = "linux")]
impl TrashOps<'static> {
    fn real() -> Self {
        Self { rename: &rename_noreplace, sync_file: &fs::File::sync_all, sync_dir: &fsync_dir }
    }
}

/// Move the folder `path` into the freedesktop trash folder `trash` by **one no-overwrite rename**
/// (`renameat2` with `RENAME_NOREPLACE`), so that a trash step that fails or is interrupted has
/// never overwritten anything and never left a fake empty entry in `Trash/files`: the folder is
/// whole where it was.
///
/// As the specification asks: the item's name in the trash is reserved by its `info/….trashinfo`
/// file (made with `create_new` and mode `0600`, written before anything moves; `Name.2`,
/// `Name.3`, … when taken), and `renameat2(RENAME_NOREPLACE)` moves the folder straight to
/// `files/<name>` only if nothing is there yet (never creating an empty placeholder folder in
/// `files/`). If `files/<name>` already appeared meanwhile, the info file is removed and the next
/// name is tried; if the rename fails for any other reason (another drive/file system, or a file
/// system that does not support `RENAME_NOREPLACE`), the info file is removed and the folder is
/// kept beside the replacement.
///
/// Desktop discoverability and privacy: `Trash`, `Trash/files` and `Trash/info` must be real
/// directories, never symbolic links (GVfs checks `Trash/files` with `lstat` and omits symlinked
/// layouts from Ubuntu's Trash, and GIO rejects a symlink at `Trash`). Every trash directory this
/// call creates is made with mode `0700` from its first syscall (never briefly `0755`), and
/// `.trashinfo` with `0600`. Before writing or moving anything, both `files/` and `info/` (after
/// following symlinks above `Trash`) must sit behind an effective owner-only (`0700` or stricter,
/// owned by this account, on the same file system) boundary; otherwise the old project is kept
/// where it is instead of moving a private project into an open or non-enumerable trash.
///
/// What a stop of the computer finds (ADR 0009: an interrupted Save As leaves the old project
/// whole and discoverable): the info file and its entry in `info/`, and every trash folder this
/// call made, are on disk (`sync_file`, `sync_dir`) before the rename, so a rename that survives
/// a power cut never leaves the folder in the trash without the record that restores it to where
/// it was; anything that cannot be put on disk then stops the step with nothing moved. After the
/// rename both folders it changed (`files/` and the one the folder left) are put on disk before
/// it counts as trashed; if that fails the error says where the folder is now
/// (`TrashFailure::moved_to`), and its restore record is kept.
///
/// It is rawDAWg's own because it must never fall back to copying: the `trash` crate (5.4.0)
/// answers a rename across file systems by copying the folder and deleting the original entry by
/// entry, and a deletion that fails half-way leaves the folder incomplete at its place with its
/// copy unlisted in the trash. A rename that crosses file systems here (another drive, a
/// redirected `Trash/files`, another Btrfs subvolume) simply fails and the folder is kept.
#[cfg(target_os = "linux")]
fn move_into_trash(path: &Path, trash: &Path, ops: &TrashOps<'_>) -> Result<(), TrashFailure> {
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::OpenOptionsExt;
    let said = |what: &str, at: &Path, e: std::io::Error| format!("{what} {}: {e}", at.display());
    // where it is, absolutely (its folder resolved; the item itself is not followed)
    let (Some(parent), Some(name)) = (path.parent().filter(|p| !p.as_os_str().is_empty()), path.file_name()) else {
        return Err(format!("{} has no name to keep in the trash", path.display()).into());
    };
    let parent = fs::canonicalize(parent).map_err(|e| said("cannot read", parent, e))?;
    let folder = parent.join(name);
    make_dir_on_disk(trash, ops.sync_dir).map_err(|e| said("cannot make", trash, e))?;
    // GVfs checks `Trash/files` with `lstat` (and GIO `Trash`), skipping symlinked layouts: keep
    // the project beside the replacement rather than moving it somewhere the desktop omits
    require_real_dir(trash)?;
    let (files, info) = (trash.join("files"), trash.join("info"));
    let mut made_subdirs = Vec::new();
    for dir in [&files, &info] {
        match create_private_dir(dir) {
            Ok(()) => made_subdirs.push(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if let Err(why) = require_real_dir(dir) {
                    for prev in made_subdirs {
                        let _ = fs::remove_dir(prev);
                    }
                    return Err(why.into());
                }
            }
            Err(e) => {
                for prev in made_subdirs {
                    let _ = fs::remove_dir(prev);
                }
                return Err(said("cannot make", dir, e).into());
            }
        }
    }
    // require an effective owner-only boundary on both destination and restore record (including
    // existing Trash dirs, symlinked ancestors above Trash and file systems that ignore Unix
    // modes), and that `trash` itself is not owned by someone else or group/world-writable outside
    // a private boundary
    let boundary = check_trash_root_safe(trash).and_then(|()| check_owner_only_boundary(&files)).and_then(|()| check_owner_only_boundary(&info));
    if let Err(why) = boundary {
        for prev in made_subdirs {
            let _ = fs::remove_dir(prev);
        }
        return Err(why.into());
    }
    // `files` and `info` entries in `trash` on disk before anything uses them
    if let Err(e) = (ops.sync_dir)(trash) {
        for dir in made_subdirs {
            let _ = fs::remove_dir(dir);
        }
        return Err(said("cannot write", trash, e).into());
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut text = format!("[Trash Info]\nPath={}\n", trash_info_path(&folder));
    if let Some(date) = local_date_time(now) {
        text.push_str(&format!("DeletionDate={date}\n"));
    }
    for n in 1..=10_000u32 {
        let mut in_trash = name.to_os_string();
        if n > 1 {
            in_trash.push(format!(".{n}"));
        }
        let to = files.join(&in_trash);
        // skip any orphaned payload already at `to` before writing a restore record for it
        match fs::symlink_metadata(&to) {
            Ok(_) => continue,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(said("cannot check", &to, e).into()),
        }
        let mut info_name = in_trash.clone();
        info_name.push(".trashinfo");
        let info_file = info.join(info_name);
        let mut f = match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info_file) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(said("cannot write", &info_file, e).into()),
        };
        // the restore record, and its name in `info/`, on disk before anything moves
        if let Err(e) = f.write_all(text.as_bytes()).and_then(|()| (ops.sync_file)(&f)).and_then(|()| (ops.sync_dir)(&info)) {
            drop(f);
            let _ = fs::remove_file(&info_file);
            return Err(said("cannot write", &info_file, e).into());
        }
        drop(f);
        // publish the actual payload directly without overwriting anything that arrived at `to`
        if let Err(e) = (ops.rename)(&folder, &to) {
            let _ = fs::remove_file(&info_file);
            if e.kind() == ErrorKind::AlreadyExists {
                continue;
            }
            return Err(match e.kind() {
                ErrorKind::CrossesDevices => {
                    "your trash is on another drive or file system than this folder; moving it there would copy it and then delete the original, so it is kept".into()
                }
                ErrorKind::InvalidInput | ErrorKind::Unsupported => {
                    format!("this file system cannot safely move {} into the trash without risking overwriting an existing entry ({e}), so it is kept", folder.display()).into()
                }
                _ => said("cannot move to the trash", &folder, e).into(),
            });
        }
        // moved: both folders the rename changed on disk before it counts as trashed (each is
        // tried; the first failure is said)
        let synced = [&files, &parent].map(|dir| (ops.sync_dir)(dir).map_err(|e| said("could not write", dir, e)));
        if let Some(Err(why)) = synced.into_iter().find(Result::is_err) {
            return Err(TrashFailure {
                why: format!("it was moved into the trash, but that move is not confirmed on disk ({why}); its restore record is {}", info_file.display()),
                moved_to: Some(to),
            });
        }
        return Ok(());
    }
    Err(format!("the trash has no free name left for {}", folder.display()).into())
}

/// Atomically rename `from` to `to`, failing with `AlreadyExists` if anything already exists at
/// `to` (never overwriting it) and with `InvalidInput`/`Unsupported` if the file system does not
/// support `RENAME_NOREPLACE`.
#[cfg(target_os = "linux")]
fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"));
    let from = c_path(from)?;
    let to = c_path(to)?;
    // SAFETY: `from` and `to` are NUL-terminated C strings that live across the syscall, and
    // `renameat2` only reads them.
    let rc = unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Require that `dir` itself (without following a symlink at its final component) is a real
/// directory, not a symbolic link: GVfs checks `Trash/files` with `lstat` and omits symlinked
/// trash directories from the desktop Trash.
#[cfg(target_os = "linux")]
fn require_real_dir(dir: &Path) -> Result<(), String> {
    // strip any trailing slash so `lstat` never follows a symlink at `dir`
    let clean: PathBuf = dir.components().collect();
    let meta = fs::symlink_metadata(&clean).map_err(|e| format!("cannot check {}: {e}", dir.display()))?;
    if meta.is_symlink() {
        return Err(format!("{} is a symbolic link rather than a real folder, so the desktop trash would not show it; the old project is kept", dir.display()));
    }
    if !meta.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    Ok(())
}

/// Create `dir` with owner-only permissions (`0700`) from the first syscall.
#[cfg(target_os = "linux")]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(dir)
}

/// Require that `trash` itself is owned by this account and (unless already behind an owner-only
/// boundary) not world-writable without the sticky bit.
#[cfg(target_os = "linux")]
fn check_trash_root_safe(trash: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if check_owner_only_boundary(trash).is_ok() {
        return Ok(());
    }
    let real = fs::canonicalize(trash).map_err(|e| format!("cannot read {}: {e}", trash.display()))?;
    let meta = fs::symlink_metadata(&real).map_err(|e| format!("cannot check {}: {e}", real.display()))?;
    // SAFETY: `geteuid` takes no arguments, has no preconditions, and always returns the process's
    // effective user id.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!("{} is owned by another account, so the old project is kept private", trash.display()));
    }
    if (meta.mode() & 0o022) != 0 && (meta.mode() & 0o1000) == 0 {
        return Err(format!("{} is writable by other accounts, so the old project is kept private", trash.display()));
    }
    Ok(())
}

/// Require that `dir` (with symlinks resolved) is a directory owned by this account protected by
/// an owner-only (`mode & 0o077 == 0`) directory owned by this account on the same file system.
#[cfg(target_os = "linux")]
fn check_owner_only_boundary(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let real = fs::canonicalize(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let meta = fs::symlink_metadata(&real).map_err(|e| format!("cannot check {}: {e}", real.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    // SAFETY: `geteuid` takes no arguments, has no preconditions, and always returns the process's
    // effective user id.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!("{} is owned by another account, so the old project is kept private", dir.display()));
    }
    let dev = meta.dev();
    for anc in real.ancestors() {
        let m = fs::symlink_metadata(anc).map_err(|e| format!("cannot check {}: {e}", anc.display()))?;
        if m.dev() != dev || m.uid() != euid {
            break;
        }
        if (m.mode() & 0o077) == 0 {
            return Ok(());
        }
    }
    Err(format!("{} is not restricted to your account (needs an owner-only 0700 folder), so the old project is kept", dir.display()))
}

/// A folder's entries on disk (an fsync of the folder).
#[cfg(target_os = "linux")]
fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// `fs::create_dir_all` with owner-only permissions (`0700`) that also puts every folder it makes
/// on disk: each new folder's entry in its parent (`sync_dir` of the parent), so a trash folder
/// made here survives a power cut. If a parent cannot be synced, the empty folder just made is
/// removed again so a later try does not skip syncing it.
#[cfg(target_os = "linux")]
fn make_dir_on_disk(dir: &Path, sync_dir: &dyn Fn(&Path) -> std::io::Result<()>) -> std::io::Result<()> {
    use std::io::ErrorKind;
    let made = match create_private_dir(dir) {
        Ok(()) => true,
        Err(e) if e.kind() == ErrorKind::AlreadyExists && dir.is_dir() => false,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) else { return Err(e) };
            make_dir_on_disk(parent, sync_dir)?;
            match create_private_dir(dir) {
                Ok(()) => true,
                Err(e) if e.kind() == ErrorKind::AlreadyExists && dir.is_dir() => false,
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    if made && let Some(parent) = dir.parent() {
        let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
        if let Err(e) = sync_dir(parent) {
            let _ = fs::remove_dir(dir);
            return Err(e);
        }
    }
    Ok(())
}

/// An absolute path as a `.trashinfo` file holds it: each name percent-encoded (RFC 2396), the
/// slashes kept.
#[cfg(target_os = "linux")]
fn trash_info_path(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::new();
    for c in path.components() {
        if let std::path::Component::Normal(part) = c {
            out.push('/');
            for &b in part.as_bytes() {
                if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
        }
    }
    out
}

/// `unix_secs` in the user's local time, as a `.trashinfo` file holds it (`YYYY-MM-DDThh:mm:ss`).
#[cfg(target_os = "linux")]
fn local_date_time(unix_secs: u64) -> Option<String> {
    let t = libc::time_t::try_from(unix_secs).ok()?;
    // SAFETY: `libc::tm` is a plain C struct for which all-zero bytes are a valid value (its one
    // pointer field may be null). `localtime_r` reads `t` and writes only into `tm`, both of which
    // live for the whole call; it keeps neither pointer, and it is the variant that uses no shared
    // static buffer, so calling it from any thread is sound.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return None;
        }
        tm
    };
    Some(format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec))
}

/// A step of a Save As (tests make each one fail in turn).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Copy,
    Verify,
    MoveOldAside,
    MoveNewIn,
    /// Checking the copy once it is in place.
    CheckInstalled,
    /// Moving the copy back out after it failed that check.
    MoveNewOut,
    /// Moving the old project back in place.
    Restore,
    Publish,
}

fn injected(step: Step, fail: &[Step]) -> std::io::Result<()> {
    if fail.contains(&step) { Err(std::io::Error::other(format!("injected failure at {step:?}"))) } else { Ok(()) }
}

/// A Save As's folders beside the target are named by the save, so the names stay short and
/// unambiguous whatever the project is called: `.rawdawg-tx-<pid>-<unix ms>-<id>` followed by
/// `.saving` (the new copy) or `.replaced` (the old project moved aside).
const TX_PREFIX: &str = ".rawdawg-tx-";
const SAVING: &str = ".saving";
const REPLACED: &str = ".replaced";

/// Saves running in this process (by id), and old projects of finished replaces not yet in the
/// trash: `leftovers` does not list them (by the process id alone they look like a crash's).
static ACTIVE: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Marks a save's folders as in use by this process until dropped.
struct ActiveTx(String);

impl ActiveTx {
    fn new(tx: String) -> Self {
        ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).insert(tx.clone());
        Self(tx)
    }
}

impl Drop for ActiveTx {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

fn is_active(tx: &str) -> bool {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).contains(tx)
}

/// One Save As's folders beside its target.
struct Tx {
    id: String,
    saving: PathBuf,
    replaced: PathBuf,
    active: ActiveTx,
}

impl Tx {
    fn new(dst: &Path) -> Self {
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        let id = format!("{}-{}-{}", std::process::id(), crate::lock::now_ms(), &uuid[..8]);
        let at = |kind: &str| dst.with_file_name(format!("{TX_PREFIX}{id}{kind}"));
        Self { saving: at(SAVING), replaced: at(REPLACED), active: ActiveTx::new(id.clone()), id }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A file's size and SHA-256, read in chunks (a sample can be gigabytes).
fn hash_file(path: &Path) -> std::io::Result<(u64, String)> {
    use sha2::Digest;
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok((size, hex(&digest)))
}

/// One file a manifest refers to, with what the loader requires of it.
enum Reference {
    /// A sample: `assets/…`, named by its content hash, of the declared length.
    Asset { rel: String, hash: String, bytes: u64 },
    /// An out-of-line plugin state (its declared length, when the reference declares one).
    State { rel: String, bytes: Option<u64> },
}

impl Reference {
    /// Its file, relative to the project folder (`/`-separated).
    fn rel(&self) -> &str {
        match self {
            Reference::Asset { rel, .. } | Reference::State { rel, .. } => rel,
        }
    }

    /// Its identity in a list of what a copy may lack.
    fn key(&self) -> (String, String) {
        match self {
            Reference::Asset { rel, hash, bytes } => (rel.clone(), format!("{hash}:{bytes}")),
            Reference::State { rel, bytes } => (rel.clone(), bytes.map(|b| b.to_string()).unwrap_or_default()),
        }
    }

    /// Whether it resolves in `dir`: `Ok`, or why not and whether no file is there at all.
    fn check(&self, dir: &Path) -> Result<(), (bool, String)> {
        match self {
            Reference::Asset { rel, hash, bytes } => {
                let path = rel.split('/').fold(dir.to_path_buf(), |p, c| p.join(c));
                match hash_file(&path) {
                    Ok((size, h)) if size == *bytes && h == *hash => Ok(()),
                    Ok(_) => Err((false, format!("{rel} is damaged (its content does not match the project)"))),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err((true, format!("{rel} is missing"))),
                    Err(e) => Err((false, format!("{rel}: {e}"))),
                }
            }
            Reference::State { rel, bytes } => crate::plugin_state::check_file_reference(dir, rel, *bytes),
        }
    }
}

/// Every file a project folder's manifest refers to (its samples and out-of-line plugin
/// states); `None` if the manifest does not read.
fn references(dir: &Path) -> Option<Vec<Reference>> {
    let bytes = fs::read(dir.join(PROJECT_FILE)).ok()?;
    let project = parse_project(&bytes).ok()?;
    let raw = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?;
    let assets = project.assets.iter().map(|a| Reference::Asset { rel: a.path.clone(), hash: a.id.to_string(), bytes: a.bytes });
    Some(assets.chain(crate::plugin_state::file_references(&raw).into_iter().map(|(rel, bytes)| Reference::State { rel, bytes })).collect())
}

/// Whether every file `dir`'s manifest refers to resolves as the loader requires (length,
/// content hash, the plugin-state size limit), except references on `missing` with no file
/// there at all. The one check a staged copy, a copy in place and the trash step rely on.
fn check_references(dir: &Path, missing: &[(String, String)]) -> Result<(), String> {
    let refs = references(dir).ok_or_else(|| format!("{} does not read as a project", dir.display()))?;
    for r in refs {
        match r.check(dir) {
            Ok(()) => {}
            Err((true, _)) if missing.contains(&r.key()) => {}
            Err((_, why)) => return Err(why),
        }
    }
    Ok(())
}

/// What a staged copy cannot resolve because the file is not there, and provably not in its
/// source either (`src`: no file at that path; it plays a stand-in). A file that is there but
/// does not resolve (damaged, of another length), or one the source has or may have (it could
/// not be read), is an error: the copy is not whole, and replacing a project with it could throw
/// away a good copy of the same file.
fn staged_missing(dir: &Path, src: Option<&Path>) -> Result<Vec<(String, String)>, String> {
    let refs = references(dir).ok_or_else(|| format!("{} does not read as a project", dir.display()))?;
    let mut missing = Vec::new();
    for r in refs {
        match r.check(dir) {
            Ok(()) => {}
            Err((true, why)) => {
                let rel = match &r {
                    Reference::Asset { rel, .. } | Reference::State { rel, .. } => rel,
                };
                if let Some(src) = src {
                    match fs::symlink_metadata(rel.split('/').fold(src.to_path_buf(), |p, c| p.join(c))) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("{rel} could not be read from the project being saved ({e})")),
                        Ok(_) => return Err(format!("{why} from the copy, though the project being saved has it")),
                    }
                }
                missing.push(r.key());
            }
            Err((false, why)) => return Err(why),
        }
    }
    Ok(missing)
}

fn sync_dir(dir: Option<&Path>) {
    #[cfg(unix)]
    if let Some(d) = dir
        && let Ok(f) = fs::File::open(d)
    {
        let _ = f.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Every file and folder of `dir` on disk.
fn sync_tree(dir: &Path) -> std::io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            sync_tree(&e.path())?;
        } else {
            sync_file(&e.path())?;
        }
    }
    sync_dir(Some(dir));
    Ok(())
}

/// One file on disk. Windows flushes only through a handle that may write, so a read-only file
/// (a copied sample can be one) has that attribute lifted on our copy for the flush, then put back.
fn sync_file(path: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        fs::File::open(path)?.sync_all()
    }
    #[cfg(windows)]
    {
        let writable = || fs::OpenOptions::new().write(true).open(path);
        match writable() {
            Ok(f) => f.sync_all(),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let mut perm = fs::metadata(path)?.permissions();
                if !perm.readonly() {
                    return Err(e);
                }
                // our own staged copy: only the read-only attribute, and only for the flush
                #[allow(clippy::permissions_set_readonly_false)]
                perm.set_readonly(false);
                fs::set_permissions(path, perm.clone())?;
                let flushed = writable().and_then(|f| f.sync_all());
                perm.set_readonly(true);
                fs::set_permissions(path, perm)?;
                flushed
            }
            Err(e) => Err(e),
        }
    }
}

/// Move `from` to the name `to` in one rename, which never overwrites anything: it takes only a
/// missing name or (where the system renames onto one: Ubuntu) an empty folder, and fails on a
/// folder with anything in it or a file. Nothing at `to` is removed or made, also when it
/// fails: an empty folder there stays the folder it was. (Windows does not rename onto a
/// folder, so a Save As there needs a name that is free: `persist::classify_save_target`.)
fn publish(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

/// Files `staging`'s manifest refers to that the copy lacks (the open project plays stand-ins
/// for them) but `from` (the project being replaced) still holds whole, as the loader requires
/// them: copied into the copy, so a replace never throws away the only good copy of a sample.
fn fill_from(staging: &Path, from: &Path) -> std::io::Result<()> {
    for r in references(staging).unwrap_or_default() {
        if matches!(r.check(staging), Err((true, _))) && r.check(from).is_ok() {
            let at = |dir: &Path| r.rel().split('/').fold(dir.to_path_buf(), |p, c| p.join(c));
            let to = at(staging);
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(at(from), &to)?;
        }
    }
    Ok(())
}

/// Write the whole project into `staging`, a folder this call makes (atomically: no one else's),
/// lock it, and check it there: it reads back, and every file it refers to is whole (see
/// `staged_missing`); then put it on disk. On failure the folder is removed (it held only what
/// this call wrote). Returns the lock and what the copy may lack (the source lacks it too).
/// `fill`: the project being replaced, whose intact files the copy may take for ones the open
/// project lacks (`fill_from`).
fn stage(src: Option<&Path>, staging: &Path, p: &Project, fail: &[Step], fill: Option<&Path>) -> Result<(ProjectLock, Vec<(String, String)>), PersistError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| PersistError::Io { path, source }
    };
    fs::create_dir(staging).map_err(io(staging))?;
    let staged = (|| {
        let lock = ProjectLock::reserve(staging).map_err(|e| match e {
            crate::lock::LockError::Held(_) => PersistError::Reserved(staging.to_path_buf()),
            e => PersistError::Replace(format!("the new project could not be locked ({e}); nothing was saved")),
        })?;
        crate::persist::write_copy(src, staging, p)?;
        if let Some(from) = fill {
            fill_from(staging, from).map_err(io(staging))?;
        }
        injected(Step::Copy, fail).map_err(io(staging))?;
        // it reads back, every file it refers to is whole, and it is on disk before anything
        // relies on it
        load_project_dir(staging)?;
        let missing = staged_missing(staging, src).map_err(|why| {
            PersistError::Replace(format!("a file of this project is damaged or cannot be read ({why}); nothing was saved. Relink or remove it, then save again"))
        })?;
        injected(Step::Verify, fail).map_err(io(staging))?;
        sync_tree(staging).map_err(io(staging))?;
        Ok((lock, missing))
    })();
    if staged.is_err() {
        let _ = fs::remove_dir_all(staging);
    }
    staged
}

/// A new project at `dst` (missing, or an empty folder): written and checked in a private staging
/// folder beside it and published there in one rename, so nothing at `dst` is ever overwritten
/// or removed, also when the write fails or something arrived there meanwhile. The new project's
/// lock is taken before its manifest exists and handed to the caller.
pub(crate) fn save_as_new(src: Option<&Path>, dst: &Path, p: &Project, fail: &[Step]) -> Result<ProjectLock, PersistError> {
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|source| PersistError::Io { path: parent.to_path_buf(), source })?;
    }
    let tx = Tx::new(dst);
    let (mut lock, _) = stage(src, &tx.saving, p, fail, None)?;
    match injected(Step::Publish, fail).and_then(|()| publish(&tx.saving, dst)) {
        Ok(()) => {
            lock.moved_to(dst);
            sync_dir(dst.parent());
            Ok(lock)
        }
        Err(e) => {
            drop(lock);
            let _ = fs::remove_dir_all(&tx.saving);
            // (something arrived there meanwhile, or the move itself failed: what is there stays)
            let taken = crate::persist::classify_save_target(dst) != crate::persist::SaveTarget::Free;
            Err(if taken { PersistError::Collision(dst.to_path_buf()) } else { PersistError::Io { path: dst.to_path_buf(), source: e } })
        }
    }
}

/// Whether the folder at `dst` is a whole project: it reads, and every file it refers to
/// resolves as the loader requires, except ones the copy was written without (`missing`).
fn check_installed(dst: &Path, missing: &[(String, String)]) -> Result<(), String> {
    load_project_dir(dst).map_err(|e| e.to_string())?;
    check_references(dst, missing)
}

/// The file in the copy a replace installs that proves, until the old project is in the trash,
/// that a folder at the target is that copy (a later save keeps unknown files in `recovery/`):
/// `recovery/replaced-by-<save id>`, holding a random token.
fn install_mark(project: &Path, tx: &str) -> PathBuf {
    project.join(crate::persist::RECOVERY_DIR).join(format!("replaced-by-{tx}"))
}

/// The project a replace moved aside, waiting for the trash.
pub struct OldProject {
    path: PathBuf,
    /// Where the copy that replaced it is, what that copy may lack, and its mark.
    target: PathBuf,
    missing: Vec<(String, String)>,
    tx: String,
    token: String,
    /// Keeps `leftovers` from listing it meanwhile.
    _active: ActiveTx,
}

impl OldProject {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// To the OS trash, once the folder in its place is still the copy this replace installed
    /// (its mark, with this replace's token) and still a whole project (checked again: the trash
    /// step runs after the save). Otherwise, or if the trash refuses, it is kept where it is and
    /// says why (`Disposal::Kept`); a trash that moved it but could not confirm the move on disk
    /// says where it is now (`Disposal::Unconfirmed`). The mark is removed once the trash was
    /// tried (kept before that, the old project leaves the mark where it is).
    pub fn trash(self, trash: &dyn Trash) -> Disposal {
        self.trash_hooked(trash, &|| {})
    }

    /// `trash` with a test hook run between the first identity check and the integrity check.
    /// The identity is checked on both sides of the integrity check, so both are of one copy:
    /// the save holds the new project's lock meanwhile (`save`), and anything else that swaps
    /// the folder between the checks is caught by the second one.
    ///
    /// Before it goes, it is renamed beside the project to a name the user can find in the trash,
    /// `<name> (replaced).rawdawg` (on a name that is free): that name is returned. Kept, it is
    /// where the disposal says (under that visible name once renamed).
    pub(crate) fn trash_hooked(self, trash: &dyn Trash, between: &dyn Fn()) -> Disposal {
        let mark = install_mark(&self.target, &self.tx);
        let ours = || fs::read(&mark).ok().as_deref() == Some(self.token.as_bytes());
        let not_ours = || Disposal::Kept {
            path: self.path.clone(),
            why: format!("{} is no longer the project this Save As put there, so the project it replaced is kept", self.target.display()),
        };
        if !ours() {
            return not_ours();
        }
        between();
        if let Err(why) = check_installed(&self.target, &self.missing) {
            return Disposal::Kept {
                path: self.path.clone(),
                why: format!("{} does not check out as a whole project ({why}), so the project it replaced is kept", self.target.display()),
            };
        }
        if !ours() {
            return not_ours();
        }
        let path = visible_beside(&self.path, &self.target).unwrap_or_else(|| self.path.clone());
        // (a trash implementation that panics must not lose where the project is)
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| trash.trash(&path))).unwrap_or_else(|_| Err("moving it to the trash failed unexpectedly".into()));
        let _ = fs::remove_file(mark);
        match done {
            Ok(()) => Disposal::Trashed { name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() },
            Err(TrashFailure { why, moved_to: None }) => Disposal::Kept { path, why },
            Err(TrashFailure { why, moved_to: Some(at) }) => Disposal::Unconfirmed { path: at, why },
        }
    }
}

/// Rename the folder a replace moved aside to `<target's name> (replaced).rawdawg` beside it (or
/// `… (replaced 2)…`, on a name that is free), so it can be found in the trash or where it is
/// kept. Where it went, or `None` if it could not be renamed (it stays as it is).
fn visible_beside(old: &Path, target: &Path) -> Option<PathBuf> {
    let name = target.file_name()?.to_str()?;
    let stem = name.strip_suffix(".rawdawg").unwrap_or(name);
    for n in 1..100 {
        let to = old.with_file_name(if n == 1 { format!("{stem} (replaced).rawdawg") } else { format!("{stem} (replaced {n}).rawdawg") });
        match fs::symlink_metadata(&to) {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return fs::rename(old, &to).ok().map(|()| to),
            Err(_) => return None,
        }
    }
    None
}

/// A replace that went through: the new project's lock (held from before it moved into place),
/// and the old project for the trash.
pub struct Replaced {
    pub lock: ProjectLock,
    pub old: OldProject,
}

/// Replace the project at `check.target` with `p` (open from `src`). On any error the old project
/// is in its place again, except `PersistError::BothKept` (it could not be moved back: the error
/// says where each project is); `PersistError::ReplaceTargetChanged` means the project changed
/// (or its lock was taken) after the question: ask again.
pub fn replace_with(src: Option<&Path>, check: ReplaceCheck, p: &Project) -> Result<Replaced, PersistError> {
    replace_with_hooks(src, check, p, &[], &|| {})
}

#[cfg(test)]
pub(crate) fn replace_with_failing(src: Option<&Path>, check: ReplaceCheck, p: &Project, fail: &[Step]) -> Result<Replaced, PersistError> {
    replace_with_hooks(src, check, p, fail, &|| {})
}

/// `replace_with` with test hooks: a step that fails, and something run once the copy is staged
/// and checked, before the target is checked again.
pub(crate) fn replace_with_hooks(src: Option<&Path>, mut check: ReplaceCheck, p: &Project, fail: &[Step], before_swap: &dyn Fn()) -> Result<Replaced, PersistError> {
    let dst = check.target.clone();
    let tx = Tx::new(&dst);
    // 1. the whole new project beside the old one, locked, checked and on disk
    let (mut new_lock, missing) = stage(src, &tx.saving, p, fail, Some(&dst))?;
    let give_up = |new_lock: ProjectLock| {
        drop(new_lock);
        let _ = fs::remove_dir_all(&tx.saving);
    };
    // the mark that will tell, at the trash step, that the folder in place is this copy
    let token = uuid::Uuid::new_v4().simple().to_string();
    let mark = install_mark(&tx.saving, &tx.id);
    if let Err(e) = fs::File::create(&mark).and_then(|mut f| std::io::Write::write_all(&mut f, token.as_bytes()).and_then(|()| f.sync_all())) {
        give_up(new_lock);
        return Err(PersistError::Io { path: mark, source: e });
    }
    before_swap();
    // 2. the project the user agreed to replace, still as it was and still ours
    if !check.still_current() {
        give_up(new_lock);
        return Err(PersistError::ReplaceTargetChanged(dst));
    }
    // 3. the old project aside (same parent folder: a rename, never a copy), its lock with it
    if let Err(e) = injected(Step::MoveOldAside, fail).and_then(|()| fs::rename(&dst, &tx.replaced)) {
        give_up(new_lock);
        return Err(PersistError::Io { path: dst, source: e });
    }
    check.lock.moved_to(&tx.replaced);
    // from here a failure puts the old project back, or keeps both and says where
    let put_back = |check: &mut ReplaceCheck, new_lock: ProjectLock, why: PersistError| -> PersistError {
        match injected(Step::Restore, fail).and_then(|()| fs::rename(&tx.replaced, &dst)) {
            Ok(()) => {
                check.lock.moved_to(&dst);
                give_up(new_lock);
                why
            }
            Err(back) => PersistError::BothKept(format!(
                "{why}; the old project could not be moved back ({back}). Both projects are kept: the old one in {}, the new one in {}. Nothing was deleted",
                tx.replaced.display(),
                tx.saving.display()
            )),
        }
    };
    // what was moved is what the user agreed to replace: a write since the check puts it back
    if fingerprint(&tx.replaced) != check.fingerprint || ProjectLock::read(&tx.replaced).as_ref() != Some(&check.lock.info) {
        return Err(put_back(&mut check, new_lock, PersistError::ReplaceTargetChanged(dst.clone())));
    }
    // 4. the new one in its place (already locked by us)
    if let Err(e) = injected(Step::MoveNewIn, fail).and_then(|()| fs::rename(&tx.saving, &dst)) {
        return Err(put_back(&mut check, new_lock, PersistError::Io { path: dst.clone(), source: e }));
    }
    new_lock.moved_to(&dst);
    sync_dir(dst.parent());
    // 5. still a whole project in its place: otherwise it goes back out and the old one back in
    if let Err(why) = injected(Step::CheckInstalled, fail).map_err(|e| e.to_string()).and_then(|()| check_installed(&dst, &missing)) {
        let why = PersistError::Replace(format!("the new project did not check out in place ({why}); nothing was replaced"));
        if let Err(e) = injected(Step::MoveNewOut, fail).and_then(|()| fs::rename(&dst, &tx.saving)) {
            return Err(PersistError::BothKept(format!(
                "{why}; it could not be moved back out ({e}). Both projects are kept: the new one in {}, the old one in {}. Nothing was deleted",
                dst.display(),
                tx.replaced.display()
            )));
        }
        new_lock.moved_to(&tx.saving);
        return Err(put_back(&mut check, new_lock, why));
    }
    // the old project's lock goes with it (released in the folder moved aside)
    drop(check);
    Ok(Replaced { lock: new_lock, old: OldProject { path: tx.replaced, target: dst, missing, tx: tx.id, token, _active: tx.active } })
}

/// What became of the project a replace moved aside.
#[derive(Debug, PartialEq, Eq)]
pub enum Disposal {
    /// In the OS trash, under this name.
    Trashed { name: String },
    /// Kept where it is (the copy in place did not check out, or the trash refused), and why.
    Kept { path: PathBuf, why: String },
    /// Moved into the trash folder, at `path`, but the move could not be confirmed on disk
    /// (why): where it is said, as for a kept project, so the user can check it.
    Unconfirmed { path: PathBuf, why: String },
}

/// What a Save As did: the new project's lock, and what became of the project it replaced.
pub struct Saved {
    pub lock: ProjectLock,
    pub old: Option<Disposal>,
}

/// A whole Save As as one operation: into `dst` (a new folder), or the replace `replacing` asked
/// about, staged, checked, swapped and checked in place, and then the replaced project to the
/// trash (`OldProject::trash`), all before it returns. The new project's lock is held throughout
/// (taken before its manifest existed) and handed over at the end, so nothing opens or replaces
/// the copy while its old project is decided about. A refused trash keeps the old project where
/// it is and says so (`Disposal::Kept`), a move into the trash not confirmed on disk says where it
/// is now (`Disposal::Unconfirmed`); the save itself still went through.
pub fn save(src: Option<&Path>, dst: &Path, p: &Project, replacing: Option<ReplaceCheck>, trash: &dyn Trash) -> Result<Saved, PersistError> {
    match replacing {
        None => crate::persist::save_as_locked(src, dst, p).map(|lock| Saved { lock, old: None }),
        Some(check) => {
            let Replaced { lock, old } = replace_with(src, check, p)?;
            let path = old.path().to_path_buf();
            // (a trash implementation that panics must not lose the outcome: the save went through)
            let disposal = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| old.trash(trash))) {
                Ok(disposal) => disposal,
                Err(_) => {
                    let at = if path.exists() { path.clone() } else { path.parent().map_or_else(|| path.clone(), Path::to_path_buf) };
                    Disposal::Kept { path: at, why: "moving it to the trash failed unexpectedly".into() }
                }
            };
            Ok(Saved { lock, old: Some(disposal) })
        }
    }
}

/// Whether `path` is a folder a replace moved aside.
pub fn is_replaced_folder(path: &Path) -> bool {
    helper(path).is_some_and(|(kind, _, _)| kind == REPLACED)
}

/// A Save As's folder: its kind, its save's id and the process that made it.
fn helper(path: &Path) -> Option<(&'static str, String, LockInfo)> {
    let rest = path.file_name()?.to_str()?.strip_prefix(TX_PREFIX)?;
    let (kind, tx) = [SAVING, REPLACED].into_iter().find_map(|k| rest.strip_suffix(k).map(|tx| (k, tx)))?;
    let mut parts = tx.splitn(3, '-');
    let pid = parts.next()?.parse().ok()?;
    let ms = parts.next()?.parse().ok()?;
    parts.next().filter(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))?;
    Some((kind, tx.to_owned(), LockInfo { pid, host: crate::lock::hostname(), acquired_unix_ms: ms }))
}

/// What a folder an interrupted Save As left holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftoverKind {
    /// A new copy that was never put in place.
    NewCopy,
    /// A project moved aside to be replaced, and never put in the trash.
    MovedAside,
}

/// A folder an interrupted Save As left beside a project (a crash, a power cut, a failure that
/// could not be undone). rawDAWg never moves or deletes it on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    pub kind: LeftoverKind,
    /// The project's name in it, if its manifest reads.
    pub name: Option<String>,
}

/// The folders interrupted Save As runs left in `folder`: not ones a save of this process, or of
/// another rawDAWg still running, is using.
pub fn leftovers(folder: &Path) -> Vec<Leftover> {
    let mut found: Vec<Leftover> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let (kind, tx, made_by) = helper(&path)?;
            // in use: by a save of this process, or by a rawDAWg still running (on this machine or
            // another sharing the drive): the folder's own lock record names it when there is one
            let owner = ProjectLock::read(&path).unwrap_or(made_by);
            if !path.is_dir() || is_active(&tx) || (owner.pid != std::process::id() || owner.host != crate::lock::hostname()) && crate::lock::is_live(&owner) {
                return None;
            }
            let name = fs::read(path.join(PROJECT_FILE)).ok().and_then(|b| parse_project(&b).ok()).map(|p| p.name);
            Some(Leftover { path, kind: if kind == SAVING { LeftoverKind::NewCopy } else { LeftoverKind::MovedAside }, name })
        })
        .collect();
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

/// Turn a leftover into an ordinary project folder beside it, named after its project (or what
/// it is) and "(left by Save As)", on a name that is free. Only when the user asks.
pub fn keep_visible(l: &Leftover) -> Result<PathBuf, String> {
    let fallback = match l.kind {
        LeftoverKind::NewCopy => "Unfinished Save As copy",
        LeftoverKind::MovedAside => "Project moved aside by Save As",
    };
    let stem = l.name.as_deref().filter(|n| plain_name(n)).unwrap_or(fallback);
    for n in 1..1000 {
        let name = if n == 1 { format!("{stem} (left by Save As).rawdawg") } else { format!("{stem} (left by Save As {n}).rawdawg") };
        let to = l.path.with_file_name(name);
        match fs::symlink_metadata(&to) {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", to.display())),
        }
        return fs::rename(&l.path, &to).map(|()| to).map_err(|e| format!("{} could not be renamed: {e}", l.path.display()));
    }
    Err(format!("no free name for {} beside it", l.path.display()))
}

/// Whether a project name can be a folder name as it is on both systems (else a plain label is used).
fn plain_name(name: &str) -> bool {
    let t = name.trim();
    !t.is_empty() && t == name && name.len() <= 100 && !name.ends_with('.') && !name.starts_with('.') && !name.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::save_project_dir;
    use std::sync::Mutex;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rawdawg-replace-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn project(name: &str) -> Project {
        Project::new_default(name, serde_json::json!({}))
    }

    /// A trash folder of the test's own, or one that refuses.
    struct TestTrash {
        bin: PathBuf,
        refuse: bool,
        got: Mutex<Vec<PathBuf>>,
    }

    impl Trash for TestTrash {
        fn trash(&self, path: &Path) -> Result<(), TrashFailure> {
            if self.refuse {
                return Err("no trash here".into());
            }
            fs::create_dir_all(&self.bin).unwrap();
            let to = self.bin.join(path.file_name().unwrap());
            fs::rename(path, &to).map_err(|e| e.to_string())?;
            self.got.lock().unwrap().push(to);
            Ok(())
        }
    }

    fn bin(root: &Path) -> TestTrash {
        TestTrash { bin: root.join("bin"), refuse: false, got: Mutex::new(vec![]) }
    }

    /// A trash step's name in the trash, or where the project was kept and why.
    fn outcome(d: Disposal) -> Result<String, (PathBuf, String)> {
        match d {
            Disposal::Trashed { name } => Ok(name),
            Disposal::Kept { path, why } => Err((path, why)),
            Disposal::Unconfirmed { path, why } => panic!("not confirmed on disk: {} ({why})", path.display()),
        }
    }

    fn manifest(dir: &Path) -> Vec<u8> {
        fs::read(dir.join(PROJECT_FILE)).unwrap()
    }

    fn names(root: &Path) -> Vec<String> {
        let mut n: Vec<String> = fs::read_dir(root).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != "bin").collect();
        n.sort();
        n
    }

    /// The fixture's sample and where its project keeps it.
    const SAMPLE: &[u8] = b"RIFF and some samples";

    fn sample_rel() -> String {
        format!("assets/sha256/{}.wav", hex(&sha256(SAMPLE)))
    }

    fn with_sample(root: &Path, name: &str) -> (PathBuf, Project) {
        let dir = root.join(format!("{name}.rawdawg"));
        let mut p = project(name);
        save_project_dir(&dir, &p).unwrap();
        let source = root.join(format!("{name}.wav"));
        fs::write(&source, SAMPLE).unwrap();
        p.assets.push(crate::assets::import_asset(&dir, &source).unwrap());
        fs::remove_file(&source).unwrap();
        save_project_dir(&dir, &p).unwrap();
        (dir, p)
    }

    /// A folder an interrupted Save As of a process that has ended left beside `root/Song.rawdawg`.
    fn left(root: &Path, kind: &str, name: &str) -> PathBuf {
        let dir = root.join(format!("{TX_PREFIX}999999999-1000-0123abcd{kind}"));
        save_project_dir(&dir, &project(name)).unwrap();
        dir
    }

    #[test]
    fn only_a_readable_project_that_is_not_the_open_one_or_nested_or_locked_is_replaced() {
        let root = tmp("refusals");
        // nothing there, or something that is not a project
        assert!(matches!(check_replace(None, &root.join("none.rawdawg")), Err(ReplaceRefusal::NotAProject(_))));
        let docs = root.join("Docs.rawdawg");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("letter.txt"), "keep me").unwrap();
        assert!(matches!(check_replace(None, &docs), Err(ReplaceRefusal::NotAProject(_))));
        // a broken project.json
        let broken = root.join("Broken.rawdawg");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join(PROJECT_FILE), "{ not json").unwrap();
        assert!(matches!(check_replace(None, &broken), Err(ReplaceRefusal::Unreadable(..))));
        // the open project itself, and nesting either way
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Song")).unwrap();
        assert!(matches!(check_replace(Some(&song), &song), Err(ReplaceRefusal::IsOpenProject)));
        let inner = song.join("Inner.rawdawg");
        save_project_dir(&inner, &project("Inner")).unwrap();
        assert!(matches!(check_replace(Some(&inner), &song), Err(ReplaceRefusal::Nested)));
        assert!(matches!(check_replace(Some(&song), &inner), Err(ReplaceRefusal::Nested)));
        // open in another live process
        let other = root.join("Other.rawdawg");
        save_project_dir(&other, &project("Other")).unwrap();
        let mut child = std::process::Command::new(if cfg!(windows) { "ping" } else { "sleep" })
            .args(if cfg!(windows) { vec!["-n", "60", "127.0.0.1"] } else { vec!["60"] })
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let info = LockInfo { pid: child.id(), host: crate::lock::hostname(), acquired_unix_ms: crate::lock::now_ms() };
        fs::create_dir_all(other.join("recovery")).unwrap();
        fs::write(other.join(crate::lock::LOCK_FILE), serde_json::to_vec(&info).unwrap()).unwrap();
        let held = check_replace(None, &other);
        let _ = child.kill();
        let _ = child.wait();
        assert!(matches!(held, Err(ReplaceRefusal::OpenElsewhere(_))), "{:?}", held.err());
        // a plain project: what the question shows, and its lock is held meanwhile
        let check = check_replace(None, &song).unwrap();
        assert_eq!(check.name, "Song");
        assert_eq!((check.samples, check.unsaved_autosaves), (0, 0));
        assert!(check.saved_unix_ms.is_some());
        assert!(crate::lock::ProjectLock::read(&song).is_some(), "held while the question is open");
        drop(check);
        assert!(crate::lock::ProjectLock::read(&song).is_none(), "released when given up");
    }

    #[test]
    fn the_question_counts_unsaved_autosaves_and_notices_changes() {
        let root = tmp("fingerprint");
        let song = root.join("Song.rawdawg");
        let mut p = project("Song");
        save_project_dir(&song, &p).unwrap();
        p.name = "Song edited".into();
        p.revision = 5;
        crate::persist::autosave(&song, &p).unwrap();
        let check = check_replace(None, &song).unwrap();
        assert_eq!(check.unsaved_autosaves, 1);
        assert!(check.still_current());
        // another autosave arrives while the question is open
        p.revision = 6;
        crate::persist::autosave(&song, &p).unwrap();
        assert!(!check.still_current(), "a change on disk asks again");
    }

    #[test]
    fn an_edit_that_keeps_the_manifests_size_and_time_still_stops_the_replace() {
        let root = tmp("same-size");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Song A")).unwrap();
        let check = check_replace(None, &song).unwrap();
        assert_eq!(check.name, "Song A");
        // "Song A" becomes "Song B": same length, and the old modification time put back
        let path = song.join(PROJECT_FILE);
        let when = fs::metadata(&path).unwrap().modified().unwrap();
        let before = fs::read(&path).unwrap();
        let after = String::from_utf8(before.clone()).unwrap().replace("\"Song A\"", "\"Song B\"");
        assert_eq!(after.len(), before.len());
        fs::write(&path, &after).unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_modified(when).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), before.len() as u64);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), when);
        assert!(!check.still_current());
        assert!(matches!(replace_with(None, check, &project("New")), Err(PersistError::ReplaceTargetChanged(_))));
        assert_eq!(load_project_dir(&song).unwrap().name, "Song B", "the version nobody confirmed stays");
    }

    #[test]
    fn staged_files_reach_the_disk_also_when_one_is_read_only() {
        let root = tmp("sync-readonly");
        let dir = root.join("staged");
        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("project.json"), "{}").unwrap();
        let sample = dir.join("assets/sample.wav");
        fs::write(&sample, "RIFF").unwrap();
        let mut perm = fs::metadata(&sample).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&sample, perm).unwrap();
        sync_tree(&dir).unwrap();
        assert!(fs::metadata(&sample).unwrap().permissions().readonly(), "still read-only afterwards");
        assert_eq!(fs::read(&sample).unwrap(), b"RIFF");
        let mut perm = fs::metadata(&sample).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        fs::set_permissions(&sample, perm).unwrap();
    }

    #[test]
    fn a_file_the_copy_lacks_is_excused_only_when_the_source_has_none_either() {
        let root = tmp("source-evidence");
        let (src, _) = with_sample(&root, "Source");
        let staged = root.join("Staged.rawdawg");
        fs::create_dir_all(&staged).unwrap();
        fs::copy(src.join(PROJECT_FILE), staged.join(PROJECT_FILE)).unwrap();
        // the copy lacks the sample, the source has it: not a stand-in, the copy is not whole
        let r = staged_missing(&staged, Some(&src));
        assert!(r.as_ref().is_err_and(|e| e.contains("has it")), "{r:?}");
        // the source lacks it too: excused, and listed
        fs::remove_file(src.join(sample_rel())).unwrap();
        assert_eq!(staged_missing(&staged, Some(&src)).unwrap().len(), 1);
        // something unreadable in its place in the source is no proof of absence
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = src.join(sample_rel()).parent().unwrap().to_path_buf();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
            let denied = fs::symlink_metadata(src.join(sample_rel())).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
            let r = staged_missing(&staged, Some(&src));
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            // (as root nothing is denied: nothing to check there)
            if denied {
                assert!(r.as_ref().is_err_and(|e| e.contains("could not be read")), "{r:?}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_source_sample_that_cannot_be_read_fails_the_replace_instead_of_dropping_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp("unreadable-source");
        let (song, _) = with_sample(&root, "Song");
        let (src, p) = with_sample(&root, "Source");
        let dir = src.join(sample_rel()).parent().unwrap().to_path_buf();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::metadata(src.join(sample_rel())).is_ok() {
            // running as root: permissions deny nothing
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let before = names(&root);
        let check = check_replace(Some(&src), &song).unwrap();
        let r = replace_with(Some(&src), check, &p);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err(), "the copy would lack a sample the source has");
        assert_eq!(fs::read(song.join(sample_rel())).unwrap(), SAMPLE, "the project there keeps its sample");
        assert_eq!(names(&root), before, "nothing moved or left behind");
        // a plain Save As fails the same way (rather than writing a project without it)
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        let r = crate::persist::save_as_locked(Some(&src), &root.join("Copy.rawdawg"), &p);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err() && !root.join("Copy.rawdawg").exists());
    }

    #[test]
    fn replacing_swaps_the_folders_hands_the_lock_over_and_trashes_the_old_one() {
        let root = tmp("swap");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old song")).unwrap();
        fs::write(song.join("notes.txt"), "the old project's").unwrap();
        let src = root.join("Current.rawdawg");
        let current = project("Current");
        save_project_dir(&src, &current).unwrap();
        let check = check_replace(Some(&src), &song).unwrap();
        let Replaced { lock, old } = replace_with(Some(&src), check, &current).unwrap();
        assert_eq!(load_project_dir(&song).unwrap().name, "Current", "the new project is in place");
        assert!(!song.join("notes.txt").exists());
        let old_path = old.path().to_path_buf();
        assert!(is_replaced_folder(&old_path) && old_path.parent() == song.parent());
        assert_eq!(fs::read_to_string(old_path.join("notes.txt")).unwrap(), "the old project's", "kept until trashed");
        // the new project arrived locked by us, and the lock we hold is that one
        assert_eq!(ProjectLock::read(&song).as_ref(), Some(&lock.info), "locked from before it moved in");
        assert!(ProjectLock::read(&old_path).is_none(), "the old project's lock was let go");
        assert!(leftovers(&root).is_empty(), "waiting for the trash, not left over");
        drop(lock);
        assert!(ProjectLock::read(&song).is_none(), "released with it");
        assert!(src.join(PROJECT_FILE).is_file(), "the source is untouched");
        let trash = bin(&root);
        // it goes to the trash under a name the user can find there
        assert_eq!(outcome(old.trash(&trash)).unwrap(), "Song (replaced).rawdawg");
        assert!(!old_path.exists());
        let binned = trash.got.lock().unwrap()[0].clone();
        assert_eq!(binned.file_name().unwrap(), "Song (replaced).rawdawg");
        assert_eq!(fs::read_to_string(binned.join("notes.txt")).unwrap(), "the old project's");
        assert_eq!(names(&root), vec!["Current.rawdawg", "Song.rawdawg"]);
        // a refusing trash keeps the folder, under that visible name beside it, and says where
        let again = check_replace(Some(&src), &song).unwrap();
        let old2 = replace_with(Some(&src), again, &current).unwrap().old;
        let refusing = TestTrash { bin: root.join("bin2"), refuse: true, got: Mutex::new(vec![]) };
        let (kept, why) = outcome(old2.trash(&refusing)).unwrap_err();
        assert!(why.contains("no trash here"), "{why}");
        assert_eq!(kept, root.join("Song (replaced).rawdawg"));
        assert!(kept.join(PROJECT_FILE).is_file(), "never deleted outright");
    }

    #[test]
    fn a_change_or_a_taken_lock_after_the_question_stops_the_replace_at_the_swap() {
        let root = tmp("commit-point");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old song")).unwrap();
        // the project is saved again (by another program) after the user agreed
        let check = check_replace(None, &song).unwrap();
        let mut edited = project("Old song, edited elsewhere");
        edited.revision = 3;
        std::thread::sleep(std::time::Duration::from_millis(20));
        save_project_dir(&song, &edited).unwrap();
        let after = manifest(&song);
        assert!(matches!(replace_with(None, check, &project("New")), Err(PersistError::ReplaceTargetChanged(_))));
        assert_eq!(manifest(&song), after, "the edited project stays");
        // another rawDAWg takes the lock over while the question is open
        let check = check_replace(None, &song).unwrap();
        let mut child = std::process::Command::new(if cfg!(windows) { "ping" } else { "sleep" })
            .args(if cfg!(windows) { vec!["-n", "60", "127.0.0.1"] } else { vec!["60"] })
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let theirs = LockInfo { pid: child.id(), host: crate::lock::hostname(), acquired_unix_ms: crate::lock::now_ms() };
        fs::write(song.join(crate::lock::LOCK_FILE), serde_json::to_vec(&theirs).unwrap()).unwrap();
        let r = replace_with(None, check, &project("New"));
        let _ = child.kill();
        let _ = child.wait();
        assert!(matches!(r, Err(PersistError::ReplaceTargetChanged(_))), "{:?}", r.err());
        assert_eq!(manifest(&song), after);
        assert_eq!(ProjectLock::read(&song), Some(theirs), "their lock is left as it is");
        assert_eq!(names(&root), vec!["Song.rawdawg"], "nothing left beside it");
    }

    #[test]
    fn a_save_just_before_the_swap_stops_the_replace() {
        let root = tmp("late-save");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let check = check_replace(None, &song).unwrap();
        let mut late = project("Saved late");
        late.revision = 7;
        let r = replace_with_hooks(None, check, &project("New"), &[], &|| save_project_dir(&song, &late).unwrap());
        assert!(matches!(r, Err(PersistError::ReplaceTargetChanged(_))), "{:?}", r.err());
        assert_eq!(load_project_dir(&song).unwrap().name, "Saved late", "the late revision stays in place");
        assert_eq!(names(&root), vec!["Song.rawdawg"]);
        assert!(ProjectLock::read(&song).is_none(), "our lock let go");
    }

    #[test]
    fn a_failure_at_any_step_leaves_the_old_project_as_it_was() {
        for step in [Step::Copy, Step::Verify, Step::MoveOldAside, Step::MoveNewIn, Step::CheckInstalled] {
            let root = tmp(&format!("fail-{step:?}"));
            let song = root.join("Song.rawdawg");
            save_project_dir(&song, &project("Old song")).unwrap();
            fs::write(song.join("notes.txt"), "keep").unwrap();
            let before = manifest(&song);
            let check = check_replace(None, &song).unwrap();
            let r = replace_with_failing(None, check, &project("New"), &[step]);
            assert!(r.is_err() && !matches!(r, Err(PersistError::BothKept(_))), "{step:?} reports the failure");
            assert_eq!(manifest(&song), before, "{step:?}: the old project.json is byte for byte the same");
            assert_eq!(fs::read_to_string(song.join("notes.txt")).unwrap(), "keep", "{step:?}");
            assert!(ProjectLock::read(&song).is_none(), "{step:?}: its lock let go");
            assert_eq!(names(&root), vec!["Song.rawdawg"], "{step:?}: nothing left beside it");
        }
    }

    #[test]
    fn when_the_old_project_cannot_go_back_both_are_kept_and_said_where() {
        let fresh = |name: &str| {
            let root = tmp(name);
            let song = root.join("Song.rawdawg");
            save_project_dir(&song, &project("Old")).unwrap();
            let check = check_replace(None, &song).unwrap();
            (root, song, check)
        };
        // the copy cannot move in, and the old one cannot move back
        let (root, song, check) = fresh("both-kept-in");
        let r = replace_with_failing(None, check, &project("New"), &[Step::MoveNewIn, Step::Restore]);
        let Err(PersistError::BothKept(m)) = r else { panic!("{:?}", r.err()) };
        let found = leftovers(&root);
        assert_eq!(found.len(), 2, "{found:?}");
        for l in &found {
            assert!(m.contains(&l.path.display().to_string()), "the message says where: {m}");
        }
        assert!(!song.exists(), "nothing put at its name");
        let names_of = |kind| found.iter().find(|l| l.kind == kind).and_then(|l| l.name.clone());
        assert_eq!((names_of(LeftoverKind::MovedAside), names_of(LeftoverKind::NewCopy)), (Some("Old".into()), Some("New".into())));
        // the copy in place fails its check and cannot be moved back out either: both kept
        let (root, song, check) = fresh("both-kept-out");
        let r = replace_with_failing(None, check, &project("New"), &[Step::CheckInstalled, Step::MoveNewOut]);
        let Err(PersistError::BothKept(m)) = r else { panic!("{:?}", r.err()) };
        assert_eq!(load_project_dir(&song).unwrap().name, "New");
        let found = leftovers(&root);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].kind, found[0].name.as_deref()), (LeftoverKind::MovedAside, Some("Old")));
        assert!(m.contains(&found[0].path.display().to_string()), "{m}");
        // ... or moved out, with the old one not going back
        let (root, song, check) = fresh("both-kept-back");
        let r = replace_with_failing(None, check, &project("New"), &[Step::CheckInstalled, Step::Restore]);
        assert!(matches!(r, Err(PersistError::BothKept(_))), "{:?}", r.err());
        assert!(!song.exists());
        assert_eq!(leftovers(&root).len(), 2);
    }

    #[test]
    fn a_damaged_file_in_the_new_copy_never_replaces_a_good_one() {
        // the project being saved has a damaged copy of a sample the project it replaces holds intact
        let root = tmp("damaged-copy");
        let (song, _) = with_sample(&root, "Song");
        let (src, p) = with_sample(&root, "Source");
        let damaged = b"RIFF and some sampleX";
        fs::write(src.join(sample_rel()), damaged).unwrap();
        let before = names(&root);
        let check = check_replace(Some(&src), &song).unwrap();
        let r = replace_with(Some(&src), check, &p);
        assert!(matches!(&r, Err(PersistError::Replace(m)) if m.contains("damaged")), "{:?}", r.err());
        assert_eq!(fs::read(song.join(sample_rel())).unwrap(), SAMPLE, "the intact sample stays where it was");
        assert_eq!(load_project_dir(&song).unwrap().name, "Song");
        assert_eq!(names(&root), before, "nothing left behind");
        // a plain Save As is checked the same way before anything is published
        let r = crate::persist::save_as_locked(Some(&src), &root.join("Copy.rawdawg"), &p);
        assert!(matches!(&r, Err(PersistError::Replace(m)) if m.contains("damaged")), "{:?}", r.as_ref().err());
        assert_eq!(names(&root), before);
    }

    #[test]
    fn the_trash_step_checks_the_copy_in_place_as_the_loader_does() {
        use rawdawg_types::b64;
        let root = tmp("declared-length");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let blob: Vec<u8> = (0..64 * 1024).map(|i| (i as u8).wrapping_mul(13)).collect();
        let mut new = project("New");
        let mut inst = crate::model::Instance::external(crate::model::PluginFormat::Vst3, "ABCD", "Big Synth", "Vendor", "1.0", None);
        inst.state = serde_json::json!({ "format": "vst3", "plugin_id": "ABCD", "vst3_component_b64": b64::encode(&blob) });
        new.channels[0].instrument = inst;
        let check = check_replace(None, &song).unwrap();
        let Replaced { lock: _lock, old } = replace_with(None, check, &new).unwrap();
        let old_path = old.path().to_path_buf();
        // the manifest in place now declares one byte more than its (intact) state file holds
        let manifest = fs::read(song.join(PROJECT_FILE)).unwrap();
        let mut v: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
        let state = &mut v["channels"][0]["instrument"]["state"]["vst3_component_b64"];
        assert_eq!(state["bytes"].as_u64(), Some(blob.len() as u64), "{state}");
        state["bytes"] = (blob.len() as u64 + 1).into();
        fs::write(song.join(PROJECT_FILE), serde_json::to_vec_pretty(&v).unwrap()).unwrap();
        let t = bin(&root);
        let r = outcome(old.trash(&t));
        assert!(r.as_ref().is_err_and(|m| m.1.contains("kept")), "{r:?}");
        assert!(old_path.is_dir() && t.got.lock().unwrap().is_empty(), "the old project is kept");
    }

    #[test]
    fn any_valid_project_name_round_trips_through_save_as_replace_and_the_trash() {
        let root = tmp("names");
        let current = project("Current");
        let long = format!("{}.rawdawg", "x".repeat(247));
        assert_eq!(long.len(), 255, "the longest name a folder can have");
        for name in [long.as_str(), "Take.saving-mix.rawdawg", "Mix.replaced-2.rawdawg", ".rawdawg-tx-1-1-abcdef12.saving.rawdawg"] {
            let dst = root.join(name);
            // a new project
            let lock = crate::persist::save_as_locked(None, &dst, &current).unwrap_or_else(|e| panic!("{name}: {e}"));
            drop(lock);
            assert_eq!(load_project_dir(&dst).unwrap().name, "Current", "{name}");
            // replaced, and the old one to the trash
            let check = check_replace(None, &dst).unwrap();
            let r = replace_with(None, check, &project("Newer")).unwrap_or_else(|e| panic!("{name}: {e}"));
            outcome(r.old.trash(&bin(&root))).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!(load_project_dir(&dst).unwrap().name, "Newer", "{name}");
            fs::remove_dir_all(&dst).unwrap();
        }
        assert!(names(&root).is_empty(), "nothing left: {:?}", names(&root));
    }

    #[test]
    fn folders_an_interrupted_save_left_are_listed_never_moved_and_kept_only_when_asked() {
        // a crash between the renames: no project at the name, the old one aside, the copy beside it
        let root = tmp("leftovers");
        let song = root.join("Song.rawdawg");
        let aside = left(&root, REPLACED, "Old");
        let copy = left(&root, SAVING, "New work");
        let before = names(&root);
        let found = leftovers(&root);
        assert_eq!(
            found,
            vec![
                Leftover { path: aside.clone(), kind: LeftoverKind::MovedAside, name: Some("Old".into()) },
                Leftover { path: copy.clone(), kind: LeftoverKind::NewCopy, name: Some("New work".into()) },
            ]
        );
        // nothing decides for the user: a Save As into the name, or an open in the gap, moves nothing
        let lock = crate::persist::save_as_locked(None, &song, &project("Unrelated")).unwrap();
        drop(lock);
        assert!(aside.is_dir() && copy.is_dir());
        fs::remove_dir_all(&song).unwrap();
        assert!(ProjectLock::acquire(&song, false).is_err() && !song.exists(), "an open in the gap makes nothing");
        assert!(crate::persist::save_project_in_place(&song, &project("Late")).is_err() && !song.exists());
        // nor is a folder at a name that is not a project (any more) locked or written into
        let empty = root.join("Empty.rawdawg");
        fs::create_dir(&empty).unwrap();
        assert!(ProjectLock::acquire(&empty, false).is_err());
        assert_eq!(fs::read_dir(&empty).unwrap().count(), 0, "nothing made in it");
        fs::remove_dir(&empty).unwrap();
        assert_eq!(names(&root), before, "nothing moved");
        // asked to: each becomes an ordinary, visible project folder
        let kept: Vec<PathBuf> = found.iter().map(|l| keep_visible(l).unwrap()).collect();
        assert_eq!(kept, vec![root.join("Old (left by Save As).rawdawg"), root.join("New work (left by Save As).rawdawg")]);
        assert_eq!(load_project_dir(&kept[1]).unwrap().name, "New work");
        assert!(leftovers(&root).is_empty());
        // a taken name moves on; a name that cannot be a folder name is not used
        let again = left(&root, REPLACED, "Old");
        let odd = Leftover { path: left(&root, SAVING, "a/b"), kind: LeftoverKind::NewCopy, name: Some("a/b".into()) };
        assert_eq!(keep_visible(&leftovers(&root).into_iter().find(|l| l.path == again).unwrap()).unwrap(), root.join("Old (left by Save As 2).rawdawg"));
        assert_eq!(keep_visible(&odd).unwrap(), root.join("Unfinished Save As copy (left by Save As).rawdawg"));
    }

    #[test]
    fn folders_a_running_save_uses_are_not_leftovers() {
        let root = tmp("leftovers-running");
        // another rawDAWg still running (a live process with a start before the folder's time)
        let mut child = std::process::Command::new(if cfg!(windows) { "ping" } else { "sleep" })
            .args(if cfg!(windows) { vec!["-n", "60", "127.0.0.1"] } else { vec!["60"] })
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let theirs = root.join(format!("{TX_PREFIX}{}-{}-0123abcd{SAVING}", child.id(), crate::lock::now_ms()));
        save_project_dir(&theirs, &project("Theirs")).unwrap();
        // this process's own, in use
        let tx = Tx::new(&root.join("Song.rawdawg"));
        save_project_dir(&tx.saving, &project("Ours")).unwrap();
        // look-alikes: a file, a name that only starts the same
        fs::write(root.join(format!("{TX_PREFIX}999999999-1000-0123abcd{SAVING}x")), "").unwrap();
        let listed = leftovers(&root);
        let _ = child.kill();
        let _ = child.wait();
        assert!(listed.is_empty(), "{listed:?}");
        // once this process lets its own go and the other has ended, both are a crash's
        drop(tx.active);
        assert_eq!(leftovers(&root).len(), 2);
    }

    #[test]
    fn only_the_copy_this_replace_installed_lets_the_old_project_go() {
        let root = tmp("trash-identity");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let Replaced { lock, old } = replace_with(None, check_replace(None, &song).unwrap(), &project("New")).unwrap();
        drop(lock);
        let old_path = old.path().to_path_buf();
        // before the trash step: the installed copy is moved away and another whole project put there
        let moved = root.join("Moved.rawdawg");
        fs::rename(&song, &moved).unwrap();
        save_project_dir(&song, &project("Unrelated")).unwrap();
        let t = bin(&root);
        let r = outcome(old.trash(&t));
        assert!(r.as_ref().is_err_and(|m| m.1.contains("no longer the project")), "{r:?}");
        assert!(old_path.is_dir() && t.got.lock().unwrap().is_empty(), "the original is kept");
        // the copy back in its place (saved again meanwhile, as the user may): that one is proof
        let Replaced { lock, old } = replace_with(None, check_replace(None, &song).unwrap(), &project("Again")).unwrap();
        drop(lock);
        save_project_dir(&song, &project("Again, saved")).unwrap();
        let old_path = old.path().to_path_buf();
        outcome(old.trash(&t)).unwrap();
        assert!(!old_path.exists());
        let marks = fs::read_dir(song.join(crate::persist::RECOVERY_DIR)).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("replaced-by-")).count();
        assert_eq!(marks, 0, "the mark goes once the old project is decided about");
        assert!(load_project_dir(&moved).is_ok());
    }

    #[test]
    fn the_trash_step_decides_about_one_copy_throughout() {
        let root = tmp("trash-one-copy");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let Replaced { lock: _lock, old } = replace_with(None, check_replace(None, &song).unwrap(), &project("New")).unwrap();
        // something that does not cooperate swaps the folder after the identity check: another
        // whole project there
        let old_path = old.path().to_path_buf();
        let moved = root.join("Moved.rawdawg");
        let t = bin(&root);
        let r = outcome(old.trash_hooked(&t, &|| {
            fs::rename(&song, &moved).unwrap();
            save_project_dir(&song, &project("Other")).unwrap();
        }));
        assert!(r.as_ref().is_err_and(|m| m.1.contains("no longer the project")), "{r:?}");
        assert!(old_path.is_dir() && t.got.lock().unwrap().is_empty(), "the original is kept");
    }

    /// A trash that runs a probe inside its call (after both identity checks), then trashes.
    struct Probe<'a>(&'a (dyn Fn() + Sync), TestTrash);

    impl Trash for Probe<'_> {
        fn trash(&self, path: &Path) -> Result<(), TrashFailure> {
            (self.0)();
            self.1.trash(path)
        }
    }

    #[test]
    fn a_save_as_is_one_operation_holding_the_new_project_until_its_old_one_is_decided() {
        let root = tmp("one-operation");
        let song = root.join("A.rawdawg");
        save_project_dir(&song, &project("A old")).unwrap();
        // inside the trash call the new project is in place and still locked by the save
        let probe = || {
            assert_eq!(load_project_dir(&song).unwrap().name, "A new");
            assert!(ProjectLock::read(&song).is_some(), "held by the save throughout");
        };
        let t = Probe(&probe, bin(&root));
        let Saved { lock, old } = save(None, &song, &project("A new"), Some(check_replace(None, &song).unwrap()), &t).unwrap();
        assert_eq!(old, Some(Disposal::Trashed { name: "A (replaced).rawdawg".into() }));
        assert_eq!(t.1.got.lock().unwrap().len(), 1);
        assert_eq!(ProjectLock::read(&song).as_ref(), Some(&lock.info), "handed over at the end");
        // a refused trash: the save went through, the old project kept and said where
        let refusing = TestTrash { bin: root.join("bin2"), refuse: true, got: Mutex::new(vec![]) };
        drop(lock);
        let Saved { lock: _lock, old } = save(None, &song, &project("A newer"), Some(check_replace(None, &song).unwrap()), &refusing).unwrap();
        let Some(Disposal::Kept { path, why }) = old else { panic!("{old:?}") };
        assert!(path.is_dir() && why.contains("no trash here"), "{why}");
        assert_eq!(load_project_dir(&song).unwrap().name, "A newer");
        // a new project: nothing to decide about
        let Saved { lock: _new, old } = save(None, &root.join("B.rawdawg"), &project("B"), None, &bin(&root)).unwrap();
        assert!(old.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_publication_that_fails_leaves_an_empty_folder_at_the_target_the_folder_it_was() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = tmp("publish-fails");
        // the user's own empty folder, with permissions of its own
        let target = root.join("Song.rawdawg");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
        let before = fs::metadata(&target).unwrap();
        // the move fails (here: its source is not there)
        assert!(publish(&root.join("no-such-staging"), &target).is_err());
        let after = fs::metadata(&target).unwrap();
        assert_eq!((after.ino(), after.mode()), (before.ino(), before.mode()), "not removed and made again");
        // and one that works takes the empty folder in the same rename
        let staging = root.join("staging");
        save_project_dir(&staging, &project("New")).unwrap();
        publish(&staging, &target).unwrap();
        assert_eq!(load_project_dir(&target).unwrap().name, "New");
        assert!(!staging.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_goes_into_the_trash_by_one_rename_or_stays_whole_where_it_is() {
        let root = tmp("own-trash");
        let trash = root.join("Trash");
        let whole = |dir: &Path| load_project_dir(dir).map(|p| p.name).ok();
        let listed = |sub: &str| names(&trash.join(sub));
        // into the trash: the folder under its name, with an info file naming where it was and when
        let old = root.join("My Song (replaced).rawdawg");
        save_project_dir(&old, &project("Old")).unwrap();
        move_into_trash(&old, &trash, &TrashOps::real()).unwrap();
        assert!(!old.exists());
        assert_eq!(whole(&trash.join("files/My Song (replaced).rawdawg")).as_deref(), Some("Old"));
        let info = fs::read_to_string(trash.join("info/My Song (replaced).rawdawg.trashinfo")).unwrap();
        let lines: Vec<&str> = info.lines().collect();
        let encoded = format!("Path={}/My%20Song%20%28replaced%29.rawdawg", fs::canonicalize(&root).unwrap().display());
        assert_eq!(&lines[..2], ["[Trash Info]", encoded.as_str()], "{info}");
        let date = lines[2].strip_prefix("DeletionDate=").expect("a deletion date").as_bytes();
        assert!(date.len() == 19 && date[4] == b'-' && date[10] == b'T' && date[16] == b':' && date.starts_with(b"20"), "{info}");
        // a second folder of that name gets a name of its own; the first one stays as it is
        save_project_dir(&old, &project("Old again")).unwrap();
        move_into_trash(&old, &trash, &TrashOps::real()).unwrap();
        assert_eq!(whole(&trash.join("files/My Song (replaced).rawdawg")).as_deref(), Some("Old"));
        assert_eq!(whole(&trash.join("files/My Song (replaced).rawdawg.2")).as_deref(), Some("Old again"));
        assert_eq!(listed("info"), vec!["My Song (replaced).rawdawg.2.trashinfo", "My Song (replaced).rawdawg.trashinfo"]);

        // a rename the system refuses because it crosses file systems: nothing is copied, the folder
        // stays whole where it is, and nothing of this try is left in the trash
        let (before_files, before_info) = (listed("files"), listed("info"));
        save_project_dir(&old, &project("Kept")).unwrap();
        let kept_files = walk(&old);
        let refused = move_into_trash(&old, &trash, &TrashOps { rename: &|_, _| Err(std::io::ErrorKind::CrossesDevices.into()), ..TrashOps::real() }).unwrap_err();
        assert!(refused.why.contains("another drive or file system") && refused.why.contains("it is kept") && refused.moved_to.is_none(), "{refused:?}");
        assert_eq!(whole(&old).as_deref(), Some("Kept"));
        assert_eq!(walk(&old), kept_files, "every file of it still there");
        assert_eq!((listed("files"), listed("info")), (before_files.clone(), before_info.clone()), "no placeholder, no info file left");
        // a file system that cannot do a no-overwrite rename (`RENAME_NOREPLACE`): refused, nothing
        // left in the trash, project kept whole
        for kind in [std::io::ErrorKind::InvalidInput, std::io::ErrorKind::Unsupported] {
            let unsup = move_into_trash(&old, &trash, &TrashOps { rename: &|_, _| Err(kind.into()), ..TrashOps::real() }).unwrap_err();
            assert!(unsup.why.contains("without risking overwriting") && unsup.why.contains("it is kept") && unsup.moved_to.is_none(), "{kind:?}: {unsup:?}");
            assert_eq!(whole(&old).as_deref(), Some("Kept"));
            assert_eq!((listed("files"), listed("info")), (before_files.clone(), before_info.clone()));
        }
        // any other failure of the rename ends the same way, with its reason
        let denied = move_into_trash(&old, &trash, &TrashOps { rename: &|_, _| Err(std::io::ErrorKind::PermissionDenied.into()), ..TrashOps::real() }).unwrap_err();
        assert!(denied.why.starts_with("cannot move to the trash") && denied.moved_to.is_none(), "{denied:?}");
        assert_eq!(whole(&old).as_deref(), Some("Kept"));
        assert_eq!((listed("files"), listed("info")), (before_files, before_info));

        // the real thing: a trash on another file system (here the memory file system, where there
        // is one, using real owner-only folders so layout and privacy checks pass and the kernel's
        // own `renameat2(RENAME_NOREPLACE)` refuses with EXDEV).
        use std::os::unix::fs::MetadataExt;
        let shm_trash = Path::new("/dev/shm").join(format!("rawdawg-trash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&shm_trash);
        let elsewhere = create_private_dir(&shm_trash).is_ok() && fs::metadata(&shm_trash).unwrap().dev() != fs::metadata(&root).unwrap().dev();
        if elsewhere {
            let said = move_into_trash(&old, &shm_trash, &TrashOps::real());
            let left_files = names(&shm_trash.join("files"));
            let left_info = names(&shm_trash.join("info"));
            let _ = fs::remove_dir_all(&shm_trash);
            assert!(matches!(&said, Err(f) if f.why.contains("another drive or file system") && f.moved_to.is_none()), "{said:?}");
            assert_eq!(whole(&old).as_deref(), Some("Kept"));
            assert_eq!(walk(&old), kept_files);
            assert!(left_files.is_empty() && left_info.is_empty(), "{left_files:?} {left_info:?}");
        } else {
            let _ = fs::remove_dir_all(&shm_trash);
        }
    }

    /// Every file and folder under `dir`, in order.
    #[cfg(target_os = "linux")]
    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> =
            fs::read_dir(dir).unwrap().flatten().flat_map(|e| if e.path().is_dir() { [vec![e.path()], walk(&e.path())].concat() } else { vec![e.path()] }).collect();
        out.sort();
        out
    }

    /// What a trash step did, in order.
    #[cfg(target_os = "linux")]
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum TrashStep {
        SyncDir(PathBuf),
        SyncFile,
        Rename,
    }

    #[cfg(target_os = "linux")]
    type Steps = Mutex<Vec<TrashStep>>;

    /// `move_into_trash` with its syncs and rename written down, `fail_at` failing when reached.
    #[cfg(target_os = "linux")]
    fn trash_logged(old: &Path, trash: &Path, fail_at: Option<&TrashStep>, steps: &Steps, at_rename: &dyn Fn()) -> Result<(), TrashFailure> {
        let rename = |a: &Path, b: &Path| {
            at_rename();
            steps.lock().unwrap().push(TrashStep::Rename);
            rename_noreplace(a, b)
        };
        let sync_file = |f: &fs::File| {
            steps.lock().unwrap().push(TrashStep::SyncFile);
            if fail_at == Some(&TrashStep::SyncFile) { Err(std::io::Error::other("injected sync failure")) } else { f.sync_all() }
        };
        let sync_dir = |dir: &Path| {
            let step = TrashStep::SyncDir(dir.to_path_buf());
            steps.lock().unwrap().push(step.clone());
            if fail_at == Some(&step) { Err(std::io::Error::other("injected sync failure")) } else { fsync_dir(dir) }
        };
        move_into_trash(old, trash, &TrashOps { rename: &rename, sync_file: &sync_file, sync_dir: &sync_dir })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_restore_record_and_new_trash_folders_are_on_disk_before_the_folder_moves_and_both_folders_after() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp("trash-on-disk");
        let real_root = fs::canonicalize(&root).unwrap();
        // a trash that does not exist yet, in a folder that does not exist yet
        let data = root.join("Data");
        let trash = data.join("Trash");
        let old = root.join("Song (replaced).rawdawg");
        save_project_dir(&old, &project("Old")).unwrap();
        let info_file = trash.join("info/Song (replaced).rawdawg.trashinfo");
        let dest = trash.join("files/Song (replaced).rawdawg");
        let steps = Steps::default();
        // when the folder moves, its restore record is already there (whole, owner-only), every
        // trash folder is owner-only, and no placeholder exists at the destination yet
        let at_rename = || {
            let text = fs::read_to_string(&info_file).expect("the restore record before the move");
            assert!(text.contains("Path=") && text.contains("Song%20%28replaced%29.rawdawg"), "{text}");
            assert!(fs::symlink_metadata(&dest).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound), "no destination payload or placeholder before the rename");
            for dir in [&trash, &trash.join("files"), &trash.join("info")] {
                assert_eq!(fs::metadata(dir).unwrap().permissions().mode() & 0o777, 0o700, "{}", dir.display());
            }
            assert_eq!(fs::metadata(&info_file).unwrap().permissions().mode() & 0o777, 0o600);
        };
        trash_logged(&old, &trash, None, &steps, &at_rename).unwrap();
        let steps = steps.into_inner().unwrap();
        let d = |p: &Path| TrashStep::SyncDir(p.to_path_buf());
        assert_eq!(
            steps,
            vec![
                // each new folder in its parent: Data in root, Trash in Data, files & info in Trash
                d(&root),
                d(&data),
                d(&trash),
                // the restore record's bytes and its name in info/
                TrashStep::SyncFile,
                d(&trash.join("info")),
                TrashStep::Rename,
                // after the move: where it went and where it left
                d(&trash.join("files")),
                d(&real_root),
            ]
        );
        assert_eq!(load_project_dir(&dest).unwrap().name, "Old");
        assert!(!old.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_trash_that_cannot_put_its_record_or_folders_on_disk_moves_nothing() {
        let root = tmp("trash-sync-before");
        let old = root.join("Song (replaced).rawdawg");
        save_project_dir(&old, &project("Old")).unwrap();
        let files_before = walk(&old);
        let data = root.join("Data");
        let trash = data.join("Trash");
        let d = |p: &Path| TrashStep::SyncDir(p.to_path_buf());
        // every sync before the rename, failing in turn (a trash made anew each time)
        for fail_at in [d(&root), d(&data), d(&trash), TrashStep::SyncFile, d(&trash.join("info"))] {
            let _ = fs::remove_dir_all(&data);
            let steps = Steps::default();
            let r = trash_logged(&old, &trash, Some(&fail_at), &steps, &|| {});
            let f = r.expect_err("a sync that fails stops the step");
            assert!(f.moved_to.is_none() && f.why.contains("injected sync failure"), "{fail_at:?}: {f:?}");
            assert!(!steps.into_inner().unwrap().contains(&TrashStep::Rename), "{fail_at:?}: never renamed");
            assert_eq!(walk(&old), files_before, "{fail_at:?}: whole where it was");
            for sub in ["files", "info"] {
                let left = fs::read_dir(trash.join(sub)).map(|dir| dir.count()).unwrap_or(0);
                assert_eq!(left, 0, "{fail_at:?}: nothing of this try left in {sub}/");
            }
            // a folder whose parent sync failed was removed again, so a retry does not skip syncing it
            if fail_at == d(&root) {
                assert!(!data.exists(), "unsynced Data folder removed on failure");
            } else if fail_at == d(&data) {
                assert!(!trash.exists(), "unsynced Trash folder removed on failure");
            }
        }
        // retry after a failed root sync: root is synced on the retry too
        let _ = fs::remove_dir_all(&data);
        assert!(trash_logged(&old, &trash, Some(&d(&root)), &Steps::default(), &|| {}).is_err());
        let retry = Steps::default();
        trash_logged(&old, &trash, None, &retry, &|| {}).unwrap();
        assert!(retry.into_inner().unwrap().contains(&d(&root)), "retry synced the parent of the folder it had to make again");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_move_into_the_trash_that_is_not_confirmed_on_disk_says_where_the_folder_is() {
        let root = tmp("trash-sync-after");
        let real_root = fs::canonicalize(&root).unwrap();
        let trash = root.join("Trash");
        let old = root.join("Song (replaced).rawdawg");
        let moved = trash.join("files/Song (replaced).rawdawg");
        let record = trash.join("info/Song (replaced).rawdawg.trashinfo");
        // where it went, or where it left, not put on disk (the trash is there already, owner-only:
        // nothing before the move syncs those folders)
        for fail_at in [TrashStep::SyncDir(trash.join("files")), TrashStep::SyncDir(real_root.clone())] {
            let _ = fs::remove_dir_all(&trash);
            create_private_dir(&trash).unwrap();
            create_private_dir(&trash.join("files")).unwrap();
            create_private_dir(&trash.join("info")).unwrap();
            save_project_dir(&old, &project("Old")).unwrap();
            let f = trash_logged(&old, &trash, Some(&fail_at), &Steps::default(), &|| {}).expect_err("not confirmed: not trashed");
            assert_eq!(f.moved_to.as_deref(), Some(moved.as_path()), "{fail_at:?}: {f:?}");
            assert!(f.why.contains("not confirmed on disk") && f.why.contains(&record.display().to_string()), "{}", f.why);
            assert_eq!(load_project_dir(&moved).unwrap().name, "Old", "whole where it is said to be");
            assert!(!old.exists());
            // its restore record is kept: the desktop can still put it back where it was
            let text = fs::read_to_string(&record).unwrap();
            assert!(text.contains(&format!("Path={}/Song%20%28replaced%29.rawdawg", real_root.display())), "{text}");
        }
        // when the first name in the trash was taken, it reports the suffixed path it moved to
        save_project_dir(&old, &project("Second")).unwrap();
        let f = trash_logged(&old, &trash, Some(&TrashStep::SyncDir(trash.join("files"))), &Steps::default(), &|| {}).expect_err("not confirmed");
        let moved_2 = trash.join("files/Song (replaced).rawdawg.2");
        let record_2 = trash.join("info/Song (replaced).rawdawg.2.trashinfo");
        assert_eq!(f.moved_to.as_deref(), Some(moved_2.as_path()), "{f:?}");
        assert!(f.why.contains(&record_2.display().to_string()), "{}", f.why);
        assert_eq!(load_project_dir(&moved_2).unwrap().name, "Second");
        assert!(record_2.is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_newly_created_or_existing_trash_keeps_a_private_project_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let chmod = |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();

        let mut root = tmp("trash-privacy");
        chmod(&root, 0o755);
        // if TMPDIR itself is an owner-only folder owned by this account, place the fixture directly
        // in /tmp so the open-trash negative cases have no hidden owner-only ancestor above `root`
        if check_owner_only_boundary(&root).is_ok() {
            let _ = fs::remove_dir_all(&root);
            root = Path::new("/tmp").join(format!("rawdawg-replace-trash-privacy-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            chmod(&root, 0o755);
        }
        // a private project (ordinary file modes inside an 0700 parent folder)
        let private_parent = root.join("Private");
        create_private_dir(&private_parent).unwrap();
        let old = private_parent.join("Secret (replaced).rawdawg");
        let make_old = || {
            let _ = fs::remove_dir_all(&old);
            save_project_dir(&old, &project("Secret")).unwrap();
            chmod(&old, 0o755);
            chmod(&old.join(PROJECT_FILE), 0o644);
        };

        // 1. Traversable XDG_DATA_HOME (0755) with no existing Trash: Trash, files and info are
        //    created 0700 and the restore record 0600 (never exposing the moved project)
        let data = root.join("Data");
        fs::create_dir(&data).unwrap();
        chmod(&data, 0o755);
        let trash = data.join("Trash");
        make_old();
        move_into_trash(&old, &trash, &TrashOps::real()).unwrap();
        assert_eq!(mode(&data), 0o755, "existing data dir stays traversable");
        assert_eq!(mode(&trash), 0o700, "Trash created owner-only");
        assert_eq!(mode(&trash.join("files")), 0o700, "Trash/files created owner-only");
        assert_eq!(mode(&trash.join("info")), 0o700, "Trash/info created owner-only");
        assert_eq!(mode(&trash.join("info/Secret (replaced).rawdawg.trashinfo")), 0o600, ".trashinfo owner-only");
        assert!(!old.exists());
        assert_eq!(load_project_dir(&trash.join("files/Secret (replaced).rawdawg")).unwrap().name, "Secret");

        // 2. Existing Trash with non-owner-only permissions (0755 or 0750) under traversable Data:
        //    refused, nothing written or moved, project stays in its 0700 parent
        for open_mode in [0o755, 0o750] {
            let open_trash = data.join(format!("OpenTrash-{open_mode:o}"));
            fs::create_dir_all(open_trash.join("files")).unwrap();
            fs::create_dir_all(open_trash.join("info")).unwrap();
            chmod(&open_trash, open_mode);
            chmod(&open_trash.join("files"), open_mode);
            chmod(&open_trash.join("info"), open_mode);
            make_old();
            let steps = Steps::default();
            let f = trash_logged(&old, &open_trash, None, &steps, &|| {}).expect_err("open trash refused");
            assert!(f.moved_to.is_none() && f.why.contains("0700"), "{open_mode:o}: {f:?}");
            assert!(!steps.into_inner().unwrap().contains(&TrashStep::Rename));
            assert_eq!(load_project_dir(&old).unwrap().name, "Secret");
            assert!(names(&open_trash.join("files")).is_empty() && names(&open_trash.join("info")).is_empty());
        }

        // 3. A symlinked ancestor above Trash pointing out of an 0700 parent into an open 0755
        //    location (where Trash, files and info are real 0755 folders): refused by canonical
        //    path, and a failed boundary check removes any sibling subdir it just created
        let open_outside = root.join("Public");
        fs::create_dir_all(open_outside.join("Trash/files")).unwrap();
        chmod(&open_outside, 0o755);
        chmod(&open_outside.join("Trash"), 0o755);
        chmod(&open_outside.join("Trash/files"), 0o755);
        let data_link = private_parent.join("DataLink");
        std::os::unix::fs::symlink(&open_outside, &data_link).unwrap();
        make_old();
        let f = move_into_trash(&old, &data_link.join("Trash"), &TrashOps::real()).expect_err("open canonical path refused");
        assert!(f.moved_to.is_none() && f.why.contains("0700"), "{f:?}");
        assert_eq!(load_project_dir(&old).unwrap().name, "Secret");
        assert!(names(&open_outside.join("Trash/files")).is_empty());
        assert!(!open_outside.join("Trash/info").exists(), "failed privacy check cleans up new sibling subdir");

        // 4. Existing 0755 Trash where only one of files/ or info/ is 0700: refused
        for (fm, im) in [(0o700, 0o755), (0o755, 0o700)] {
            let t = data.join(format!("Half-{fm:o}-{im:o}"));
            fs::create_dir_all(t.join("files")).unwrap();
            fs::create_dir_all(t.join("info")).unwrap();
            chmod(&t, 0o755);
            chmod(&t.join("files"), fm);
            chmod(&t.join("info"), im);
            make_old();
            let f = move_into_trash(&old, &t, &TrashOps::real()).expect_err("unprotected half refused");
            assert!(f.moved_to.is_none(), "{fm:o}/{im:o}: {f:?}");
            assert_eq!(load_project_dir(&old).unwrap().name, "Secret");
        }

        // 5. World-writable (non-sticky) 0777 Trash even with 0700 subdirs: refused
        {
            let t = data.join("WorldWritableTrash");
            fs::create_dir(&t).unwrap();
            create_private_dir(&t.join("files")).unwrap();
            create_private_dir(&t.join("info")).unwrap();
            chmod(&t, 0o777);
            make_old();
            let f = move_into_trash(&old, &t, &TrashOps::real()).expect_err("world-writable Trash refused");
            assert!(f.moved_to.is_none() && f.why.contains("writable by other accounts"), "{f:?}");
            assert_eq!(load_project_dir(&old).unwrap().name, "Secret");
        }

        // 6. Existing 0700 Trash with ordinary 0755 real subdirs inside it: allowed (Trash is the
        //    effective owner-only boundary)
        {
            let t = data.join("PrivateParentTrash");
            create_private_dir(&t).unwrap();
            fs::create_dir(t.join("files")).unwrap();
            fs::create_dir(t.join("info")).unwrap();
            chmod(&t.join("files"), 0o755);
            chmod(&t.join("info"), 0o755);
            make_old();
            move_into_trash(&old, &t, &TrashOps::real()).unwrap();
            assert_eq!(load_project_dir(&t.join("files/Secret (replaced).rawdawg")).unwrap().name, "Secret");
            assert_eq!(mode(&t.join("info/Secret (replaced).rawdawg.trashinfo")), 0o600);
        }

        // 7. End-to-end through `replace::save`: an open Trash yields `Disposal::Kept` beside the
        //    replacement rather than exposing the replaced project
        struct DirTrash(PathBuf);
        impl Trash for DirTrash {
            fn trash(&self, path: &Path) -> Result<(), TrashFailure> {
                move_into_trash(path, &self.0, &TrashOps::real())
            }
        }
        let open_trash = data.join("SaveOpenTrash");
        fs::create_dir_all(open_trash.join("files")).unwrap();
        fs::create_dir_all(open_trash.join("info")).unwrap();
        chmod(&open_trash, 0o755);
        chmod(&open_trash.join("files"), 0o755);
        chmod(&open_trash.join("info"), 0o755);
        let song = private_parent.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let Saved { lock: _lock, old: disposal } = save(None, &song, &project("New"), Some(check_replace(None, &song).unwrap()), &DirTrash(open_trash)).unwrap();
        let Some(Disposal::Kept { path, why }) = disposal else { panic!("{disposal:?}") };
        assert_eq!(path, private_parent.join("Song (replaced).rawdawg"));
        assert!(why.contains("0700"), "{why}");
        assert_eq!(load_project_dir(&path).unwrap().name, "Old");
        assert_eq!(load_project_dir(&song).unwrap().name, "New");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn moving_to_the_trash_never_creates_a_placeholder_or_overwrites_an_existing_entry() {
        let root = tmp("trash-noreplace");
        let trash = root.join("Trash");
        create_private_dir(&trash).unwrap();
        create_private_dir(&trash.join("files")).unwrap();
        create_private_dir(&trash.join("info")).unwrap();

        // 1. An orphaned entry already in Trash/files (no .trashinfo): untouched, no .trashinfo
        //    attached to it, and our project lands under .2
        let orphan = trash.join("files/Song (replaced).rawdawg");
        fs::create_dir(&orphan).unwrap();
        fs::write(orphan.join("keep.txt"), "existing orphan").unwrap();
        let old = root.join("Song (replaced).rawdawg");
        save_project_dir(&old, &project("Mine")).unwrap();
        move_into_trash(&old, &trash, &TrashOps::real()).unwrap();
        assert_eq!(fs::read_to_string(orphan.join("keep.txt")).unwrap(), "existing orphan");
        assert!(!trash.join("info/Song (replaced).rawdawg.trashinfo").exists(), "no restore record for the orphan");
        assert_eq!(load_project_dir(&trash.join("files/Song (replaced).rawdawg.2")).unwrap().name, "Mine");
        assert!(trash.join("info/Song (replaced).rawdawg.2.trashinfo").is_file());

        // 2. A concurrent arrival at Trash/files/<name> right before `renameat2(RENAME_NOREPLACE)`
        //    — even an *empty* directory, which plain `fs::rename` would silently overwrite —
        //    is not overwritten, its .trashinfo is removed, and our project moves to the next name
        use std::os::unix::fs::MetadataExt;
        save_project_dir(&old, &project("Second")).unwrap();
        let raced = trash.join("files/Song (replaced).rawdawg.3");
        let raced_ino = Mutex::new(None);
        let at_rename = || {
            let mut slot = raced_ino.lock().unwrap();
            if slot.is_none() {
                assert!(fs::symlink_metadata(&raced).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound), "no placeholder before rename");
                fs::create_dir(&raced).unwrap();
                *slot = Some(fs::metadata(&raced).unwrap().ino());
            }
        };
        trash_logged(&old, &trash, None, &Steps::default(), &at_rename).unwrap();
        assert_eq!(Some(fs::metadata(&raced).unwrap().ino()), *raced_ino.lock().unwrap(), "RENAME_NOREPLACE never overwrote the empty directory");
        assert!(fs::read_dir(&raced).unwrap().next().is_none(), "raced empty directory stayed empty");
        assert!(!trash.join("info/Song (replaced).rawdawg.3.trashinfo").exists(), "raced attempt's .trashinfo removed");
        assert_eq!(load_project_dir(&trash.join("files/Song (replaced).rawdawg.4")).unwrap().name, "Second");
        assert!(trash.join("info/Song (replaced).rawdawg.4.trashinfo").is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_symlinked_trash_layout_is_refused_and_keeps_the_project_beside_the_replacement() {
        let root = tmp("trash-symlinks");
        let target_dir = root.join("PrivateTarget");
        create_private_dir(&target_dir).unwrap();

        // 1. Same-filesystem symlink at Trash/files pointing to an owner-only 0700 folder (the
        //    exact layout GVfs skips because it checks Trash/files with `lstat`): refused, no
        //    rename, no restore record published, project stays whole
        let trash_files_link = root.join("TrashFilesLink");
        create_private_dir(&trash_files_link).unwrap();
        create_private_dir(&trash_files_link.join("info")).unwrap();
        std::os::unix::fs::symlink(&target_dir, trash_files_link.join("files")).unwrap();
        let old = root.join("Song (replaced).rawdawg");
        save_project_dir(&old, &project("Old")).unwrap();
        let steps = Steps::default();
        let f = trash_logged(&old, &trash_files_link, None, &steps, &|| {}).expect_err("symlinked Trash/files refused");
        assert!(f.moved_to.is_none() && f.why.contains("symbolic link"), "{f:?}");
        assert!(!steps.into_inner().unwrap().contains(&TrashStep::Rename), "never renamed");
        assert_eq!(load_project_dir(&old).unwrap().name, "Old");
        assert!(names(&trash_files_link.join("info")).is_empty(), "no restore record published");
        assert!(names(&target_dir).is_empty(), "nothing moved into symlink target");

        // End-to-end through `replace::save`: the old project stays beside the replacement under
        // `<name> (replaced).rawdawg` with no restore record published
        struct DirTrash(PathBuf);
        impl Trash for DirTrash {
            fn trash(&self, path: &Path) -> Result<(), TrashFailure> {
                move_into_trash(path, &self.0, &TrashOps::real())
            }
        }
        let work = root.join("Work");
        create_private_dir(&work).unwrap();
        let song = work.join("Song.rawdawg");
        save_project_dir(&song, &project("Original")).unwrap();
        let Saved { lock: _lock, old: disposal } =
            save(None, &song, &project("Replacement"), Some(check_replace(None, &song).unwrap()), &DirTrash(trash_files_link.clone())).unwrap();
        let Some(Disposal::Kept { path, why }) = disposal else { panic!("{disposal:?}") };
        assert_eq!(path, work.join("Song (replaced).rawdawg"));
        assert!(why.contains("symbolic link"), "{why}");
        assert_eq!(load_project_dir(&path).unwrap().name, "Original");
        assert_eq!(load_project_dir(&song).unwrap().name, "Replacement");
        assert!(names(&trash_files_link.join("info")).is_empty(), "no restore record published");
        assert!(names(&target_dir).is_empty(), "nothing moved into symlink target");

        // 2. Same-filesystem symlink at Trash/info pointing to an owner-only 0700 folder (with
        //    files/ absent): refused, newly created files/ cleaned up, no restore record
        let trash_info_link = root.join("TrashInfoLink");
        create_private_dir(&trash_info_link).unwrap();
        std::os::unix::fs::symlink(&target_dir, trash_info_link.join("info")).unwrap();
        let f = move_into_trash(&old, &trash_info_link, &TrashOps::real()).expect_err("symlinked Trash/info refused");
        assert!(f.moved_to.is_none() && f.why.contains("symbolic link"), "{f:?}");
        assert!(!trash_info_link.join("files").exists(), "newly created files/ cleaned up on refusal");
        assert!(names(&target_dir).is_empty());
        assert_eq!(load_project_dir(&old).unwrap().name, "Old");

        // 3. Same-filesystem symlink at Trash itself (with and without a trailing slash): refused
        let trash_root_link = root.join("TrashRootLink");
        std::os::unix::fs::symlink(&target_dir, &trash_root_link).unwrap();
        let with_slash = PathBuf::from(format!("{}/", trash_root_link.display()));
        for candidate in [&trash_root_link, &with_slash] {
            let f = move_into_trash(&old, candidate, &TrashOps::real()).expect_err("symlinked Trash refused");
            assert!(f.moved_to.is_none() && f.why.contains("symbolic link"), "{}: {f:?}", candidate.display());
            assert!(names(&target_dir).is_empty(), "nothing created inside symlinked Trash");
            assert_eq!(load_project_dir(&old).unwrap().name, "Old");
        }

        // 4. Regular file at Trash/files: refused as not a folder
        let trash_file = root.join("TrashWithFile");
        create_private_dir(&trash_file).unwrap();
        fs::write(trash_file.join("files"), "not a dir").unwrap();
        let f = move_into_trash(&old, &trash_file, &TrashOps::real()).expect_err("regular file at Trash/files refused");
        assert!(f.moved_to.is_none() && f.why.contains("not a folder"), "{f:?}");
        assert_eq!(load_project_dir(&old).unwrap().name, "Old");

        // 5. Symlinked ancestor ABOVE Trash (e.g. a symlinked XDG_DATA_HOME): Trash, files and
        //    info are real 0700 directories inside it, so GVfs watches it and the move succeeds
        let real_data = root.join("RealData");
        create_private_dir(&real_data).unwrap();
        let linked_data = root.join("LinkedData");
        std::os::unix::fs::symlink(&real_data, &linked_data).unwrap();
        move_into_trash(&old, &linked_data.join("Trash"), &TrashOps::real()).unwrap();
        assert!(!old.exists());
        assert_eq!(load_project_dir(&real_data.join("Trash/files/Song (replaced).rawdawg")).unwrap().name, "Old");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_relative_xdg_data_home_keeps_the_old_project_beside_its_replacement() {
        use std::ffi::{OsStr, OsString};
        // absolute XDG_DATA_HOME is used; unset or empty falls back to HOME/.local/share/Trash;
        // non-empty relative XDG_DATA_HOME (or relative HOME) is refused rather than falling back
        assert_eq!(home_trash_from(Some(OsStr::new("/data")), Some(OsStr::new("/home/u"))), Ok(PathBuf::from("/data/Trash")));
        assert_eq!(home_trash_from(None, Some(OsStr::new("/home/u"))), Ok(PathBuf::from("/home/u/.local/share/Trash")));
        assert_eq!(home_trash_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))), Ok(PathBuf::from("/home/u/.local/share/Trash")));
        assert!(home_trash_from(Some(OsStr::new("rel/data")), Some(OsStr::new("/home/u"))).is_err_and(|e| e.contains("XDG_DATA_HOME") && e.contains("relative")));
        assert!(home_trash_from(None, Some(OsStr::new("rel/home"))).is_err_and(|e| e.contains("HOME") && e.contains("relative")));
        assert!(home_trash_from(None, None).is_err_and(|e| e.contains("no home folder")));

        // End-to-end through `replace::save`: even when HOME already has a valid owner-only Trash,
        // a non-empty relative XDG_DATA_HOME keeps the old project beside its replacement and
        // writes nothing to HOME/.local/share/Trash
        struct EnvTrash {
            xdg_data_home: Option<OsString>,
            home: Option<OsString>,
        }
        impl Trash for EnvTrash {
            fn trash(&self, path: &Path) -> Result<(), TrashFailure> {
                trash_with_env(path, self.xdg_data_home.as_deref(), self.home.as_deref())
            }
        }
        let root = tmp("trash-relative-xdg");
        let fake_home = root.join("Home");
        let home_trash = fake_home.join(".local/share/Trash");
        make_dir_on_disk(&home_trash, &fsync_dir).unwrap();
        create_private_dir(&home_trash.join("files")).unwrap();
        create_private_dir(&home_trash.join("info")).unwrap();
        let work = root.join("Work");
        create_private_dir(&work).unwrap();
        let song = work.join("Song.rawdawg");
        save_project_dir(&song, &project("Original")).unwrap();

        let rel = EnvTrash { xdg_data_home: Some("rel/data".into()), home: Some(fake_home.as_os_str().to_owned()) };
        let Saved { lock, old: disposal } = save(None, &song, &project("Replacement"), Some(check_replace(None, &song).unwrap()), &rel).unwrap();
        let Some(Disposal::Kept { path, why }) = disposal else { panic!("{disposal:?}") };
        assert_eq!(path, work.join("Song (replaced).rawdawg"));
        assert!(why.contains("XDG_DATA_HOME") && why.contains("relative"), "{why}");
        assert_eq!(load_project_dir(&path).unwrap().name, "Original");
        assert_eq!(load_project_dir(&song).unwrap().name, "Replacement");
        assert!(names(&home_trash.join("files")).is_empty() && names(&home_trash.join("info")).is_empty(), "nothing moved or written to fallback home trash");
        drop(lock);

        // With XDG_DATA_HOME empty (or unset), the fallback to HOME/.local/share/Trash works
        let empty = EnvTrash { xdg_data_home: Some(OsString::new()), home: Some(fake_home.as_os_str().to_owned()) };
        let Saved { lock: _lock, old: disposal } = save(None, &song, &project("Third"), Some(check_replace(None, &song).unwrap()), &empty).unwrap();
        assert_eq!(disposal, Some(Disposal::Trashed { name: "Song (replaced 2).rawdawg".into() }));
        assert_eq!(load_project_dir(&home_trash.join("files/Song (replaced 2).rawdawg")).unwrap().name, "Replacement");
        assert!(home_trash.join("info/Song (replaced 2).rawdawg.trashinfo").is_file());
    }

    #[test]
    fn check_replace_refuses_without_locking_when_paths_cannot_be_resolved_and_keeps_nested_projects_intact() {
        let root = tmp("unresolved-nested");
        let outer = root.join("Outer.rawdawg");
        let inner = outer.join("Inner.rawdawg");
        let sibling = root.join("Sibling.rawdawg");
        save_project_dir(&outer, &project("Outer")).unwrap();
        save_project_dir(&inner, &project("Inner")).unwrap();
        save_project_dir(&sibling, &project("Sibling")).unwrap();
        let allow_volume = |_: &Path| Ok(());
        let not_found = |_: &Path| Err(std::io::Error::from(std::io::ErrorKind::NotFound));

        // 1. Nested source (Inner open, Outer targeted) when DOS canonicalization fails on both
        //    (e.g. a Windows fixed volume mounted only at C:\Mount\Data\ with no drive letter,
        //    where GetFinalPathNameByHandleW returns ERROR_PATH_NOT_FOUND): refused before taking
        //    the target lock, and both projects stay intact on disk.
        let r = check_replace_with(Some(&inner), &outer, &not_found, &allow_volume);
        assert!(matches!(&r, Err(ReplaceRefusal::UnresolvedPath(p, _)) if p == &outer), "{:?}", r.err());
        assert!(ProjectLock::read(&outer).is_none(), "target lock not taken before resolving paths");
        assert!(ProjectLock::read(&inner).is_none());
        assert_eq!(load_project_dir(&outer).unwrap().name, "Outer");
        assert_eq!(load_project_dir(&inner).unwrap().name, "Inner");

        // 2. Target resolves, open source fails to canonicalize: refused before taking the lock.
        let src_fails = |p: &Path| {
            if p == inner { Err(std::io::Error::from(std::io::ErrorKind::NotFound)) } else { fs::canonicalize(p) }
        };
        let r = check_replace_with(Some(&inner), &outer, &src_fails, &allow_volume);
        assert!(matches!(&r, Err(ReplaceRefusal::UnresolvedPath(p, _)) if p == &inner), "{:?}", r.err());
        assert!(ProjectLock::read(&outer).is_none());
        assert_eq!(load_project_dir(&outer).unwrap().name, "Outer");
        assert_eq!(load_project_dir(&inner).unwrap().name, "Inner");

        // 3. Reverse nesting (Outer open, Inner targeted) and never-saved (src = None) when
        //    canonicalization fails: both refused before taking any lock.
        let r = check_replace_with(Some(&outer), &inner, &not_found, &allow_volume);
        assert!(matches!(&r, Err(ReplaceRefusal::UnresolvedPath(p, _)) if p == &inner), "{:?}", r.err());
        assert!(ProjectLock::read(&inner).is_none());
        let r = check_replace_with(None, &outer, &not_found, &allow_volume);
        assert!(matches!(&r, Err(ReplaceRefusal::UnresolvedPath(p, _)) if p == &outer), "{:?}", r.err());
        assert!(ProjectLock::read(&outer).is_none());

        // 4. Target resolves, its parent folder fails to canonicalize (e.g. a symlink inside a
        //    driveless volume pointing to a project on C:\): refused before taking the lock.
        let parent_fails = |p: &Path| {
            if p == root { Err(std::io::Error::from(std::io::ErrorKind::NotFound)) } else { fs::canonicalize(p) }
        };
        let r = check_replace_with(None, &sibling, &parent_fails, &allow_volume);
        assert!(matches!(&r, Err(ReplaceRefusal::UnresolvedPath(p, _)) if p == &root), "{:?}", r.err());
        assert!(ProjectLock::read(&sibling).is_none());

        // 5. Volume check rejects target's parent even if target itself passes (e.g. a symlink on
        //    a removable drive pointing to a project on a fixed drive): refused before locking.
        let parent_removable = |p: &Path| {
            if p == root { Err(r"Drive E:\ has no Recycle Bin (removable or network drive)".into()) } else { Ok(()) }
        };
        let r = check_replace_with(None, &sibling, &|p| fs::canonicalize(p), &parent_removable);
        assert!(matches!(&r, Err(ReplaceRefusal::NoTrash(m)) if m.contains(r"E:\")), "{:?}", r.err());
        assert!(ProjectLock::read(&sibling).is_none());

        // 6. Symlink nesting both ways: a symlink project inside Outer pointing to Sibling, and a
        //    real project reached through a directory symlink inside Outer: both refused.
        #[cfg(unix)]
        {
            let link = outer.join("LinkToSibling.rawdawg");
            std::os::unix::fs::symlink(&sibling, &link).unwrap();
            assert!(matches!(check_replace(Some(&link), &outer), Err(ReplaceRefusal::Nested)));
            assert!(ProjectLock::read(&outer).is_none());
            let elsewhere = root.join("Elsewhere");
            let real_other = elsewhere.join("Real.rawdawg");
            save_project_dir(&real_other, &project("Real")).unwrap();
            let link_dir = outer.join("LinkToDir");
            std::os::unix::fs::symlink(&elsewhere, &link_dir).unwrap();
            assert!(matches!(check_replace(Some(&outer), &link_dir.join("Real.rawdawg")), Err(ReplaceRefusal::Nested)));
            assert!(ProjectLock::read(&real_other).is_none());
        }

        // 7. Unrelated projects with resolvable paths still pass and lock normally.
        let check = check_replace_with(Some(&outer), &sibling, &|p| fs::canonicalize(p), &allow_volume).unwrap();
        assert_eq!(check.name, "Sibling");
        drop(check);
        assert_eq!(load_project_dir(&outer).unwrap().name, "Outer");
        assert_eq!(load_project_dir(&inner).unwrap().name, "Inner");
        assert_eq!(load_project_dir(&sibling).unwrap().name, "Sibling");
    }

    #[test]
    fn windows_volume_check_resolves_nested_mount_points_and_refuses_unknown_volumes() {
        const DRIVE_REMOVABLE: u32 = 2;
        const DRIVE_REMOTE: u32 = 4;
        let err = |msg: &str| std::io::Error::other(msg);

        // 1. Ordinary fixed local drive: canonicalize returns \\?\C:\..., GetVolumePathNameW
        //    returns \\?\C:\, normalized to C:\ for GetDriveTypeW
        let queried = Mutex::new(Vec::<String>::new());
        let fixed_ops = WindowsVolumeOps {
            canonicalize: &|_| Ok(PathBuf::from(r"\\?\C:\Users\me\Song.rawdawg")),
            volume_path_name: &|p| {
                assert_eq!(p, Path::new(r"\\?\C:\Users\me\Song.rawdawg"));
                Ok(r"\\?\C:\".into())
            },
            drive_type: &|root| {
                queried.lock().unwrap().push(root.to_owned());
                if root == r"C:\" { WIN_DRIVE_FIXED } else { 0 }
            },
        };
        check_windows_volume(Path::new(r"C:\Users\me\Song.rawdawg"), &fixed_ops).unwrap();
        assert_eq!(*queried.lock().unwrap(), vec![r"C:\"]);

        // 2. Nested removable mount point: GetVolumePathNameW resolves the mount point
        //    (with or without trailing backslash) and GetDriveTypeW queries it (DRIVE_REMOVABLE),
        //    never reconstructing host drive C:\ (DRIVE_FIXED)
        for returned_vol in [r"\\?\C:\Mount\USB\", r"C:\Mount\USB\", r"C:\Mount\USB"] {
            let queried = Mutex::new(Vec::<String>::new());
            let nested_usb = WindowsVolumeOps {
                canonicalize: &|_| Ok(PathBuf::from(r"\\?\C:\Mount\USB\Song.rawdawg")),
                volume_path_name: &|p| {
                    assert_eq!(p, Path::new(r"\\?\C:\Mount\USB\Song.rawdawg"), "full canonical path passed");
                    Ok(returned_vol.into())
                },
                drive_type: &|root| {
                    queried.lock().unwrap().push(root.to_owned());
                    match root {
                        r"C:\" => WIN_DRIVE_FIXED,
                        r"C:\Mount\USB\" => DRIVE_REMOVABLE,
                        _ => 0,
                    }
                },
            };
            let refused = check_windows_volume(Path::new(r"C:\Mount\USB\Song.rawdawg"), &nested_usb).unwrap_err();
            assert!(refused.contains(r"C:\Mount\USB\") && refused.contains("no Recycle Bin"), "{refused}");
            assert_eq!(*queried.lock().unwrap(), vec![r"C:\Mount\USB\"]);
        }

        // 3. Driveless mounted volume (fixed or removable, direct or via symlink) where Windows
        //    DOS canonicalization fails with ERROR_PATH_NOT_FOUND: refused immediately rather
        //    than reconstructing C:\ or admitting a volume `trash` 5.4.0 cannot recycle
        let driveless = WindowsVolumeOps {
            canonicalize: &|_| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            volume_path_name: &|_| panic!("must refuse when canonicalize fails"),
            drive_type: &|_| panic!("must not query drive_type when canonicalize fails"),
        };
        for p in [r"C:\Mount\USB\Song.rawdawg", r"C:\Mount\Data\Song.rawdawg", r"C:\Link\Song.rawdawg"] {
            let refused = check_windows_volume(Path::new(p), &driveless).unwrap_err();
            assert!(refused.contains("Could not identify"), "{p}: {refused}");
        }

        // 4. Volume cannot be identified: GetVolumePathNameW fails or returns empty — refused
        //    rather than reconstructing C:\ from the path
        let vpn_fails = WindowsVolumeOps {
            canonicalize: &|_| Ok(PathBuf::from(r"\\?\C:\Mount\USB\Song.rawdawg")),
            volume_path_name: &|_| Err(err("GetVolumePathNameW failed")),
            drive_type: &|_| panic!("must not query drive_type when volume is unknown"),
        };
        let refused = check_windows_volume(Path::new(r"C:\Mount\USB\Song.rawdawg"), &vpn_fails).unwrap_err();
        assert!(refused.contains("Could not identify"), "{refused}");

        let vpn_empty = WindowsVolumeOps { volume_path_name: &|_| Ok(String::new()), ..vpn_fails };
        assert!(check_windows_volume(Path::new(r"C:\Mount\USB\Song.rawdawg"), &vpn_empty).unwrap_err().contains("Could not identify"));

        // 5. Network / UNC paths (unreachable plain UNC, canonicalized verbatim UNC from a mapped
        //    drive, or returned by GetVolumePathNameW / DRIVE_REMOTE): refused
        let unreachable_unc = WindowsVolumeOps {
            canonicalize: &|_| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            volume_path_name: &|_| panic!("UNC rejected before GetVolumePathNameW"),
            drive_type: &|_| DRIVE_REMOTE,
        };
        assert!(check_windows_volume(Path::new(r"\\server\share\Song.rawdawg"), &unreachable_unc).unwrap_err().contains("network location"));
        for unc in [r"\\?\UNC\server\share\Song.rawdawg", r"\\?\unc\server\share\Song.rawdawg"] {
            let mapped_unc = WindowsVolumeOps {
                canonicalize: &|_| Ok(PathBuf::from(unc)),
                volume_path_name: &|_| panic!("UNC rejected before GetVolumePathNameW"),
                drive_type: &|_| DRIVE_REMOTE,
            };
            let refused = check_windows_volume(Path::new(r"Z:\Song.rawdawg"), &mapped_unc).unwrap_err();
            assert!(refused.contains("network location"), "{unc}: {refused}");
        }
        let vpn_unc =
            WindowsVolumeOps { canonicalize: &|_| Ok(PathBuf::from(r"\\?\Z:\Song.rawdawg")), volume_path_name: &|_| Ok(r"\\server\share\".into()), drive_type: &|_| DRIVE_REMOTE };
        assert!(check_windows_volume(Path::new(r"Z:\Song.rawdawg"), &vpn_unc).unwrap_err().contains("network location"));
        let remote_drive =
            WindowsVolumeOps { canonicalize: &|_| Ok(PathBuf::from(r"\\?\Z:\Song.rawdawg")), volume_path_name: &|_| Ok(r"\\?\Z:\".into()), drive_type: &|_| DRIVE_REMOTE };
        assert!(check_windows_volume(Path::new(r"Z:\Song.rawdawg"), &remote_drive).unwrap_err().contains("no Recycle Bin"));

        // 6. Normalization preserves long mount paths (>= 260) and Volume GUID roots
        let usb_guid = r"\\?\Volume{22222222-2222-2222-2222-222222222222}\";
        let long_mount = format!(r"\\?\C:\{}\", "a".repeat(260));
        assert_eq!(normalize_windows_volume_root(&long_mount), long_mount.as_str());
        assert_eq!(normalize_windows_volume_root(usb_guid), usb_guid);
        assert_eq!(normalize_windows_volume_root(r"\\?\C:\Mount\USB\"), r"C:\Mount\USB\");
    }

    #[cfg(windows)]
    #[test]
    fn windows_volume_has_trash_accepts_temp_fixed_drive_and_refuses_unc_and_empty_path() {
        let root = tmp("win-volume");
        volume_has_trash(&root).expect("temp directory sits on a fixed drive");
        let unc = volume_has_trash(Path::new(r"\\localhost\rawdawg-no-such-share\Song.rawdawg")).unwrap_err();
        assert!(unc.contains("network location"), "{unc}");
        assert!(volume_has_trash(Path::new("")).is_err());
    }

    /// A trash that moves the folder into its bin but cannot confirm that on disk.
    struct Unconfirmed(PathBuf);

    impl Trash for Unconfirmed {
        fn trash(&self, path: &Path) -> Result<(), TrashFailure> {
            fs::create_dir_all(&self.0).unwrap();
            let to = self.0.join(path.file_name().unwrap());
            fs::rename(path, &to).unwrap();
            Err(TrashFailure { why: "not confirmed on disk (test)".into(), moved_to: Some(to) })
        }
    }

    #[test]
    fn a_save_as_says_where_the_old_project_is_when_its_trash_could_not_confirm_the_move() {
        let root = tmp("unconfirmed-trash");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let t = Unconfirmed(root.join("bin"));
        let Saved { lock: _lock, old } = save(None, &song, &project("New"), Some(check_replace(None, &song).unwrap()), &t).unwrap();
        let Some(Disposal::Unconfirmed { path, why }) = old else { panic!("{old:?}") };
        assert_eq!(path, root.join("bin/Song (replaced).rawdawg"), "where it is, not where it was");
        assert!(why.contains("not confirmed"), "{why}");
        assert_eq!(load_project_dir(&path).unwrap().name, "Old");
        assert_eq!(load_project_dir(&song).unwrap().name, "New");
    }

    #[test]
    fn a_save_as_inside_the_project_being_saved_is_refused() {
        let root = tmp("inside-source");
        let src = root.join("Song.rawdawg");
        save_project_dir(&src, &project("Song")).unwrap();
        let r = crate::persist::save_as_locked(Some(&src), &src.join("Inner.rawdawg"), &project("Song"));
        assert!(matches!(&r, Err(PersistError::Replace(m)) if m.contains("inside the project being saved")), "{:?}", r.as_ref().err());
        assert!(!src.join("Inner.rawdawg").exists());
        // (also through a folder not there yet)
        assert!(crate::persist::save_as_locked(Some(&src), &src.join("mixes").join("Inner.rawdawg"), &project("Song")).is_err());
        assert!(!src.join("mixes").exists());
    }

    #[test]
    fn a_sample_the_open_project_lacks_is_kept_from_the_project_it_replaces() {
        let root = tmp("fill-from-target");
        let (song, _) = with_sample(&root, "Song");
        // the open project refers to the same sample, but its file is missing (it plays a stand-in)
        let (src, p) = with_sample(&root, "Source");
        fs::remove_file(src.join(sample_rel())).unwrap();
        let Replaced { lock: _lock, old } = replace_with(Some(&src), check_replace(Some(&src), &song).unwrap(), &p).unwrap();
        assert_eq!(fs::read(song.join(sample_rel())).unwrap(), SAMPLE, "the only good copy is kept in the new project");
        outcome(old.trash(&bin(&root))).unwrap();
        assert_eq!(fs::read(song.join(sample_rel())).unwrap(), SAMPLE);
    }

    /// A trash whose implementation panics.
    struct Panicking;

    impl Trash for Panicking {
        fn trash(&self, _: &Path) -> Result<(), TrashFailure> {
            panic!("a trash that panics (test)")
        }
    }

    #[test]
    fn a_trash_that_panics_keeps_the_old_project_and_the_save() {
        let root = tmp("panicking-trash");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let Saved { lock: _lock, old } = save(None, &song, &project("New"), Some(check_replace(None, &song).unwrap()), &Panicking).unwrap();
        let Some(Disposal::Kept { path, why }) = old else { panic!("{old:?}") };
        assert!(why.contains("failed unexpectedly"), "{why}");
        assert_eq!(load_project_dir(&path).unwrap().name, "Old", "kept, and where it is is said");
        assert_eq!(load_project_dir(&song).unwrap().name, "New");
    }

    #[test]
    fn another_machines_running_save_is_not_a_leftover() {
        let root = tmp("leftovers-other-machine");
        let folder = left(&root, SAVING, "Theirs");
        // its own lock record names a running rawDAWg on another machine sharing the drive
        let theirs = LockInfo { pid: 4242, host: "another-machine".into(), acquired_unix_ms: crate::lock::now_ms() };
        fs::write(folder.join(crate::lock::LOCK_FILE), serde_json::to_vec(&theirs).unwrap()).unwrap();
        assert!(leftovers(&root).is_empty());
        // that one ended long ago (its record stale): a leftover
        let old = LockInfo { acquired_unix_ms: 1000, ..theirs };
        fs::write(folder.join(crate::lock::LOCK_FILE), serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(leftovers(&root).len(), 1);
    }
}
