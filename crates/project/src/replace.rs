//! Save As over an existing project, after the user confirmed it (PROJECT_FORMAT.md: "Save As
//! handles collisions with explicit confirmation; never overwrite project blindly"; ADR 0009).
//!
//! Only a readable rawDAWg project that is not the open one, not nested with it and not open in
//! another running rawDAWg is replaced. The new project is written beside it first and checked;
//! the old folder is then moved aside and the new one moved in with two renames in the same
//! parent folder, rolled back if the second fails. The old folder goes to the OS trash
//! afterwards (`trash_replaced`, off the UI thread), never deleted outright: on a drive without a
//! trash the replace is refused before anything is written (`volume_has_trash`).

use crate::lock::{LockInfo, ProjectLock};
use crate::model::Project;
use crate::persist::{PROJECT_FILE, PersistError, SaveTarget, classify_save_target, load_project_dir, recovery_candidates, save_as};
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
    /// Held for its `Drop`: released when the replace is done or given up.
    _lock: ProjectLock,
}

/// What may change on disk while the question is open.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fingerprint {
    manifest: Option<(u64, Option<std::time::SystemTime>)>,
    autosaves: Vec<PathBuf>,
}

fn fingerprint(dir: &Path) -> Fingerprint {
    let manifest = fs::metadata(dir.join(PROJECT_FILE)).ok().map(|m| (m.len(), m.modified().ok()));
    let mut autosaves: Vec<PathBuf> = fs::read_dir(dir.join(crate::persist::AUTOSAVE_DIR)).into_iter().flatten().flatten().map(|e| e.path()).collect();
    autosaves.sort();
    Fingerprint { manifest, autosaves }
}

fn same_place(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn nested(a: &Path, b: &Path) -> bool {
    let (Ok(a), Ok(b)) = (fs::canonicalize(a), fs::canonicalize(b)) else { return false };
    a.starts_with(&b) || b.starts_with(&a)
}

/// Whether `dst` may be replaced by the project open from `src` (None: never saved). Takes the
/// target's lock on success; the confirmation keeps it.
pub fn check_replace(src: Option<&Path>, dst: &Path) -> Result<ReplaceCheck, ReplaceRefusal> {
    if classify_save_target(dst) != SaveTarget::Project {
        return Err(ReplaceRefusal::NotAProject(dst.to_path_buf()));
    }
    if let Some(src) = src {
        if same_place(src, dst) {
            return Err(ReplaceRefusal::IsOpenProject);
        }
        if nested(src, dst) {
            return Err(ReplaceRefusal::Nested);
        }
    }
    let project = load_project_dir(dst).map_err(|e| ReplaceRefusal::Unreadable(dst.to_path_buf(), e.to_string()))?;
    volume_has_trash(dst).map_err(ReplaceRefusal::NoTrash)?;
    let lock = ProjectLock::acquire(dst, false).map_err(|e| match e {
        crate::lock::LockError::Held(info) => ReplaceRefusal::OpenElsewhere(info),
        crate::lock::LockError::Io(e) => ReplaceRefusal::LockFailed(e),
    })?;
    let saved_unix_ms =
        fs::metadata(dst.join(PROJECT_FILE)).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64);
    Ok(ReplaceCheck {
        target: dst.to_path_buf(),
        name: project.name.clone(),
        saved_unix_ms,
        samples: project.assets.len(),
        unsaved_autosaves: recovery_candidates(dst).len(),
        fingerprint: fingerprint(dst),
        _lock: lock,
    })
}

impl ReplaceCheck {
    /// Whether the project is still as it was when the question was asked.
    pub fn still_current(&self) -> bool {
        classify_save_target(&self.target) == SaveTarget::Project && fingerprint(&self.target) == self.fingerprint
    }
}

/// Whether a replaced project can go to the OS trash on the drive of `path`. Windows recycles
/// only on fixed local drives (elsewhere the shell deletes for good), so others are refused.
pub fn volume_has_trash(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::path::{Component, Prefix};
        let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let root = match abs.components().next() {
            Some(Component::Prefix(p)) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => format!("{}:\\", d as char),
                _ => return Err("This is a network location, which has no Recycle Bin: the old project could not be kept there".into()),
            },
            _ => return Err("This drive has no Recycle Bin: the old project could not be kept there".into()),
        };
        let wide: Vec<u16> = std::ffi::OsStr::new(&root).encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 root path that outlives the call;
        // GetDriveTypeW only reads it.
        let kind = unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(wide.as_ptr()) };
        if kind != windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED {
            return Err(format!("Drive {root} has no Recycle Bin (removable or network drive): the old project could not be kept there"));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        // the freedesktop trash: the drive's own trash folder, else the home trash
        let _ = path;
        Ok(())
    }
}

/// Moves a folder to the OS trash.
pub trait Trash: Send + Sync {
    fn trash(&self, path: &Path) -> Result<(), String>;
}

/// The operating system's trash (Recycle Bin on Windows, the freedesktop trash on Ubuntu).
pub struct SystemTrash;

impl Trash for SystemTrash {
    fn trash(&self, path: &Path) -> Result<(), String> {
        trash::delete(path).map_err(|e| e.to_string())
    }
}

/// A step of `replace_with` (tests make each one fail in turn).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Copy,
    Verify,
    MoveOldAside,
    MoveNewIn,
}

const SAVING: &str = ".saving-";
const REPLACED: &str = ".replaced-";

/// `.<name>.saving-<pid>-<unix ms>-<id>` beside `dst`: the leftover rules read pid and time back.
fn sibling(dst: &Path, kind: &str) -> PathBuf {
    let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let id = uuid::Uuid::new_v4().simple().to_string();
    dst.with_file_name(format!(".{name}{kind}{}-{}-{}", std::process::id(), crate::lock::now_ms(), &id[..8]))
}

/// Replace the project at `check.target` with `p` (open from `src`). Returns where the old
/// project was moved (hand it to `trash_replaced`). On any error the old project is where it was.
pub fn replace_with(src: Option<&Path>, check: ReplaceCheck, p: &Project) -> Result<PathBuf, PersistError> {
    replace_with_failing(src, check, p, None)
}

fn injected(step: Step, fail: Option<Step>) -> std::io::Result<()> {
    if fail == Some(step) { Err(std::io::Error::other(format!("injected failure at {step:?}"))) } else { Ok(()) }
}

pub(crate) fn replace_with_failing(src: Option<&Path>, check: ReplaceCheck, p: &Project, fail: Option<Step>) -> Result<PathBuf, PersistError> {
    let dst = check.target.clone();
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| PersistError::Io { path, source }
    };
    let tmp = sibling(&dst, SAVING);
    // 1. the whole new project beside the old one
    if let Err(e) = save_as(src, &tmp, p).and_then(|()| injected(Step::Copy, fail).map_err(io(&tmp))) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    // 2. it reads back
    if let Err(e) = load_project_dir(&tmp).map(|_| ()).and_then(|()| injected(Step::Verify, fail).map_err(io(&tmp))) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    // the old project's lock goes with it (its file would move aside with the folder)
    drop(check);
    // 3. the old project aside (same parent folder: a rename, never a copy)
    let old = sibling(&dst, REPLACED);
    if let Err(e) = injected(Step::MoveOldAside, fail).and_then(|()| fs::rename(&dst, &old)) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(PersistError::Io { path: dst, source: e });
    }
    // 4. the new one in its place, or the old one back
    if let Err(e) = injected(Step::MoveNewIn, fail).and_then(|()| fs::rename(&tmp, &dst)) {
        return Err(match fs::rename(&old, &dst) {
            Ok(()) => {
                let _ = fs::remove_dir_all(&tmp);
                PersistError::Io { path: dst, source: e }
            }
            Err(back) => PersistError::Replace(format!(
                "could not move the new project into {} ({e}) nor the old one back ({back}): the old project is in {}, the new one in {}",
                dst.display(),
                old.display(),
                tmp.display()
            )),
        });
    }
    Ok(old)
}

/// Whether `path` is a folder `replace_with` moved aside (`trash_replaced` touches nothing else).
pub fn is_replaced_folder(path: &Path) -> bool {
    leftover(path).is_some_and(|(kind, _)| kind == REPLACED)
}

/// A leftover's kind and the lock-like stamp of the process that made it.
fn leftover(path: &Path) -> Option<(&'static str, LockInfo)> {
    let name = path.file_name()?.to_str()?;
    let rest = name.strip_prefix('.')?;
    let (kind, at) = [SAVING, REPLACED].into_iter().find_map(|k| rest.rfind(k).map(|i| (k, i)))?;
    if !rest[..at].ends_with(".rawdawg") {
        return None;
    }
    let mut parts = rest[at + kind.len()..].splitn(3, '-');
    let pid = parts.next()?.parse().ok()?;
    let ms = parts.next()?.parse().ok()?;
    parts.next().filter(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))?;
    Some((kind, LockInfo { pid, host: crate::lock::hostname(), acquired_unix_ms: ms }))
}

/// Move a project `replace_with` set aside to the trash.
pub fn trash_replaced(trash: &dyn Trash, old: &Path) -> Result<(), String> {
    if !is_replaced_folder(old) {
        return Err(format!("{} is not a replaced project", old.display()));
    }
    trash.trash(old)
}

/// Tidy what an interrupted replace left in `parent` (a crash between its steps): unfinished
/// new copies are removed, old projects moved aside go to the trash. Leftovers of a rawDAWg
/// still running are left alone, and so is `skip` (one the caller just tried). Returns what
/// could not be tidied.
pub fn clean_leftovers(parent: &Path, trash: &dyn Trash, skip: Option<&Path>) -> Vec<String> {
    let mut problems = Vec::new();
    for e in fs::read_dir(parent).into_iter().flatten().flatten() {
        let path = e.path();
        if skip == Some(path.as_path()) {
            continue;
        }
        let Some((kind, made_by)) = leftover(&path) else { continue };
        if !path.is_dir() || crate::lock::is_live(&made_by) && made_by.pid != std::process::id() {
            continue;
        }
        let done = if kind == SAVING { fs::remove_dir_all(&path).map_err(|e| e.to_string()) } else { trash.trash(&path) };
        if let Err(e) = done {
            problems.push(format!("{}: {e}", path.display()));
        }
    }
    problems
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
        fn trash(&self, path: &Path) -> Result<(), String> {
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

    fn manifest(dir: &Path) -> Vec<u8> {
        fs::read(dir.join(PROJECT_FILE)).unwrap()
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
    fn replacing_swaps_the_folders_and_trashes_the_old_one() {
        let root = tmp("swap");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old song")).unwrap();
        fs::write(song.join("notes.txt"), "the old project's").unwrap();
        let src = root.join("Current.rawdawg");
        let current = project("Current");
        save_project_dir(&src, &current).unwrap();
        let check = check_replace(Some(&src), &song).unwrap();
        let old = replace_with(Some(&src), check, &current).unwrap();
        assert_eq!(load_project_dir(&song).unwrap().name, "Current", "the new project is in place");
        assert!(!song.join("notes.txt").exists());
        assert!(is_replaced_folder(&old) && old.parent() == song.parent());
        assert_eq!(fs::read_to_string(old.join("notes.txt")).unwrap(), "the old project's", "kept until trashed");
        assert!(crate::lock::ProjectLock::read(&song).is_none(), "no stale lock left in the new project");
        assert!(src.join(PROJECT_FILE).is_file(), "the source is untouched");
        let trash = TestTrash { bin: root.join("bin"), refuse: false, got: Mutex::new(vec![]) };
        trash_replaced(&trash, &old).unwrap();
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(trash.got.lock().unwrap()[0].join("notes.txt")).unwrap(), "the old project's");
        // nothing else is ever trashed through this
        assert!(trash_replaced(&trash, &song).is_err());
        assert!(song.join(PROJECT_FILE).is_file());
        // a refusing trash keeps the folder and says so
        let again = check_replace(Some(&src), &song).unwrap();
        let old2 = replace_with(Some(&src), again, &current).unwrap();
        let refusing = TestTrash { bin: root.join("bin2"), refuse: true, got: Mutex::new(vec![]) };
        assert!(trash_replaced(&refusing, &old2).is_err());
        assert!(old2.join(PROJECT_FILE).is_file(), "never deleted outright");
    }

    #[test]
    fn a_failure_at_any_step_leaves_the_old_project_as_it_was() {
        for step in [Step::Copy, Step::Verify, Step::MoveOldAside, Step::MoveNewIn] {
            let root = tmp(&format!("fail-{step:?}"));
            let song = root.join("Song.rawdawg");
            save_project_dir(&song, &project("Old song")).unwrap();
            fs::write(song.join("notes.txt"), "keep").unwrap();
            let before = manifest(&song);
            let check = check_replace(None, &song).unwrap();
            let r = replace_with_failing(None, check, &project("New"), Some(step));
            assert!(r.is_err(), "{step:?} reports the failure");
            assert_eq!(manifest(&song), before, "{step:?}: the old project.json is byte for byte the same");
            assert_eq!(fs::read_to_string(song.join("notes.txt")).unwrap(), "keep", "{step:?}");
            let names: Vec<String> = fs::read_dir(&root).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            assert_eq!(names, vec!["Song.rawdawg".to_owned()], "{step:?}: nothing left beside it");
        }
    }

    #[test]
    fn leftovers_of_an_interrupted_replace_are_tidied_unless_their_process_runs() {
        let root = tmp("leftovers");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Song")).unwrap();
        // an ended process's unfinished copy and moved-aside project
        let saving = root.join(".Song.rawdawg.saving-999999999-1000-0123abcd");
        let replaced = root.join(".Song.rawdawg.replaced-999999999-1000-89abcdef");
        save_project_dir(&saving, &project("half")).unwrap();
        save_project_dir(&replaced, &project("old")).unwrap();
        // a running process's leftovers, and look-alikes that are not ours
        let mut child = std::process::Command::new(if cfg!(windows) { "ping" } else { "sleep" })
            .args(if cfg!(windows) { vec!["-n", "60", "127.0.0.1"] } else { vec!["60"] })
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let live = root.join(format!(".Song.rawdawg.saving-{}-{}-fedcba98", child.id(), crate::lock::now_ms()));
        fs::create_dir_all(&live).unwrap();
        let foreign = [root.join(".notes.replaced-1-1000-0123abcd"), root.join(".Song.rawdawg.replaced-1-1000-xyz"), root.join("Song.rawdawg.replaced-1-1000-0123abcd")];
        for f in &foreign {
            fs::create_dir_all(f).unwrap();
        }
        let trash = TestTrash { bin: root.join("bin"), refuse: false, got: Mutex::new(vec![]) };
        let problems = clean_leftovers(&root, &trash, None);
        let _ = child.kill();
        let _ = child.wait();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(!saving.exists(), "an unfinished copy is removed");
        assert!(!replaced.exists() && trash.got.lock().unwrap().len() == 1, "a moved-aside project goes to the trash");
        assert!(live.exists(), "a running rawDAWg's replace is left alone");
        assert!(foreign.iter().all(|f| f.exists()), "look-alikes are not touched");
        assert!(song.join(PROJECT_FILE).is_file());
    }
}
