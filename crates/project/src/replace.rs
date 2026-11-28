//! Save As over an existing project, after the user confirmed it (PROJECT_FORMAT.md: "Save As
//! handles collisions with explicit confirmation; never overwrite project blindly"; ADR 0009).
//!
//! Only a readable rawDAWg project that is not the open one, not nested with it and not open in
//! another running rawDAWg is replaced; its lock is held from the question to the swap. The new
//! project is written beside it, locked and checked; the target is checked again (the commit
//! point), a journal is written, and two renames in the same parent folder swap them, rolled back
//! if the second fails. Recovery after a crash reads the journal (`clean_leftovers`). The old
//! folder goes to the OS trash afterwards (`trash_replaced`, off the UI thread), never deleted
//! outright: on a drive without a trash the replace is refused before anything is written
//! (`volume_has_trash`).

use crate::lock::{LockInfo, ProjectLock};
use crate::model::Project;
use crate::persist::{PROJECT_FILE, PersistError, SaveTarget, classify_save_target, load_project_dir, recovery_candidates, save_as_locked};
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
    /// Held from the question to the swap: released when the replace is done or given up.
    lock: ProjectLock,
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
        lock,
    })
}

impl ReplaceCheck {
    /// Whether the project is still as it was when the question was asked.
    /// Whether the project is still as it was when the question was asked, and still ours (no
    /// other rawDAWg took its lock over).
    pub fn still_current(&self) -> bool {
        classify_save_target(&self.target) == SaveTarget::Project
            && fingerprint(&self.target) == self.fingerprint
            && ProjectLock::read(&self.target).as_ref() == Some(&self.lock.info)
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
    Journal,
    MoveOldAside,
    MoveNewIn,
}

const SAVING: &str = ".saving-";
const REPLACED: &str = ".replaced-";
/// The journal: written once the new copy is verified, removed once it is in place.
const JOURNAL: &str = ".replace-";
const JOURNAL_SUFFIX: &str = ".json";

/// One replace's siblings of `dst`, sharing a transaction id `<pid>-<unix ms>-<id>`:
/// `.<name>.saving-<tx>` (the new copy), `.<name>.replaced-<tx>` (the old project moved aside)
/// and `.<name>.replace-<tx>.json` (the journal). Recovery groups them by that id.
struct Tx {
    saving: PathBuf,
    replaced: PathBuf,
    journal: PathBuf,
}

impl Tx {
    fn new(dst: &Path) -> Self {
        let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let tx = format!("{}-{}-{}", std::process::id(), crate::lock::now_ms(), &id[..8]);
        let at = |kind: &str, suffix: &str| dst.with_file_name(format!(".{name}{kind}{tx}{suffix}"));
        Self { saving: at(SAVING, ""), replaced: at(REPLACED, ""), journal: at(JOURNAL, JOURNAL_SUFFIX) }
    }
}

/// A replace that went through: where the old project was moved (hand it to `trash_replaced`)
/// and the lock on the new project, held from before it moved into place.
pub struct Replaced {
    pub old: PathBuf,
    pub lock: ProjectLock,
}

/// Replace the project at `check.target` with `p` (open from `src`). On any error the old
/// project is where it was; `PersistError::ReplaceTargetChanged` means the project changed (or
/// its lock was taken) after the question: ask again.
pub fn replace_with(src: Option<&Path>, check: ReplaceCheck, p: &Project) -> Result<Replaced, PersistError> {
    replace_with_failing(src, check, p, None)
}

fn injected(step: Step, fail: Option<Step>) -> std::io::Result<()> {
    if fail == Some(step) { Err(std::io::Error::other(format!("injected failure at {step:?}"))) } else { Ok(()) }
}

/// Write the journal durably (it is what recovery trusts).
fn write_journal(path: &Path, dst: &Path) -> std::io::Result<()> {
    let target = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut f = fs::File::create(path)?;
    std::io::Write::write_all(&mut f, serde_json::json!({ "target": target, "verified": true }).to_string().as_bytes())?;
    f.sync_all()?;
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(d) = fs::File::open(parent)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

pub(crate) fn replace_with_failing(src: Option<&Path>, mut check: ReplaceCheck, p: &Project, fail: Option<Step>) -> Result<Replaced, PersistError> {
    let dst = check.target.clone();
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| PersistError::Io { path, source }
    };
    let tx = Tx::new(&dst);
    // our own staging copy (the source still holds everything in it): removed on failure
    let give_up = |tx: &Tx| {
        let _ = fs::remove_file(&tx.journal);
        let _ = fs::remove_dir_all(&tx.saving);
    };
    // 1. the whole new project beside the old one, locked before its manifest exists
    let mut new_lock = match save_as_locked(src, &tx.saving, p).and_then(|l| injected(Step::Copy, fail).map(|()| l).map_err(io(&tx.saving))) {
        Ok(l) => l,
        Err(e) => {
            give_up(&tx);
            return Err(e);
        }
    };
    // 2. it reads back
    if let Err(e) = load_project_dir(&tx.saving).map(|_| ()).and_then(|()| injected(Step::Verify, fail).map_err(io(&tx.saving))) {
        drop(new_lock);
        give_up(&tx);
        return Err(e);
    }
    // the commit point: the project the user agreed to replace, still as it was and still ours
    if !check.still_current() {
        drop(new_lock);
        give_up(&tx);
        return Err(PersistError::ReplaceTargetChanged(dst));
    }
    // from here recovery may finish the swap with the verified copy
    if let Err(e) = injected(Step::Journal, fail).and_then(|()| write_journal(&tx.journal, &dst)) {
        drop(new_lock);
        give_up(&tx);
        return Err(PersistError::Io { path: tx.journal.clone(), source: e });
    }
    // 3. the old project aside (same parent folder: a rename, never a copy), its lock with it
    if let Err(e) = injected(Step::MoveOldAside, fail).and_then(|()| fs::rename(&dst, &tx.replaced)) {
        drop(new_lock);
        give_up(&tx);
        return Err(PersistError::Io { path: dst, source: e });
    }
    check.lock.moved_to(&tx.replaced);
    // 4. the new one in its place (already locked by us), or the old one back
    if let Err(e) = injected(Step::MoveNewIn, fail).and_then(|()| fs::rename(&tx.saving, &dst)) {
        return Err(match fs::rename(&tx.replaced, &dst) {
            Ok(()) => {
                check.lock.moved_to(&dst);
                drop(new_lock);
                give_up(&tx);
                PersistError::Io { path: dst, source: e }
            }
            // both kept, and the journal: the next tidy-up finishes the swap
            Err(back) => PersistError::Replace(format!(
                "could not move the new project into {} ({e}) nor the old one back ({back}): the old project is in {}, the new one in {}",
                dst.display(),
                tx.replaced.display(),
                tx.saving.display()
            )),
        });
    }
    new_lock.moved_to(&dst);
    let _ = fs::remove_file(&tx.journal);
    // the old project's lock goes with it (released in the folder moved aside)
    drop(check);
    Ok(Replaced { old: tx.replaced, lock: new_lock })
}

/// Whether `path` is a folder `replace_with` moved aside (`trash_replaced` touches nothing else).
pub fn is_replaced_folder(path: &Path) -> bool {
    leftover(path).is_some_and(|l| l.kind == REPLACED)
}

/// A replace sibling: its kind, the project it belongs to, its transaction and who made it.
struct Leftover {
    kind: &'static str,
    target: String,
    tx: String,
    made_by: LockInfo,
}

fn leftover(path: &Path) -> Option<Leftover> {
    let name = path.file_name()?.to_str()?;
    let rest = name.strip_prefix('.')?;
    let (kind, at) = [SAVING, REPLACED, JOURNAL].into_iter().find_map(|k| rest.rfind(k).map(|i| (k, i)))?;
    let target = &rest[..at];
    if !target.ends_with(".rawdawg") {
        return None;
    }
    let tx = &rest[at + kind.len()..];
    let tx = if kind == JOURNAL { tx.strip_suffix(JOURNAL_SUFFIX)? } else { tx };
    let mut parts = tx.splitn(3, '-');
    let pid = parts.next()?.parse().ok()?;
    let ms = parts.next()?.parse().ok()?;
    parts.next().filter(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))?;
    Some(Leftover { kind, target: target.to_owned(), tx: tx.to_owned(), made_by: LockInfo { pid, host: crate::lock::hostname(), acquired_unix_ms: ms } })
}

/// Move a project `replace_with` set aside to the trash.
pub fn trash_replaced(trash: &dyn Trash, old: &Path) -> Result<(), String> {
    if !is_replaced_folder(old) {
        return Err(format!("{} is not a replaced project", old.display()));
    }
    trash.trash(old)
}

/// One interrupted replace's siblings (kind, path) and who made them.
type Transaction = (LockInfo, Vec<(&'static str, PathBuf)>);

/// Finish what an interrupted replace left in `parent` (a crash or power loss between its
/// steps), one transaction at a time, never deleting a project:
///
/// - the project's folder is missing and the old one was moved aside: if the journal says the
///   new copy was verified, that copy is moved into place (the swap is finished) and the old one
///   goes to the trash; otherwise the old one is moved back and the copy goes to the trash;
/// - the project is in place, the old one is aside and no copy is left: the swap was done, the
///   old one goes to the trash;
/// - the project is in place and only a copy is left: the swap never began, the copy goes to the
///   trash (it may hold work: it is not deleted);
/// - anything else (the project in place *and* both siblings) is left alone and reported.
///
/// Transactions of a rawDAWg still running are left alone, and so is the one holding `skip` (the
/// caller just tried it). Returns what could not be tidied.
pub fn clean_leftovers(parent: &Path, trash: &dyn Trash, skip: Option<&Path>) -> Vec<String> {
    let mut groups: std::collections::BTreeMap<(String, String), Transaction> = std::collections::BTreeMap::new();
    for e in fs::read_dir(parent).into_iter().flatten().flatten() {
        let path = e.path();
        if let Some(l) = leftover(&path) {
            groups.entry((l.target, l.tx)).or_insert_with(|| (l.made_by, Vec::new())).1.push((l.kind, path));
        }
    }
    let mut problems = Vec::new();
    for ((target, _), (made_by, members)) in groups {
        if crate::lock::is_live(&made_by) && made_by.pid != std::process::id() {
            continue;
        }
        if members.iter().any(|(_, p)| Some(p.as_path()) == skip) {
            continue;
        }
        let find = |kind: &str| members.iter().find(|(k, p)| *k == kind && (kind == JOURNAL || p.is_dir())).map(|(_, p)| p.clone());
        let (saving, replaced, journal) = (find(SAVING), find(REPLACED), find(JOURNAL));
        let dst = parent.join(&target);
        let in_place = fs::symlink_metadata(&dst).is_ok();
        let mut step = |what: Result<(), String>, p: &Path| {
            if let Err(e) = what {
                problems.push(format!("{}: {e}", p.display()));
                false
            } else {
                true
            }
        };
        let done = match (in_place, &saving, &replaced) {
            // interrupted between the two renames: finish with the verified copy, or undo
            (false, Some(s), Some(r)) if journal.is_some() => step(fs::rename(s, &dst).map_err(|e| e.to_string()), s) && step(trash.trash(r), r),
            (false, s, Some(r)) => step(fs::rename(r, &dst).map_err(|e| e.to_string()), r) && s.as_ref().is_none_or(|s| step(trash.trash(s), s)),
            // done: the old project is left to throw away
            (true, None, Some(r)) => step(trash.trash(r), r),
            // never swapped: a copy (maybe of work saved nowhere else) to the trash
            (true, Some(s), None) => step(trash.trash(s), s),
            (_, None, None) => true,
            _ => {
                problems.push(format!("{}: an interrupted replace left both the new and the old project beside it; check them by hand", dst.display()));
                false
            }
        };
        if done && let Some(j) = &journal {
            let _ = fs::remove_file(j);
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
    fn replacing_swaps_the_folders_hands_the_lock_over_and_trashes_the_old_one() {
        let root = tmp("swap");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old song")).unwrap();
        fs::write(song.join("notes.txt"), "the old project's").unwrap();
        let src = root.join("Current.rawdawg");
        let current = project("Current");
        save_project_dir(&src, &current).unwrap();
        let check = check_replace(Some(&src), &song).unwrap();
        let Replaced { old, lock } = replace_with(Some(&src), check, &current).unwrap();
        assert_eq!(load_project_dir(&song).unwrap().name, "Current", "the new project is in place");
        assert!(!song.join("notes.txt").exists());
        assert!(is_replaced_folder(&old) && old.parent() == song.parent());
        assert_eq!(fs::read_to_string(old.join("notes.txt")).unwrap(), "the old project's", "kept until trashed");
        // the new project arrived locked by us, and the lock we hold is that one
        assert_eq!(ProjectLock::read(&song).as_ref(), Some(&lock.info), "locked from before it moved in");
        assert!(ProjectLock::read(&old).is_none(), "the old project's lock was let go");
        assert!(!root.read_dir().unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains(".replace-")), "no journal left");
        drop(lock);
        assert!(ProjectLock::read(&song).is_none(), "released with it");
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
        let old2 = replace_with(Some(&src), again, &current).unwrap().old;
        let refusing = TestTrash { bin: root.join("bin2"), refuse: true, got: Mutex::new(vec![]) };
        assert!(trash_replaced(&refusing, &old2).is_err());
        assert!(old2.join(PROJECT_FILE).is_file(), "never deleted outright");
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
        let names: Vec<String> = fs::read_dir(&root).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["Song.rawdawg".to_owned()], "nothing left beside it");
    }

    #[test]
    fn a_failure_at_any_step_leaves_the_old_project_as_it_was() {
        for step in [Step::Copy, Step::Verify, Step::Journal, Step::MoveOldAside, Step::MoveNewIn] {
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
            assert!(ProjectLock::read(&song).is_none(), "{step:?}: its lock let go");
            let names: Vec<String> = fs::read_dir(&root).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            assert_eq!(names, vec!["Song.rawdawg".to_owned()], "{step:?}: nothing left beside it");
        }
    }

    /// The siblings an interrupted replace of `root/Song.rawdawg` by an ended process leaves.
    fn interrupted(root: &Path, tx: &str, target: bool, saving: bool, replaced: bool, journal: bool) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let song = root.join("Song.rawdawg");
        let s = root.join(format!(".Song.rawdawg.saving-{tx}"));
        let r = root.join(format!(".Song.rawdawg.replaced-{tx}"));
        let j = root.join(format!(".Song.rawdawg.replace-{tx}.json"));
        if target {
            save_project_dir(&song, &project("In place")).unwrap();
        }
        if saving {
            save_project_dir(&s, &project("New work")).unwrap();
        }
        if replaced {
            save_project_dir(&r, &project("Old")).unwrap();
        }
        if journal {
            write_journal(&j, &song).unwrap();
        }
        (song, s, r, j)
    }

    fn names(root: &Path) -> Vec<String> {
        let mut n: Vec<String> = fs::read_dir(root).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != "bin").collect();
        n.sort();
        n
    }

    #[test]
    fn recovery_finishes_a_verified_swap_and_undoes_an_unverified_one_never_deleting_a_project() {
        let dead = "999999999-1000-0123abcd";
        let trash = |root: &Path| TestTrash { bin: root.join("bin"), refuse: false, got: Mutex::new(vec![]) };
        // stopped between the renames, the copy verified (journal): the swap is finished
        let root = tmp("recover-forward");
        let (song, ..) = interrupted(&root, dead, false, true, true, true);
        let t = trash(&root);
        assert!(clean_leftovers(&root, &t, None).is_empty());
        assert_eq!(load_project_dir(&song).unwrap().name, "New work", "the verified copy, with the newest work, is in place");
        assert_eq!(names(&root), vec!["Song.rawdawg"]);
        assert_eq!(t.got.lock().unwrap().len(), 1, "the old project went to the trash");
        // the same without the journal (it may not be complete): the old project is put back
        let root = tmp("recover-back");
        let (song, ..) = interrupted(&root, dead, false, true, true, false);
        let t = trash(&root);
        assert!(clean_leftovers(&root, &t, None).is_empty());
        assert_eq!(load_project_dir(&song).unwrap().name, "Old", "the old project is back");
        assert_eq!(names(&root), vec!["Song.rawdawg"]);
        assert_eq!(load_project_dir(&t.got.lock().unwrap()[0]).unwrap().name, "New work", "the copy is in the trash, not deleted");
        // only the old project aside, the folder missing: put back
        let root = tmp("recover-only-old");
        let (song, ..) = interrupted(&root, dead, false, false, true, true);
        assert!(clean_leftovers(&root, &trash(&root), None).is_empty());
        assert_eq!(load_project_dir(&song).unwrap().name, "Old");
        assert_eq!(names(&root), vec!["Song.rawdawg"]);
        // the swap was done (no copy left): the old project goes
        let root = tmp("recover-done");
        let (song, ..) = interrupted(&root, dead, true, false, true, false);
        let t = trash(&root);
        assert!(clean_leftovers(&root, &t, None).is_empty());
        assert_eq!(load_project_dir(&song).unwrap().name, "In place");
        assert_eq!((names(&root), t.got.lock().unwrap().len()), (vec!["Song.rawdawg".to_owned()], 1));
        // never swapped: the copy goes to the trash, the project stays
        let root = tmp("recover-never");
        let (song, ..) = interrupted(&root, dead, true, true, false, true);
        let t = trash(&root);
        assert!(clean_leftovers(&root, &t, None).is_empty());
        assert_eq!(load_project_dir(&song).unwrap().name, "In place");
        assert_eq!(load_project_dir(&t.got.lock().unwrap()[0]).unwrap().name, "New work", "not deleted");
        assert_eq!(names(&root), vec!["Song.rawdawg"]);
        // the project in place and both siblings: nothing is decided for the user
        let root = tmp("recover-ambiguous");
        let (song, s, r, _) = interrupted(&root, dead, true, true, true, true);
        let problems = clean_leftovers(&root, &trash(&root), None);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(song.is_dir() && s.is_dir() && r.is_dir());
        // a refusing trash: the project is restored anyway and the copy stays where it is
        let root = tmp("recover-refusing");
        let (song, s, ..) = interrupted(&root, dead, false, true, true, false);
        let refusing = TestTrash { bin: root.join("bin"), refuse: true, got: Mutex::new(vec![]) };
        assert_eq!(clean_leftovers(&root, &refusing, None).len(), 1);
        assert_eq!(load_project_dir(&song).unwrap().name, "Old");
        assert!(s.join(PROJECT_FILE).is_file(), "kept");
    }

    #[test]
    fn leftovers_of_a_running_rawdawg_or_look_alikes_are_left_alone() {
        let root = tmp("leftovers");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Song")).unwrap();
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
        assert!(live.exists(), "a running rawDAWg's replace is left alone");
        assert!(foreign.iter().all(|f| f.exists()), "look-alikes are not touched");
        assert!(trash.got.lock().unwrap().is_empty());
        assert!(song.join(PROJECT_FILE).is_file());
    }
}
