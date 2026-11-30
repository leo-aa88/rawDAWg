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
    volume_has_trash(dst).map_err(ReplaceRefusal::NoTrash)?;
    // the lock first, then one read of the manifest: what the question shows and what the swap
    // later checks against are the same bytes
    let lock = ProjectLock::acquire(dst, false).map_err(|e| match e {
        crate::lock::LockError::Held(info) => ReplaceRefusal::OpenElsewhere(info),
        crate::lock::LockError::Io(e) => ReplaceRefusal::LockFailed(e),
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

/// A step of a transaction (tests make each one fail in turn).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Copy,
    Verify,
    Journal,
    MoveOldAside,
    Authorize,
    MoveNewIn,
    /// Recording that a failed swap is called off (the journal back to "staged").
    Reset,
    /// Moving the old project back in place.
    Restore,
    Publish,
}

/// A transaction's helpers beside the target are named by the transaction, so the names stay
/// short and unambiguous whatever the project is called: `.rawdawg-tx-<pid>-<unix ms>-<id>-<tag>`
/// followed by `.saving` (the new copy), `.replaced` (the old project moved aside) or `.json` (the
/// journal, which names the target). `<tag>` is the start of a hash of the target's folder name
/// (see `name_tag`): the reservation of that name, readable without the journal.
const TX_PREFIX: &str = ".rawdawg-tx-";
const SAVING: &str = ".saving";
const REPLACED: &str = ".replaced";
const JOURNAL: &str = ".json";
/// A journal being rewritten (replaced atomically by a rename).
const JOURNAL_NEXT: &str = ".json.next";

/// Replaces running in this process (by transaction id), and old projects of finished ones not
/// yet in the trash: recovery leaves them alone (it cannot tell them from a crash by the process
/// id, which is ours).
static ACTIVE: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Marks a transaction as running in this process until dropped.
pub struct ActiveTx(String);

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

/// One transaction's helpers beside `dst`. Recovery groups them by the id.
struct Tx {
    id: String,
    saving: PathBuf,
    replaced: PathBuf,
    journal: PathBuf,
    /// Running here: recovery keeps out of it.
    active: ActiveTx,
}

fn tx_path(beside: &Path, id: &str, kind: &str) -> PathBuf {
    beside.with_file_name(format!("{TX_PREFIX}{id}{kind}"))
}

/// Which target folder name a transaction is for, in 8 hex digits (of the name's SHA-256, case
/// folded: on Windows names differing in case are one folder).
fn name_tag(name: &str) -> String {
    hex(&sha256(name.to_lowercase().as_bytes()))[..8].to_owned()
}

impl Tx {
    fn new(dst: &Path) -> Self {
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        let tag = name_tag(&dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        let id = format!("{}-{}-{}-{tag}", std::process::id(), crate::lock::now_ms(), &uuid[..8]);
        Self { saving: tx_path(dst, &id, SAVING), replaced: tx_path(dst, &id, REPLACED), journal: tx_path(dst, &id, JOURNAL), active: ActiveTx::new(id.clone()), id }
    }
}

/// A replace that went through: where the old project was moved (hand it to `trash_replaced`)
/// and the lock on the new project, held from before it moved into place.
pub struct Replaced {
    pub old: PathBuf,
    pub lock: ProjectLock,
    /// Keeps recovery away from the old project until it is in the trash: drop it after
    /// `trash_replaced`.
    pub active: ActiveTx,
}

/// Replace the project at `check.target` with `p` (open from `src`). On any error the old
/// project is where it was; `PersistError::ReplaceTargetChanged` means the project changed (or
/// its lock was taken) after the question: ask again.
pub fn replace_with(src: Option<&Path>, check: ReplaceCheck, p: &Project) -> Result<Replaced, PersistError> {
    replace_with_hooks(src, check, p, &[], &|| {}, &|| {})
}

fn injected(step: Step, fail: &[Step]) -> std::io::Result<()> {
    if fail.contains(&step) { Err(std::io::Error::other(format!("injected failure at {step:?}"))) } else { Ok(()) }
}

/// A file in the copy a replace put in place, naming its transaction: the evidence that the
/// folder there is that copy (a later save keeps unknown files in `recovery/`). Removed with the
/// journal once the old project is in the trash.
fn install_mark(project: &Path, tx: &str) -> PathBuf {
    project.join(crate::persist::RECOVERY_DIR).join(format!("replaced-in-{tx}"))
}

/// One staged file: its path in the project folder (`/`-separated), size and SHA-256.
#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Debug)]
struct StagedFile {
    path: String,
    size: u64,
    sha256: String,
}

/// How far a replace got, as recorded durably before each point of no return.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum TxState {
    /// The new copy is complete and on disk (its files are listed); nothing else was touched.
    Staged,
    /// The folder moved aside was checked: it is the project the user agreed to replace. Only
    /// from here may recovery finish the swap.
    Authorized,
    /// The new copy is in place; the old project waits for the trash.
    Installed,
}

/// A replace's journal: kept from the staged copy until the old project is in the trash.
#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq, Debug)]
struct Journal {
    tx: String,
    /// The project folder's name, in the same parent folder.
    target: String,
    state: TxState,
    /// Every file of the staged copy (all but its lock).
    files: Vec<StagedFile>,
    /// The references (path, what the loader checks: hash and length) whose file the staged
    /// copy did not have: the source played stand-ins for them. Only these may stay missing in
    /// the installed copy.
    #[serde(default)]
    missing: Vec<(String, String)>,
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

/// Every file under `dir` but the lock, with its size and hash, by path.
fn inventory(dir: &Path) -> std::io::Result<Vec<StagedFile>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<StagedFile>) -> std::io::Result<()> {
        for e in fs::read_dir(dir)? {
            let e = e?;
            let path = e.path();
            if e.file_type()?.is_dir() {
                walk(root, &path, out)?;
                continue;
            }
            let rel = path.strip_prefix(root).map_err(std::io::Error::other)?;
            let rel = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
            if rel == crate::lock::LOCK_FILE {
                continue;
            }
            let (size, sha256) = hash_file(&path)?;
            out.push(StagedFile { path: rel, size, sha256 });
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Whether `dir` holds every listed file as it was staged (others may be there too), and reads
/// as a project.
fn holds(dir: &Path, files: &[StagedFile]) -> bool {
    !files.is_empty() && holds_files(dir, files.iter()) && load_project_dir(dir).is_ok()
}

fn holds_files<'a>(dir: &Path, mut files: impl Iterator<Item = &'a StagedFile>) -> bool {
    files.all(|f| {
        let path = f.path.split('/').fold(dir.to_path_buf(), |p, c| p.join(c));
        hash_file(&path).is_ok_and(|(size, sha256)| size == f.size && sha256 == f.sha256)
    })
}

/// Whether the folder at the target is the copy this transaction put there and still a whole
/// project: it carries the transaction's mark, its manifest reads, and every file that manifest
/// needs now resolves as the loader requires it (see `check_references`). Later saves may change
/// what it refers to; only a reference that was already missing, as the same reference, when the
/// copy was staged (the source used a stand-in for it too) may stay missing.
fn installed_here(dst: &Path, journal: &Journal) -> bool {
    install_mark(dst, &journal.tx).is_file() && check_references(dst, &journal.missing).is_ok()
}

/// One file a manifest refers to, with what the loader requires of it.
enum Reference {
    /// A sample: `assets/…`, named by its content hash, of the declared length.
    Asset { rel: String, hash: String, bytes: u64 },
    /// An out-of-line plugin state (its declared length, when the reference declares one).
    State { rel: String, bytes: Option<u64> },
}

impl Reference {
    /// Its identity in the journal's `missing` list.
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
/// there at all. The one check a replace, its disposal and recovery all rely on.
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

/// Write the journal durably and atomically (a new version replaces the old one by a rename).
fn write_journal(path: &Path, journal: &Journal) -> std::io::Result<()> {
    let next = path.with_file_name(format!("{}{}", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default().trim_end_matches(JOURNAL), JOURNAL_NEXT));
    {
        let mut f = fs::File::create(&next)?;
        std::io::Write::write_all(&mut f, &serde_json::to_vec(journal).map_err(std::io::Error::other)?)?;
        f.sync_all()?;
    }
    fs::rename(&next, path)?;
    sync_dir(path.parent());
    Ok(())
}

fn read_journal(path: &Path) -> Option<Journal> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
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

/// Write the whole project into `staging`, a folder this call makes (atomically: no one else's),
/// lock it, read it back and put it on disk. On failure the folder is removed (it held only what
/// this call wrote). Returns the lock and, when asked for (a replace), the list of what was staged.
fn stage(src: Option<&Path>, staging: &Path, p: &Project, fail: &[Step], list: bool) -> Result<(ProjectLock, Vec<StagedFile>), PersistError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| PersistError::Io { path, source }
    };
    fs::create_dir(staging).map_err(io(staging))?;
    let staged = (|| {
        let lock = ProjectLock::reserve(staging).map_err(|_| PersistError::Reserved(staging.to_path_buf()))?;
        crate::persist::write_copy(src, staging, p)?;
        injected(Step::Copy, fail).map_err(io(staging))?;
        // it reads back, and is on disk before anything relies on it
        load_project_dir(staging)?;
        injected(Step::Verify, fail).map_err(io(staging))?;
        sync_tree(staging).map_err(io(staging))?;
        let files = if list { inventory(staging).map_err(io(staging))? } else { Vec::new() };
        Ok((lock, files))
    })();
    if staged.is_err() {
        let _ = fs::remove_dir_all(staging);
    }
    staged
}

/// Move `from` to the name `to` without overwriting anything there: only a missing name, or an
/// empty folder (taken; never one with anything in it, nor a file).
fn publish(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        // Windows renames onto no folder: an empty one is removed first (only while it is empty)
        Err(e) => {
            if fs::remove_dir(to).is_ok() {
                fs::rename(from, to)
            } else {
                Err(e)
            }
        }
    }
}

/// A new project at `dst` (missing, or an empty folder): written into a private staging folder
/// beside it and published there in one rename, so nothing at `dst` is ever overwritten or
/// removed, also when the write fails or something arrived there meanwhile. The new project's
/// lock is taken before its manifest exists and handed to the caller.
pub(crate) fn save_as_new(src: Option<&Path>, dst: &Path, p: &Project, fail: &[Step]) -> Result<ProjectLock, PersistError> {
    save_as_new_hooked(src, dst, p, fail, &|| {})
}

/// `save_as_new` with a test hook run while it holds the claim, just before it publishes.
pub(crate) fn save_as_new_hooked(src: Option<&Path>, dst: &Path, p: &Project, fail: &[Step], before_publish: &dyn Fn()) -> Result<ProjectLock, PersistError> {
    // an interrupted replace into this name is finished (or undone) first: by `clean_leftovers`,
    // which a save calls before it publishes
    unreserved(dst, None)?;
    let folder = folder_of(dst);
    fs::create_dir_all(folder).map_err(|source| PersistError::Io { path: folder.to_path_buf(), source })?;
    let tx = Tx::new(dst);
    let (mut lock, _) = stage(src, &tx.saving, p, fail, false)?;
    let give_up = |lock: ProjectLock, e: PersistError| {
        drop(lock);
        let _ = fs::remove_dir_all(&tx.saving);
        Err(e)
    };
    // checked again at the point of publication (staging can take long), and nothing else
    // changes the folder's names from the check to the rename
    let _claim = match claim(folder) {
        Ok(c) => c,
        Err(e) => return give_up(lock, claim_error(folder, e)),
    };
    if let Err(e) = unreserved(dst, None) {
        return give_up(lock, e);
    }
    before_publish();
    match injected(Step::Publish, fail).and_then(|()| publish(&tx.saving, dst)) {
        Ok(()) => {
            lock.moved_to(dst);
            sync_dir(dst.parent());
            Ok(lock)
        }
        Err(e) => {
            drop(lock);
            let _ = fs::remove_dir_all(&tx.saving);
            Err(if dst.exists() { PersistError::Collision(dst.to_path_buf()) } else { PersistError::Io { path: dst.to_path_buf(), source: e } })
        }
    }
}

#[cfg(test)]
pub(crate) fn replace_with_failing(src: Option<&Path>, check: ReplaceCheck, p: &Project, fail: &[Step]) -> Result<Replaced, PersistError> {
    replace_with_hooks(src, check, p, fail, &|| {}, &|| {})
}

/// `replace_with` with test hooks: a step that fails, something run once the journal is written
/// (before the target is checked again), and something run just before the first rename.
pub(crate) fn replace_with_hooks(
    src: Option<&Path>,
    mut check: ReplaceCheck,
    p: &Project,
    fail: &[Step],
    after_journal: &dyn Fn(),
    before_rename: &dyn Fn(),
) -> Result<Replaced, PersistError> {
    let dst = check.target.clone();
    // an earlier replace of it not settled: its recovery depends on what is there now
    unreserved(&dst, None)?;
    let tx = Tx::new(&dst);
    // our own staging copy (the source still holds everything in it) and journal: removed on failure
    let give_up = |tx: &Tx| {
        let _ = fs::remove_file(&tx.journal);
        let _ = fs::remove_dir_all(&tx.saving);
    };
    // 1-2. the whole new project beside the old one, locked, read back and on disk
    let (mut new_lock, files) = stage(src, &tx.saving, p, fail, true)?;
    // the mark that will prove, after the swap, that the folder in place is this copy
    let mark = install_mark(&tx.saving, &tx.id);
    if let Err(e) = fs::File::create(&mark).and_then(|f| f.sync_all()) {
        drop(new_lock);
        let _ = fs::remove_dir_all(&tx.saving);
        return Err(PersistError::Io { path: mark, source: e });
    }
    // the journal: the copy is staged (recovery would only throw it away)
    let target = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // every file it refers to is whole (or was already missing in the source)
    let missing = match staged_missing(&tx.saving, src) {
        Ok(m) => m,
        Err(why) => {
            drop(new_lock);
            let _ = fs::remove_dir_all(&tx.saving);
            return Err(PersistError::Replace(format!("a file of this project is damaged ({why}); nothing was replaced. Relink or remove it, then save again")));
        }
    };
    let mut journal = Journal { tx: tx.id.clone(), target, state: TxState::Staged, files, missing };
    if let Err(e) = injected(Step::Journal, fail).and_then(|()| write_journal(&tx.journal, &journal)) {
        drop(new_lock);
        give_up(&tx);
        return Err(PersistError::Io { path: tx.journal.clone(), source: e });
    }
    after_journal();
    // from the checks to the end of the swap no other rawDAWg changes the folder's names (and
    // none publishes into the target while it is moved aside)
    let folder = folder_of(&dst);
    let _claim = match claim(folder) {
        Ok(c) => c,
        Err(e) => {
            drop(new_lock);
            give_up(&tx);
            return Err(claim_error(folder, e));
        }
    };
    // no other transaction took the name meanwhile (ours reserves it now too)
    if let Err(e) = unreserved(&dst, Some(&tx.id)) {
        drop(new_lock);
        give_up(&tx);
        return Err(e);
    }
    // the project the user agreed to replace, still as it was and still ours
    if !check.still_current() {
        drop(new_lock);
        give_up(&tx);
        return Err(PersistError::ReplaceTargetChanged(dst));
    }
    before_rename();
    // 3. the old project aside (same parent folder: a rename, never a copy), its lock with it
    if let Err(e) = injected(Step::MoveOldAside, fail).and_then(|()| fs::rename(&dst, &tx.replaced)) {
        drop(new_lock);
        give_up(&tx);
        return Err(PersistError::Io { path: dst, source: e });
    }
    check.lock.moved_to(&tx.replaced);
    // put the old project back (a failure from here on undoes the swap)
    // (only while the journal says "staged": recovery then puts it back too, if this cannot)
    let put_back = |check: &mut ReplaceCheck, why: PersistError| -> PersistError {
        match injected(Step::Restore, fail).and_then(|()| fs::rename(&tx.replaced, &dst)) {
            Ok(()) => {
                check.lock.moved_to(&dst);
                give_up(&tx);
                why
            }
            Err(back) => PersistError::ReplacePending(format!(
                "{why}; the old project could not be moved back ({back}). It is in {}, the new one in {}; rawDAWg puts the old one back the next time it saves in that folder",
                tx.replaced.display(),
                tx.saving.display()
            )),
        }
    };
    // what was moved is what the user agreed to replace: a write since the check puts it back
    if fingerprint(&tx.replaced) != check.fingerprint || ProjectLock::read(&tx.replaced).as_ref() != Some(&check.lock.info) {
        drop(new_lock);
        return Err(put_back(&mut check, PersistError::ReplaceTargetChanged(dst.clone())));
    }
    // the commit point, recorded: from here recovery finishes the swap (with a copy that matches)
    journal.state = TxState::Authorized;
    if let Err(e) = injected(Step::Authorize, fail).and_then(|()| write_journal(&tx.journal, &journal)) {
        drop(new_lock);
        return Err(put_back(&mut check, PersistError::Io { path: tx.journal.clone(), source: e }));
    }
    // 4. the new one in its place (already locked by us), or the old one back
    if let Err(e) = injected(Step::MoveNewIn, fail).and_then(|()| fs::rename(&tx.saving, &dst)) {
        drop(new_lock);
        // the swap is called off only once that is recorded (recovery acts on the journal)
        journal.state = TxState::Staged;
        if let Err(reset) = injected(Step::Reset, fail).and_then(|()| write_journal(&tx.journal, &journal)) {
            // it cannot be: the journal still says the swap goes ahead, and so does this outcome
            return Err(PersistError::ReplacePending(format!(
                "the new project could not be moved into {} ({e}), and the replace could not be called off ({reset}). The new project is in {}, the old one in {}; rawDAWg finishes the replace the next time it saves in that folder",
                dst.display(),
                tx.saving.display(),
                tx.replaced.display()
            )));
        }
        return Err(put_back(&mut check, PersistError::Io { path: dst.clone(), source: e }));
    }
    new_lock.moved_to(&dst);
    sync_dir(dst.parent());
    // installed: the journal stays until the old project is in the trash (`trash_replaced`)
    journal.state = TxState::Installed;
    let _ = write_journal(&tx.journal, &journal);
    // the old project's lock goes with it (released in the folder moved aside)
    drop(check);
    Ok(Replaced { old: tx.replaced, lock: new_lock, active: tx.active })
}

/// Whether `path` is a folder `replace_with` moved aside (`trash_replaced` touches nothing else).
pub fn is_replaced_folder(path: &Path) -> bool {
    leftover(path).is_some_and(|l| l.kind == REPLACED)
}

/// A transaction helper: its kind, transaction and the process that made it.
struct Leftover {
    kind: &'static str,
    tx: String,
    /// The target name it reserves (`name_tag`).
    tag: String,
    made_by: LockInfo,
}

fn leftover(path: &Path) -> Option<Leftover> {
    let rest = path.file_name()?.to_str()?.strip_prefix(TX_PREFIX)?;
    // the longest suffix first (".json.next" before ".json")
    let (kind, tx) = [JOURNAL_NEXT, SAVING, REPLACED, JOURNAL].into_iter().find_map(|k| rest.strip_suffix(k).map(|tx| (k, tx)))?;
    let hex8 = |id: &&str| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit());
    let mut parts = tx.splitn(4, '-');
    let pid = parts.next()?.parse().ok()?;
    let ms = parts.next()?.parse().ok()?;
    parts.next().filter(hex8)?;
    let tag = parts.next().filter(hex8)?.to_owned();
    Some(Leftover { kind, tx: tx.to_owned(), tag, made_by: LockInfo { pid, host: crate::lock::hostname(), acquired_unix_ms: ms } })
}

/// Move a project `replace_with` set aside to the trash, then its transaction's journal away.
pub fn trash_replaced(trash: &dyn Trash, old: &Path) -> Result<(), String> {
    let Some(l) = leftover(old).filter(|l| l.kind == REPLACED) else {
        return Err(format!("{} is not a replaced project", old.display()));
    };
    let journal = tx_path(old, &l.tx, JOURNAL);
    let parent = old.parent().ok_or_else(|| format!("{} has no folder", old.display()))?;
    let _claim = claim(parent).map_err(|e| format!("{}: {}", old.display(), claim_error(parent, e)))?;
    let j = read_journal(&journal)
        .filter(|j| j.tx == l.tx && plain_target(&j.target) && l.tag == name_tag(&j.target))
        .ok_or_else(|| format!("{}: its journal cannot be read", old.display()))?;
    dispose_replaced(trash, old, &journal, &j, &parent.join(&j.target))
}

/// The one way a project set aside by a replace is thrown away, live or in recovery: only when
/// the journal (of this transaction) says the swap went ahead and the folder in place is the
/// copy it installed, still a readable project with its media. Otherwise the old project, the
/// journal and the folder in place are all kept, and the reason returned.
fn dispose_replaced(trash: &dyn Trash, old: &Path, journal_path: &Path, journal: &Journal, dst: &Path) -> Result<(), String> {
    if !matches!(journal.state, TxState::Authorized | TxState::Installed) {
        return Err(format!("{}: the replace was not agreed to go ahead; the old project is kept", old.display()));
    }
    if !installed_here(dst, journal) {
        return Err(format!("{} is not the project the replace put there, or no longer reads with its media; the old project is kept in {}", dst.display(), old.display()));
    }
    trash.trash(old)?;
    let _ = fs::remove_file(install_mark(dst, &journal.tx));
    let _ = fs::remove_file(journal_path);
    Ok(())
}

/// The file in a project folder's parent whose lock is the claim on the names in that folder (see
/// `claim`). It stays there: removing a lock file others may be waiting on would let two holders
/// in at once. Hidden (a dot name; on Windows also the hidden attribute).
pub const CLAIM_FILE: &str = ".rawdawg-claim";

/// A claim on the project names in one folder, across processes: every change to a transaction
/// target's name (a Save As publishing, a replace swapping, recovery, an unfinished replace's
/// folders kept, a replaced project to the trash) happens while holding it, together with the
/// check it depends on, so no other rawDAWg changes that folder's names between the two. An OS
/// file lock: released when this is dropped or the process ends, however it ends. It also holds
/// off other threads of this process (each claim opens the file anew). Never taken while holding
/// one: it would wait for itself.
pub(crate) struct Claim {
    _file: fs::File,
}

/// The folder a target name is in (`.` for a bare name).
pub(crate) fn folder_of(dst: &Path) -> &Path {
    match dst.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn claim_file(folder: &Path) -> std::io::Result<fs::File> {
    let mut open = fs::OpenOptions::new();
    open.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::attributes(&mut open, windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN);
    open.open(folder.join(CLAIM_FILE))
}

/// Wait for the claim on the names in `folder` (which exists) and take it.
fn claim(folder: &Path) -> std::io::Result<Claim> {
    let file = claim_file(folder)?;
    file.lock()?;
    Ok(Claim { _file: file })
}

/// `claim`, waiting at most `wait` (for the UI thread: an open must not hang while another
/// rawDAWg moves a large project to the trash). Past it: `ErrorKind::WouldBlock`.
pub(crate) fn claim_within(folder: &Path, wait: std::time::Duration) -> std::io::Result<Claim> {
    let file = claim_file(folder)?;
    let until = std::time::Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Claim { _file: file }),
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < until => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(fs::TryLockError::WouldBlock) => return Err(std::io::ErrorKind::WouldBlock.into()),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// `claim` failing: nothing that needs it is done.
fn claim_error(folder: &Path, e: std::io::Error) -> PersistError {
    PersistError::Io { path: folder.join(CLAIM_FILE), source: e }
}

/// Recovery and publication of transaction targets, one at a time in this process: a save
/// settles what an interrupted replace left for its folder and publishes while holding it, so
/// recovery never finds a project it did not expect at a name it was finishing.
static SETTLING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Holds recovery and publication of transaction targets in this process (see `settling`).
pub struct Settling(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

/// Wait until no recovery or save publication runs in this process, and keep them out until the
/// result is dropped.
pub fn settling() -> Settling {
    Settling(SETTLING.lock().unwrap_or_else(|e| e.into_inner()))
}

/// What `save_as_settled` did.
pub struct Settled {
    /// Where the replaced project was moved (for `trash_replaced`), with the mark keeping
    /// recovery away from it.
    pub replaced: Option<(PathBuf, ActiveTx)>,
    /// The saved project's lock (held from before its manifest existed).
    pub lock: ProjectLock,
}

/// What `save_as_settled` did: the save's outcome, and what settling the name changed on the
/// way, reported whether the save then went through or not.
pub struct SaveReport {
    pub result: Result<Settled, PersistError>,
    /// Folders an earlier, unfinished replace of the same name left, now kept as ordinary
    /// project folders beside it (its replaced project could not go to the trash).
    pub kept: Vec<PathBuf>,
}

/// A Save As into `dst` (a new folder), or the replace `replacing` asked about, done only once
/// what an interrupted replace left beside it is settled, with recovery and other publications
/// held off in this process until it is done. A transaction still reserving the name refuses
/// the save (`ReplacePending`, saying where it is), unless it only failed to throw its replaced
/// project away: then its folders are kept, visible, and reported in `kept` (also when the save
/// itself then fails, or ending it stopped halfway).
/// `PersistError::ReplaceTargetChanged` when recovery put a project at a name that was free:
/// replacing that one is a question of its own.
pub fn save_as_settled(src: Option<&Path>, dst: &Path, p: &Project, replacing: Option<ReplaceCheck>, trash: &dyn Trash) -> SaveReport {
    let held = settling();
    let mut kept = Vec::new();
    let result = settled_save(&held, src, dst, p, replacing, trash, &mut kept);
    SaveReport { result, kept }
}

fn settled_save(
    held: &Settling,
    src: Option<&Path>,
    dst: &Path,
    p: &Project,
    replacing: Option<ReplaceCheck>,
    trash: &dyn Trash,
    kept: &mut Vec<PathBuf>,
) -> Result<Settled, PersistError> {
    let target = replacing.as_ref().map_or_else(|| dst.to_path_buf(), |c| c.target.clone());
    let there = fs::symlink_metadata(&target).is_ok();
    let folder = folder_of(&target);
    // (a folder not there yet holds nothing to settle)
    if folder.is_dir() {
        // what an interrupted replace left is settled, and the name freed, under one claim; the
        // save then claims the folder again for its own check and publication
        let claimed = claim(folder).map_err(|e| claim_error(folder, e))?;
        // (what cannot be settled is reported by the tidy-up after the save, and by the refusal
        // below when it is a transaction for this name)
        let _ = recover(held, &claimed, folder, trash);
        if replacing.is_none() && !there && fs::symlink_metadata(&target).is_ok() {
            return Err(PersistError::ReplaceTargetChanged(target));
        }
        let mut retired = Vec::new();
        while let Some((tx, members)) = reservation(&target, None).map_err(PersistError::ReplacePending)? {
            if retired.contains(&tx) {
                // it could not be ended (its journal stayed)
                return Err(PersistError::ReplacePending(reserved_message(&target, &members)));
            }
            retire(&claimed, &target, &tx, &members, kept).map_err(PersistError::ReplacePending)?;
            retired.push(tx);
        }
    }
    let (replaced, lock) = match replacing {
        None => crate::persist::save_as_locked(src, &target, p).map(|lock| (None, lock))?,
        Some(check) => replace_with(src, check, p).map(|r| (Some((r.old, r.active)), r.lock))?,
    };
    Ok(Settled { replaced, lock })
}

/// A transaction beside `dst` that reserves its name (by its helpers' tag, whatever its journal
/// says or whether it reads): one with a journal or with a project moved aside. A Save As still
/// staging (only a copy, no journal) reserves nothing: publishing never overwrites. Fails closed:
/// a folder (or an entry in it) that cannot be read is an error, never "nothing reserved"; a
/// folder that does not exist yet holds nothing. `besides`: a transaction not counted (the
/// caller's own).
type Reserving = (String, Vec<(&'static str, PathBuf)>);

fn reservation(dst: &Path, besides: Option<&str>) -> Result<Option<Reserving>, String> {
    let name = dst.file_name().and_then(|n| n.to_str()).ok_or_else(|| format!("{} is not a folder name rawDAWg can check", dst.display()))?;
    let parent = folder_of(dst);
    let cannot = |e: std::io::Error| format!("{} cannot be read to check for an unfinished replace into {name} ({e}); nothing was saved there", parent.display());
    let entries = match fs::read_dir(parent) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(cannot(e)),
    };
    let tag = name_tag(name);
    let mut groups: std::collections::BTreeMap<String, Vec<(&'static str, PathBuf)>> = std::collections::BTreeMap::new();
    for e in entries {
        let path = e.map_err(cannot)?.path();
        if let Some(l) = leftover(&path).filter(|l| l.tag == tag && Some(l.tx.as_str()) != besides) {
            groups.entry(l.tx).or_default().push((l.kind, path));
        }
    }
    Ok(groups.into_iter().find(|(_, members)| members.iter().any(|(k, _)| *k == JOURNAL || *k == REPLACED)))
}

/// Publication may go ahead at `dst`: no transaction (but `besides`) reserves it, and that could
/// be established.
fn unreserved(dst: &Path, besides: Option<&str>) -> Result<(), PersistError> {
    match reservation(dst, besides) {
        Ok(None) => Ok(()),
        Ok(Some((_, members))) => Err(PersistError::ReplacePending(reserved_message(dst, &members))),
        Err(why) => Err(PersistError::ReplacePending(why)),
    }
}

/// Why nothing may be published at `dst` now: a transaction reserving its name was not settled.
fn reserved_message(dst: &Path, members: &[(&'static str, PathBuf)]) -> String {
    let at: Vec<String> = members.iter().map(|(_, p)| p.display().to_string()).collect();
    format!("an earlier replace of {} is not settled ({}); nothing was saved there. Choose another name, or save again once it is settled", dst.display(), at.join(", "))
}

/// The end of a transaction whose replaced project cannot go to the trash (the folder in place
/// does not pass the check, or the trash refused) while the name is needed again: every folder it
/// left is renamed to an ordinary, visible project folder beside it, and the transaction ends.
/// Only for a transaction that is not running, whose journal reads and names `dst`, with `dst`
/// in place. Each folder kept is added to `kept` as soon as it is moved (so it is reported also
/// when a later step fails). A name a folder is kept under is free: nothing there, and no other
/// transaction reserving it (one interrupted between its renames needs it to finish); a name
/// that cannot be shown to be free is never taken.
fn retire(_claimed: &Claim, dst: &Path, tx: &str, members: &[(&'static str, PathBuf)], kept: &mut Vec<PathBuf>) -> Result<(), String> {
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let journal = members.iter().find(|(k, _)| *k == JOURNAL).map(|(_, p)| p.clone());
    let readable = journal.as_deref().and_then(read_journal).is_some_and(|j| j.tx == tx && j.target == name);
    let made_by = members.iter().find_map(|(_, p)| leftover(p)).map(|l| l.made_by);
    let running = is_active(tx) || made_by.is_some_and(|m| crate::lock::is_live(&m) && m.pid != std::process::id());
    if !readable || running || fs::symlink_metadata(dst).is_err() {
        return Err(reserved_message(dst, members));
    }
    let stem = name.strip_suffix(".rawdawg").unwrap_or(name);
    let free = |p: &Path| -> Result<bool, String> {
        match fs::symlink_metadata(p) {
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} cannot be checked ({e}); {}", p.display(), reserved_message(dst, members))),
        }
        Ok(reservation(p, None)?.is_none())
    };
    for (_, folder) in members.iter().filter(|(k, p)| (*k == SAVING || *k == REPLACED) && p.is_dir()) {
        let mut name = None;
        for n in 1..1000 {
            let p =
                dst.with_file_name(if n == 1 { format!("{stem} (kept by an unfinished replace).rawdawg") } else { format!("{stem} (kept by an unfinished replace {n}).rawdawg") });
            if free(&p)? {
                name = Some(p);
                break;
            }
        }
        let free = name.ok_or_else(|| reserved_message(dst, members))?;
        fs::rename(folder, &free).map_err(|e| format!("{}: {e}; {}", folder.display(), reserved_message(dst, members)))?;
        kept.push(free);
    }
    let _ = fs::remove_file(install_mark(dst, tx));
    for (k, p) in members {
        if *k == JOURNAL || *k == JOURNAL_NEXT {
            let _ = fs::remove_file(p);
        }
    }
    sync_dir(dst.parent());
    Ok(())
}

/// One interrupted transaction's helpers (kind, path) and who made them.
type Transaction = (LockInfo, Vec<(&'static str, PathBuf)>);

/// Whether a journal's target is a plain project folder name (never a path out of the folder).
fn plain_target(target: &str) -> bool {
    target.ends_with(".rawdawg") && Path::new(target).file_name().is_some_and(|n| n == target)
}

/// Finish what an interrupted transaction left in `parent` (a crash or power loss between its
/// steps), one transaction at a time, never deleting a project:
///
/// - no journal: nothing was moved (the journal comes before any rename); a new copy goes to the
///   trash (it may hold work: it is not deleted);
/// - the project's folder is missing and the old one was moved aside: if the journal says the
///   swap was authorized (the folder moved aside was the one agreed to) and the copy holds every
///   file it listed, the copy is moved into place and the old one goes to the trash; otherwise
///   the old project is moved back, and the copy goes to the trash (not authorized) or is kept
///   and reported (authorized but incomplete or changed);
/// - the project is in place and the old one is aside: once installed (or the folder in place is
///   the listed copy), the old one goes to the trash;
/// - the project is in place and only a copy is left (staged, never swapped): the copy goes to
///   the trash;
/// - anything else is left alone and reported.
///
/// Transactions of another rawDAWg still running are left alone, and so are this process's
/// running ones (and old projects of its finished ones not yet in the trash). Returns what could
/// not be tidied.
pub fn clean_leftovers(parent: &Path, trash: &dyn Trash) -> Vec<String> {
    let held = settling();
    clean_leftovers_held(&held, parent, trash)
}

/// `clean_leftovers` for a caller already holding `settling` (a save, before it publishes).
/// Recovery holds the folder's claim (see `claim`) while it changes names; a folder with nothing
/// to settle is not claimed (nor the claim file made there).
pub fn clean_leftovers_held(held: &Settling, parent: &Path, trash: &dyn Trash) -> Vec<String> {
    if !fs::read_dir(parent).into_iter().flatten().flatten().any(|e| leftover(&e.path()).is_some()) {
        return Vec::new();
    }
    match claim(parent) {
        Ok(claimed) => recover(held, &claimed, parent, trash),
        Err(e) => vec![format!("{}: {}; an interrupted replace there is left as it is", parent.display(), claim_error(parent, e))],
    }
}

/// `clean_leftovers` under the folder's claim.
fn recover(_held: &Settling, _claimed: &Claim, parent: &Path, trash: &dyn Trash) -> Vec<String> {
    let mut groups: std::collections::BTreeMap<String, Transaction> = std::collections::BTreeMap::new();
    for e in fs::read_dir(parent).into_iter().flatten().flatten() {
        let path = e.path();
        if let Some(l) = leftover(&path) {
            groups.entry(l.tx).or_insert_with(|| (l.made_by, Vec::new())).1.push((l.kind, path));
        }
    }
    let mut problems = Vec::new();
    for (tx, (made_by, members)) in groups {
        if is_active(&tx) || crate::lock::is_live(&made_by) && made_by.pid != std::process::id() {
            continue;
        }
        let find = |kind: &str| members.iter().find(|(k, p)| *k == kind && (kind == JOURNAL || kind == JOURNAL_NEXT || p.is_dir())).map(|(_, p)| p.clone());
        let (saving, replaced, journal_path) = (find(SAVING), find(REPLACED), find(JOURNAL));
        // a journal version that never replaced the journal: never trusted
        if let Some(next) = find(JOURNAL_NEXT) {
            let _ = fs::remove_file(next);
        }
        let step = |what: Result<(), String>, p: &Path, problems: &mut Vec<String>| {
            if let Err(e) = what {
                problems.push(format!("{}: {e}", p.display()));
                false
            } else {
                true
            }
        };
        let journal = journal_path.as_deref().and_then(read_journal).filter(|j| j.tx == tx && plain_target(&j.target) && tx.ends_with(&format!("-{}", name_tag(&j.target))));
        let Some(journal) = journal else {
            if journal_path.is_some() {
                problems.push(format!("{}: a transaction journal that cannot be read or is not its own; left alone", parent.display()));
                continue;
            }
            match (&saving, &replaced) {
                (Some(s), None) => {
                    step(trash.trash(s), s, &mut problems);
                }
                (None, None) => {}
                _ => problems.push(format!("{}: a project moved aside without its journal; left alone", parent.display())),
            }
            continue;
        };
        let dst = parent.join(&journal.target);
        let in_place = fs::symlink_metadata(&dst).is_ok();
        let authorized = matches!(journal.state, TxState::Authorized | TxState::Installed);
        let done = match (in_place, &saving, &replaced) {
            // interrupted between the two renames, authorized, with the whole copy: finish the swap
            // (the copy whole as the manifest needs it, not only as listed); the old project then
            // goes through the one disposal check, as after a live replace
            (false, Some(s), Some(r)) if authorized && holds(s, &journal.files) && check_references(s, &journal.missing).is_ok() => {
                step(fs::rename(s, &dst).map_err(|e| e.to_string()), s, &mut problems)
                    && step(dispose_replaced(trash, r, journal_path.as_deref().unwrap_or(r), &journal, &dst), r, &mut problems)
            }
            // otherwise the old project goes back
            (false, s, Some(r)) => {
                let back = step(fs::rename(r, &dst).map_err(|e| e.to_string()), r, &mut problems);
                match s {
                    Some(s) if authorized => {
                        problems.push(format!(
                            "{}: an interrupted replace left a copy missing files or changed since it was written; it is kept there, and the old project was put back",
                            s.display()
                        ));
                        false
                    }
                    Some(s) => back && step(trash.trash(s), s, &mut problems),
                    None => back,
                }
            }
            // done: the old project is left to throw away (only as the live path does it)
            (true, None, Some(r)) if authorized && installed_here(&dst, &journal) => {
                step(dispose_replaced(trash, r, journal_path.as_deref().unwrap_or(r), &journal, &dst), r, &mut problems)
            }
            // never swapped: a copy (maybe of work saved nowhere else) to the trash (also when the
            // project it was for has gone meanwhile)
            (_, Some(s), None) if journal.state == TxState::Staged => step(trash.trash(s), s, &mut problems),
            (true, None, None) => true,
            _ => {
                problems.push(format!("{}: an interrupted replace left a state it cannot settle alone; check the folders beside it by hand", dst.display()));
                false
            }
        };
        if done && let Some(j) = &journal_path {
            let _ = fs::remove_file(install_mark(&dst, &tx));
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

    /// `save_as_settled`'s result alone.
    fn settled(src: Option<&Path>, dst: &Path, p: &Project, replacing: Option<ReplaceCheck>, trash: &dyn Trash) -> Result<Settled, PersistError> {
        save_as_settled(src, dst, p, replacing, trash).result
    }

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
        let Replaced { old, lock, active } = replace_with(Some(&src), check, &current).unwrap();
        drop(active);
        assert_eq!(load_project_dir(&song).unwrap().name, "Current", "the new project is in place");
        assert!(!song.join("notes.txt").exists());
        assert!(is_replaced_folder(&old) && old.parent() == song.parent());
        assert_eq!(fs::read_to_string(old.join("notes.txt")).unwrap(), "the old project's", "kept until trashed");
        // the new project arrived locked by us, and the lock we hold is that one
        assert_eq!(ProjectLock::read(&song).as_ref(), Some(&lock.info), "locked from before it moved in");
        assert!(ProjectLock::read(&old).is_none(), "the old project's lock was let go");
        let journals = || root.read_dir().unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(JOURNAL)).count();
        assert_eq!(journals(), 1, "the journal stays, installed, until the old project is in the trash");
        drop(lock);
        assert!(ProjectLock::read(&song).is_none(), "released with it");
        assert!(src.join(PROJECT_FILE).is_file(), "the source is untouched");
        let trash = TestTrash { bin: root.join("bin"), refuse: false, got: Mutex::new(vec![]) };
        let marks = || fs::read_dir(song.join("recovery")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("replaced-in-")).count();
        assert_eq!(marks(), 1, "the copy in place carries its transaction's mark");
        trash_replaced(&trash, &old).unwrap();
        assert!(!old.exists());
        assert_eq!(journals(), 0, "and goes with it");
        assert_eq!(marks(), 0, "and the mark too");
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
        let names = names(&root);
        assert_eq!(names, vec!["Song.rawdawg".to_owned()], "nothing left beside it");
    }

    #[test]
    fn a_failure_at_any_step_leaves_the_old_project_as_it_was() {
        for step in [Step::Copy, Step::Verify, Step::Journal, Step::MoveOldAside, Step::Authorize, Step::MoveNewIn] {
            let root = tmp(&format!("fail-{step:?}"));
            let song = root.join("Song.rawdawg");
            save_project_dir(&song, &project("Old song")).unwrap();
            fs::write(song.join("notes.txt"), "keep").unwrap();
            let before = manifest(&song);
            let check = check_replace(None, &song).unwrap();
            let r = replace_with_failing(None, check, &project("New"), &[step]);
            assert!(r.is_err(), "{step:?} reports the failure");
            assert_eq!(manifest(&song), before, "{step:?}: the old project.json is byte for byte the same");
            assert_eq!(fs::read_to_string(song.join("notes.txt")).unwrap(), "keep", "{step:?}");
            assert!(ProjectLock::read(&song).is_none(), "{step:?}: its lock let go");
            let names = names(&root);
            assert_eq!(names, vec!["Song.rawdawg".to_owned()], "{step:?}: nothing left beside it");
        }
    }

    /// What an interrupted replace of `root/Song.rawdawg` by an ended process leaves: the folder in
    /// place or not, the copy ("New work"), the old project aside ("Old"), and its journal in the
    /// given state (listing the copy's files).
    fn interrupted(root: &Path, tx: &str, target: bool, saving: bool, replaced: bool, journal: Option<TxState>) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let song = root.join("Song.rawdawg");
        let s = tx_path(&song, tx, SAVING);
        let r = tx_path(&song, tx, REPLACED);
        let j = tx_path(&song, tx, JOURNAL);
        if target {
            save_project_dir(&song, &project("In place")).unwrap();
        }
        // the copy as staged: with a sample its manifest uses, so the list holds media too
        let mut new_work = project("New work");
        save_project_dir(&s, &new_work).unwrap();
        let source = root.join(format!("source-{tx}.wav"));
        fs::write(&source, SAMPLE).unwrap();
        new_work.assets.push(crate::assets::import_asset(&s, &source).unwrap());
        fs::remove_file(&source).unwrap();
        save_project_dir(&s, &new_work).unwrap();
        let files = inventory(&s).unwrap();
        fs::write(install_mark(&s, tx), "").unwrap();
        if !saving {
            fs::remove_dir_all(&s).unwrap();
        }
        if replaced {
            save_project_dir(&r, &project("Old")).unwrap();
        }
        if let Some(state) = journal {
            write_journal(&j, &Journal { tx: tx.into(), target: "Song.rawdawg".into(), state, files, missing: Vec::new() }).unwrap();
        }
        (song, s, r, j)
    }

    /// The fixture's sample and where its project keeps it.
    const SAMPLE: &[u8] = b"RIFF and some samples";

    fn sample_rel() -> String {
        format!("assets/sha256/{}.wav", hex(&sha256(SAMPLE)))
    }

    fn names(root: &Path) -> Vec<String> {
        let mut n: Vec<String> = fs::read_dir(root).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != "bin" && n != CLAIM_FILE).collect();
        n.sort();
        n
    }

    /// A transaction of a process that is gone, for "Song.rawdawg".
    static DEAD: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| format!("999999999-1000-0123abcd-{}", name_tag("Song.rawdawg")));

    fn bin(root: &Path) -> TestTrash {
        TestTrash { bin: root.join("bin"), refuse: false, got: Mutex::new(vec![]) }
    }

    #[test]
    fn recovery_finishes_only_an_authorized_swap_with_the_whole_copy() {
        use TxState::*;
        // between the renames, authorized, the whole copy: the swap is finished
        for state in [Authorized, Installed] {
            let root = tmp(&format!("recover-forward-{state:?}"));
            let (song, ..) = interrupted(&root, &DEAD, false, true, true, Some(state));
            let t = bin(&root);
            assert!(clean_leftovers(&root, &t).is_empty());
            assert_eq!(load_project_dir(&song).unwrap().name, "New work", "{state:?}: the copy is in place");
            assert_eq!(names(&root), vec!["Song.rawdawg"], "{state:?}");
            assert_eq!(load_project_dir(&t.got.lock().unwrap()[0]).unwrap().name, "Old", "{state:?}: the old one in the trash");
        }
        // only staged (the folder moved aside was never checked: it may have been saved over since):
        // the old project goes back, the copy to the trash
        let root = tmp("recover-not-authorized");
        let (song, ..) = interrupted(&root, &DEAD, false, true, true, Some(Staged));
        save_project_dir(&root.join(format!("{TX_PREFIX}{}{REPLACED}", *DEAD)), &project("Saved elsewhere")).unwrap();
        let t = bin(&root);
        assert!(clean_leftovers(&root, &t).is_empty());
        assert_eq!(load_project_dir(&song).unwrap().name, "Saved elsewhere", "the changed project is back, not replaced");
        assert_eq!(load_project_dir(&t.got.lock().unwrap()[0]).unwrap().name, "New work", "the copy in the trash, not deleted");
        assert_eq!(names(&root), vec!["Song.rawdawg"]);
        // authorized, but the copy lost a sample (or changed): the old project goes back, the copy is
        // kept and reported
        let root = tmp("recover-incomplete");
        let (song, s, _, j) = interrupted(&root, &DEAD, false, true, true, Some(Authorized));
        fs::remove_file(s.join(sample_rel())).unwrap();
        let t = bin(&root);
        let problems = clean_leftovers(&root, &t);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(load_project_dir(&song).unwrap().name, "Old", "the complete original is back");
        assert!(s.is_dir() && j.is_file() && t.got.lock().unwrap().is_empty(), "the copy and its journal kept, nothing trashed");
        let root = tmp("recover-truncated");
        let (song, s, ..) = interrupted(&root, &DEAD, false, true, true, Some(Authorized));
        let bytes = fs::read(s.join(PROJECT_FILE)).unwrap();
        fs::write(s.join(PROJECT_FILE), &bytes[..bytes.len() / 2]).unwrap();
        assert_eq!(clean_leftovers(&root, &bin(&root)).len(), 1);
        assert_eq!(load_project_dir(&song).unwrap().name, "Old");
        // no journal at all: nothing was moved yet; a copy goes to the trash
        let root = tmp("recover-no-journal");
        let (song, ..) = interrupted(&root, &DEAD, true, true, false, None);
        let t = bin(&root);
        assert!(clean_leftovers(&root, &t).is_empty());
        assert_eq!((load_project_dir(&song).unwrap().name, t.got.lock().unwrap().len()), ("In place".to_owned(), 1));
        // a Save As that stopped before publishing (no journal, no folder): its copy to the trash
        let root = tmp("recover-unpublished");
        let (song, ..) = interrupted(&root, &DEAD, false, true, false, None);
        let t = bin(&root);
        assert!(clean_leftovers(&root, &t).is_empty());
        assert!(!song.exists() && t.got.lock().unwrap().len() == 1);
    }

    #[test]
    fn recovery_settles_finished_and_never_started_swaps_and_leaves_the_rest() {
        use TxState::*;
        // installed: the old project goes
        let root = tmp("recover-installed");
        let (song, s, ..) = interrupted(&root, &DEAD, false, true, true, Some(Installed));
        fs::rename(&s, &song).unwrap();
        let t = bin(&root);
        assert!(clean_leftovers(&root, &t).is_empty());
        assert_eq!((load_project_dir(&song).unwrap().name, names(&root)), ("New work".to_owned(), vec!["Song.rawdawg".to_owned()]));
        assert_eq!(t.got.lock().unwrap().len(), 1);
        assert!(!install_mark(&song, &DEAD).exists(), "its mark goes with the journal");
        // "installed", the copy in place lost a sample it was written with: kept
        let root = tmp("recover-installed-lost-sample");
        let (song, s, r, j) = interrupted(&root, &DEAD, false, true, true, Some(Installed));
        fs::rename(&s, &song).unwrap();
        fs::remove_file(song.join(sample_rel())).unwrap();
        assert_eq!(clean_leftovers(&root, &bin(&root)).len(), 1);
        assert!(r.is_dir() && j.is_file(), "the old project and the journal kept");
        // "installed", but the folder in place is not that copy (another project, no mark): kept
        let root = tmp("recover-installed-other");
        let (song, _, r, j) = interrupted(&root, &DEAD, true, false, true, Some(Installed));
        // (even holding the same sample: only the mark tells the copy apart)
        fs::write(song.join(sample_rel()), "RIFF and some samples").unwrap();
        assert_eq!(clean_leftovers(&root, &bin(&root)).len(), 1);
        assert!(song.is_dir() && r.is_dir() && j.is_file(), "both projects and the journal kept");
        // authorized, and the folder in place is the listed copy (it moved in before "installed"
        // was written): the same
        let root = tmp("recover-moved-in");
        let (song, s, r, _) = interrupted(&root, &DEAD, false, true, true, Some(Authorized));
        fs::rename(&s, &song).unwrap();
        let t = bin(&root);
        assert!(clean_leftovers(&root, &t).is_empty());
        assert!(!r.exists() && load_project_dir(&song).unwrap().name == "New work");
        // staged, never swapped: the copy goes, the project stays
        let root = tmp("recover-never");
        let (song, ..) = interrupted(&root, &DEAD, true, true, false, Some(Staged));
        let t = bin(&root);
        assert!(clean_leftovers(&root, &t).is_empty());
        assert_eq!((load_project_dir(&song).unwrap().name, names(&root)), ("In place".to_owned(), vec!["Song.rawdawg".to_owned()]));
        // states it cannot settle alone are left and reported: the folder in place and both helpers;
        // a journal of another transaction; a journal that names a path out of the folder; an old
        // project aside without its journal
        let root = tmp("recover-ambiguous");
        let (song, s, r, _) = interrupted(&root, &DEAD, true, true, true, Some(Authorized));
        assert_eq!(clean_leftovers(&root, &bin(&root)).len(), 1);
        assert!(song.is_dir() && s.is_dir() && r.is_dir());
        let root = tmp("recover-foreign");
        let (song, s, r, j) = interrupted(&root, &DEAD, false, true, true, None);
        let files = inventory(&s).unwrap();
        write_journal(
            &j,
            &Journal { tx: format!("1-1-00000000-{}", name_tag("Song.rawdawg")), target: "Song.rawdawg".into(), state: Authorized, files: files.clone(), missing: Vec::new() },
        )
        .unwrap();
        assert_eq!(clean_leftovers(&root, &bin(&root)).len(), 1);
        assert!(!song.exists() && s.is_dir() && r.is_dir(), "nothing moved");
        let escape = format!("rawdawg-escape-{}.rawdawg", std::process::id());
        let _ = fs::remove_dir_all(root.parent().unwrap().join(&escape));
        write_journal(&j, &Journal { tx: DEAD.clone(), target: format!("../{escape}"), state: Authorized, files, missing: Vec::new() }).unwrap();
        assert_eq!(clean_leftovers(&root, &bin(&root)).len(), 1);
        assert!(!song.exists() && !root.parent().unwrap().join(&escape).exists(), "never outside the folder");
        let root = tmp("recover-no-journal-old");
        let (song, _, r, _) = interrupted(&root, &DEAD, false, false, true, None);
        assert_eq!(clean_leftovers(&root, &bin(&root)).len(), 1);
        assert!(!song.exists() && r.is_dir());
        // a refusing trash: the project is restored anyway and the copy stays where it is
        let root = tmp("recover-refusing");
        let (song, s, ..) = interrupted(&root, &DEAD, false, true, true, Some(Staged));
        let refusing = TestTrash { bin: root.join("bin"), refuse: true, got: Mutex::new(vec![]) };
        assert_eq!(clean_leftovers(&root, &refusing).len(), 1);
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
        let live = root.join(format!("{TX_PREFIX}{}-{}-fedcba98-{}{SAVING}", child.id(), crate::lock::now_ms(), name_tag("Song.rawdawg")));
        fs::create_dir_all(&live).unwrap();
        let foreign = [
            root.join(".rawdawg-tx-1-1000-xyz.replaced"),
            root.join("rawdawg-tx-1-1000-0123abcd.replaced"),
            root.join(".rawdawg-tx-1-1000-0123abcd.replaced.bak"),
            // (the format before name tags: not a transaction of this version)
            root.join(".rawdawg-tx-1-1000-0123abcd.replaced"),
            root.join(".Song.rawdawg.replaced-1-1000-0123abcd"),
        ];
        for f in &foreign {
            fs::create_dir_all(f).unwrap();
        }
        let trash = TestTrash { bin: root.join("bin"), refuse: false, got: Mutex::new(vec![]) };
        let problems = clean_leftovers(&root, &trash);
        let _ = child.kill();
        let _ = child.wait();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(live.exists(), "a running rawDAWg's replace is left alone");
        assert!(foreign.iter().all(|f| f.exists()), "look-alikes are not touched");
        assert!(trash.got.lock().unwrap().is_empty());
        assert!(song.join(PROJECT_FILE).is_file());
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
    fn recovery_keeps_out_of_a_replace_running_in_this_process() {
        let root = tmp("live-here");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let trash = TestTrash { bin: root.join("bin"), refuse: false, got: Mutex::new(vec![]) };
        // a tidy-up (another save's, in this process) runs while this replace has its copy and
        // journal written (before it claims the folder for its swap)
        let check = check_replace(None, &song).unwrap();
        let seen = Mutex::new(Vec::new());
        let r = replace_with_hooks(
            None,
            check,
            &project("New"),
            &[],
            &|| {
                let staging: Vec<PathBuf> = fs::read_dir(&root).unwrap().flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().ends_with(SAVING)).collect();
                assert_eq!(staging.len(), 1, "the new copy is there");
                assert!(clean_leftovers(&root, &trash).is_empty());
                seen.lock().unwrap().push(staging[0].is_dir());
            },
            &|| {},
        )
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![true], "the running replace's copy was left alone");
        assert!(trash.got.lock().unwrap().is_empty(), "nothing went to the trash meanwhile");
        assert_eq!(load_project_dir(&song).unwrap().name, "New");
        // its old project, not yet in the trash, is left alone too until it is let go
        assert!(clean_leftovers(&root, &trash).is_empty());
        assert!(r.old.is_dir(), "kept for its own trash step");
        let old = r.old.clone();
        drop(r);
        assert!(clean_leftovers(&root, &trash).is_empty());
        assert!(!old.exists(), "a later tidy-up takes it once let go");
        assert_eq!(trash.got.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_save_after_the_journal_or_just_before_the_first_rename_stops_the_replace() {
        // after the journal, before the check: the check sees it
        let root = tmp("late-save-check");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let check = check_replace(None, &song).unwrap();
        let mut late = project("Saved late");
        late.revision = 7;
        let renamed = std::sync::atomic::AtomicBool::new(false);
        let r = replace_with_hooks(None, check, &project("New"), &[], &|| save_project_dir(&song, &late).unwrap(), &|| renamed.store(true, std::sync::atomic::Ordering::Relaxed));
        assert!(matches!(r, Err(PersistError::ReplaceTargetChanged(_))), "{:?}", r.err());
        assert!(!renamed.load(std::sync::atomic::Ordering::Relaxed), "stopped before touching the folder");
        assert_eq!(load_project_dir(&song).unwrap().name, "Saved late", "the late revision stays in place");
        assert_eq!(names(&root), vec!["Song.rawdawg"]);
        // after the check, just before the first rename: the folder moved aside is checked and put back
        let root = tmp("late-save-rename");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let check = check_replace(None, &song).unwrap();
        let r = replace_with_hooks(None, check, &project("New"), &[], &|| {}, &|| {
            // until the folder moved aside is checked, the journal does not let recovery swap
            let journal = fs::read_dir(&root).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(JOURNAL)).unwrap();
            assert_eq!(read_journal(&journal).unwrap().state, TxState::Staged);
            save_project_dir(&song, &late).unwrap()
        });
        assert!(matches!(r, Err(PersistError::ReplaceTargetChanged(_))), "{:?}", r.err());
        assert_eq!(load_project_dir(&song).unwrap().name, "Saved late", "put back, not swapped out");
        assert_eq!(names(&root), vec!["Song.rawdawg"]);
        assert!(ProjectLock::read(&song).is_none(), "our lock let go");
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
    fn any_valid_project_name_round_trips_through_save_as_replace_and_the_trash() {
        let root = tmp("names");
        let current = project("Current");
        let long = format!("{}.rawdawg", "x".repeat(247));
        assert_eq!(long.len(), 255, "the longest name a folder can have");
        for name in [long.as_str(), "Take.saving-mix.rawdawg", "Mix.replaced-2.rawdawg", "A.replace-1.json.rawdawg", ".rawdawg-tx-1-1-abcdef12.saving.rawdawg"] {
            let dst = root.join(name);
            // a new project
            let lock = crate::persist::save_as_locked(None, &dst, &current).unwrap_or_else(|e| panic!("{name}: {e}"));
            drop(lock);
            assert_eq!(load_project_dir(&dst).unwrap().name, "Current", "{name}");
            // replaced, and the old one to the trash
            let check = check_replace(None, &dst).unwrap();
            let r = replace_with(None, check, &project("Newer")).unwrap_or_else(|e| panic!("{name}: {e}"));
            let t = bin(&root);
            trash_replaced(&t, &r.old).unwrap_or_else(|e| panic!("{name}: {e}"));
            drop(r);
            assert_eq!(load_project_dir(&dst).unwrap().name, "Newer", "{name}");
            assert!(clean_leftovers(&root, &t).is_empty(), "{name}");
            fs::remove_dir_all(&dst).unwrap();
        }
        assert!(names(&root).is_empty(), "nothing left: {:?}", names(&root));
    }

    #[test]
    fn an_installed_copy_that_no_longer_reads_keeps_the_old_project() {
        let root = tmp("installed-unreadable");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        // a real replace, its trash step refused (the old project and the journal stay)
        let check = check_replace(None, &song).unwrap();
        let r = replace_with(None, check, &project("New")).unwrap();
        let refusing = TestTrash { bin: root.join("bin"), refuse: true, got: Mutex::new(vec![]) };
        assert!(trash_replaced(&refusing, &r.old).is_err());
        let (old, lock) = (r.old.clone(), r.lock);
        drop(r.active);
        drop(lock);
        // the installed project's manifest becomes unreadable
        fs::write(song.join(PROJECT_FILE), "{ broken").unwrap();
        let t = bin(&root);
        let problems = clean_leftovers(&root, &t);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(old.join(PROJECT_FILE).is_file() && t.got.lock().unwrap().is_empty(), "the only readable project is kept");
        // once it reads again (saved since: the manifest may change, the mark stays), it is settled
        save_project_dir(&song, &project("New, saved again")).unwrap();
        assert!(clean_leftovers(&root, &t).is_empty(), "readable and marked: settled");
        assert!(!old.exists() && t.got.lock().unwrap().len() == 1);
        assert_eq!(names(&root), vec!["Song.rawdawg"]);
    }

    #[test]
    fn a_swap_that_fails_halfway_ends_as_its_journal_says() {
        let fresh = |name: &str| {
            let root = tmp(name);
            let song = root.join("Song.rawdawg");
            save_project_dir(&song, &project("Old")).unwrap();
            let check = check_replace(None, &song).unwrap();
            (root, song, check)
        };
        let journal_state = |root: &Path| {
            let j = fs::read_dir(root).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(JOURNAL)).unwrap();
            read_journal(&j).unwrap().state
        };
        // the copy cannot move in, the old one cannot move back: called off (journal "staged"), and
        // the next tidy-up puts the old project back
        let (root, song, check) = fresh("halfway-restore");
        let r = replace_with_failing(None, check, &project("New"), &[Step::MoveNewIn, Step::Restore]);
        assert!(matches!(&r, Err(PersistError::ReplacePending(m)) if m.contains("puts the old one back")), "{:?}", r.err());
        assert!(!song.exists());
        assert_eq!(journal_state(&root), TxState::Staged);
        let t = bin(&root);
        assert!(clean_leftovers(&root, &t).is_empty());
        assert_eq!(load_project_dir(&song).unwrap().name, "Old", "as the outcome said");
        assert_eq!((names(&root), t.got.lock().unwrap().len()), (vec!["Song.rawdawg".to_owned()], 1));
        // ... and it cannot even be called off: the journal still says go ahead, so does the outcome,
        // nothing is undone, and the next tidy-up finishes it
        for (name, fail) in [("halfway-finish", vec![Step::MoveNewIn, Step::Reset, Step::Restore]), ("halfway-unrecorded", vec![Step::MoveNewIn, Step::Reset])] {
            let (root, song, check) = fresh(name);
            let r = replace_with_failing(None, check, &project("New"), &fail);
            assert!(matches!(&r, Err(PersistError::ReplacePending(m)) if m.contains("finishes the replace")), "{name}: {:?}", r.err());
            assert!(!song.exists(), "{name}: not undone against the journal");
            assert_eq!(journal_state(&root), TxState::Authorized, "{name}");
            let t = bin(&root);
            assert!(clean_leftovers(&root, &t).is_empty(), "{name}");
            assert_eq!(load_project_dir(&song).unwrap().name, "New", "{name}: as the outcome said");
            assert_eq!(load_project_dir(&t.got.lock().unwrap()[0]).unwrap().name, "Old", "{name}: the old one in the trash");
            assert_eq!(names(&root), vec!["Song.rawdawg"], "{name}");
        }
        // the copy cannot move in but the old one goes back: an ordinary failure, nothing left
        let (root, song, check) = fresh("halfway-back");
        let r = replace_with_failing(None, check, &project("New"), &[Step::MoveNewIn]);
        assert!(matches!(r, Err(PersistError::Io { .. })));
        assert_eq!((load_project_dir(&song).unwrap().name, names(&root)), ("Old".to_owned(), vec!["Song.rawdawg".to_owned()]));
    }

    #[test]
    fn the_first_trash_step_after_a_replace_checks_the_installed_copy_too() {
        let root = tmp("first-disposal");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let check = check_replace(None, &song).unwrap();
        let r = replace_with(None, check, &project("New")).unwrap();
        // the installed project stops reading before its old one is thrown away
        let manifest = fs::read(song.join(PROJECT_FILE)).unwrap();
        fs::write(song.join(PROJECT_FILE), "{ broken").unwrap();
        let t = bin(&root);
        let refused = trash_replaced(&t, &r.old);
        assert!(refused.as_ref().is_err_and(|e| e.contains("no longer reads")), "{refused:?}");
        assert!(r.old.join(PROJECT_FILE).is_file() && t.got.lock().unwrap().is_empty(), "the only readable project is kept");
        let journal = fs::read_dir(&root).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(JOURNAL));
        assert!(journal.is_some(), "and its journal");
        // once it reads again, the same call disposes of the old project
        fs::write(song.join(PROJECT_FILE), manifest).unwrap();
        trash_replaced(&t, &r.old).unwrap();
        assert!(!r.old.exists() && t.got.lock().unwrap().len() == 1);
        // a journal that never got past "staged" never lets it go
        let root = tmp("first-disposal-staged");
        let (song, s, r, j) = interrupted(&root, &DEAD, false, true, true, Some(TxState::Staged));
        fs::rename(&s, &song).unwrap();
        assert!(trash_replaced(&bin(&root), &r).is_err());
        assert!(r.is_dir() && j.is_file());
    }

    #[test]
    fn the_old_project_stays_while_the_installed_copy_misses_plugin_state_it_was_written_with() {
        use rawdawg_types::b64;
        let root = tmp("plugin-state-disposal");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        // the replacing project holds a hosted plugin whose state is too large to stay inline
        let blob: Vec<u8> = (0..64 * 1024).map(|i| (i as u8).wrapping_mul(31)).collect();
        let mut new = project("New");
        let mut inst = crate::model::Instance::external(crate::model::PluginFormat::Vst3, "ABCD", "Big Synth", "Vendor", "1.0", None);
        inst.state = serde_json::json!({ "format": "vst3", "plugin_id": "ABCD", "vst3_component_b64": b64::encode(&blob) });
        new.channels[0].instrument = inst;
        let check = check_replace(None, &song).unwrap();
        let r = replace_with(None, check, &new).unwrap();
        let state_files: Vec<PathBuf> = fs::read_dir(song.join("plugin-state")).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(state_files.len(), 1, "the state went out of line");
        assert!(load_project_dir(&song).is_ok());
        // the state file goes missing (the project still loads, with a stand-in)
        let kept = fs::read(&state_files[0]).unwrap();
        fs::remove_file(&state_files[0]).unwrap();
        assert!(load_project_dir(&song).is_ok(), "loading allows the stand-in");
        let t = bin(&root);
        assert!(trash_replaced(&t, &r.old).is_err(), "but the old project is not thrown away for it");
        assert!(r.old.is_dir() && t.got.lock().unwrap().is_empty());
        // damaged instead of missing: the same
        fs::write(&state_files[0], b"not the state").unwrap();
        assert!(trash_replaced(&t, &r.old).is_err());
        // whole again: it goes
        fs::write(&state_files[0], &kept).unwrap();
        trash_replaced(&t, &r.old).unwrap();
        assert!(!r.old.exists());
        // a reference that was already broken when the copy was staged (the source used a stand-in
        // too) does not hold the old project back
        let root = tmp("plugin-state-already-missing");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let src = root.join("Source.rawdawg");
        save_project_dir(&src, &new).unwrap();
        for f in fs::read_dir(src.join("plugin-state")).unwrap().flatten() {
            fs::remove_file(f.path()).unwrap();
        }
        // (opened with the state file gone: the reference stays, a stand-in plays)
        let from_src = load_project_dir(&src).unwrap();
        let check = check_replace(Some(&src), &song).unwrap();
        let r = replace_with(Some(&src), check, &from_src).unwrap();
        assert!(fs::read_dir(song.join("plugin-state")).unwrap().next().is_none(), "nothing to copy");
        trash_replaced(&bin(&root), &r.old).unwrap();
        assert!(!r.old.exists());
    }

    #[test]
    fn a_reference_a_later_save_added_and_then_lost_keeps_the_old_project() {
        use rawdawg_types::b64;
        let root = tmp("later-reference");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let check = check_replace(None, &song).unwrap();
        let r = replace_with(None, check, &project("New")).unwrap();
        // the first trash attempt fails; then the installed project is saved again with a plugin
        // whose large state goes out of line, and that new file is lost
        let refusing = TestTrash { bin: root.join("bin"), refuse: true, got: Mutex::new(vec![]) };
        assert!(trash_replaced(&refusing, &r.old).is_err());
        let mut later = load_project_dir(&song).unwrap();
        let mut inst = crate::model::Instance::external(crate::model::PluginFormat::Vst3, "ABCD", "Big Synth", "Vendor", "1.0", None);
        let blob: Vec<u8> = (0..64 * 1024).map(|i| (i as u8).wrapping_mul(7)).collect();
        inst.state = serde_json::json!({ "format": "vst3", "plugin_id": "ABCD", "vst3_component_b64": b64::encode(&blob) });
        later.channels[0].instrument = inst;
        save_project_dir(&song, &later).unwrap();
        let state = fs::read_dir(song.join("plugin-state")).unwrap().flatten().map(|e| e.path()).next().unwrap();
        fs::remove_file(&state).unwrap();
        let t = bin(&root);
        assert!(trash_replaced(&t, &r.old).is_err(), "not on the list of what was missing at staging");
        assert!(r.old.is_dir() && t.got.lock().unwrap().is_empty());
        // ... unreadable rather than missing: kept as well
        fs::create_dir(&state).unwrap();
        assert!(trash_replaced(&t, &r.old).is_err());
        fs::remove_dir(&state).unwrap();
        // back: it goes
        fs::write(&state, &blob).unwrap();
        trash_replaced(&t, &r.old).unwrap();
        assert!(!r.old.exists());
    }

    /// `root/<name>.rawdawg` holding the fixture's sample (as a project's asset).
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

    #[test]
    fn a_damaged_file_in_the_new_copy_never_replaces_or_trashes_a_good_one() {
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
        // recovery: an authorized swap whose copy was listed with the damaged bytes (the list
        // describes what was staged, not what the project needs): the old project goes back
        let root = tmp("damaged-copy-recovery");
        let (song, s, _, j) = interrupted(&root, &DEAD, false, true, true, Some(TxState::Authorized));
        fs::write(s.join(sample_rel()), damaged).unwrap();
        let mut journal = read_journal(&j).unwrap();
        journal.files = inventory(&s).unwrap();
        write_journal(&j, &journal).unwrap();
        assert!(holds(&s, &journal.files), "the copy matches its list");
        let t = bin(&root);
        assert_eq!(clean_leftovers(&root, &t).len(), 1, "reported");
        assert_eq!(load_project_dir(&song).unwrap().name, "Old", "the old project is back in place");
        assert!(s.is_dir() && j.is_file() && t.got.lock().unwrap().is_empty(), "the copy kept, nothing trashed");
        // a finished swap goes through the same disposal check: a copy without the mark that
        // proves it is moved in, but the old project is kept
        let root = tmp("recovery-disposal-check");
        let (song, s, r, j) = interrupted(&root, &DEAD, false, true, true, Some(TxState::Authorized));
        fs::remove_file(install_mark(&s, &DEAD)).unwrap();
        let t = bin(&root);
        assert_eq!(clean_leftovers(&root, &t).len(), 1);
        assert_eq!(load_project_dir(&song).unwrap().name, "New work");
        assert!(r.is_dir() && j.is_file() && t.got.lock().unwrap().is_empty(), "the old project and its journal kept");
    }

    #[test]
    fn disposal_checks_plugin_state_as_the_loader_does_including_its_declared_length() {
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
        let r = replace_with(None, check, &new).unwrap();
        // the manifest declares one byte more than the (intact) file holds: the loader rejects it
        let manifest = fs::read(song.join(PROJECT_FILE)).unwrap();
        let declare = |bytes: u64| {
            let mut v: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
            let state = &mut v["channels"][0]["instrument"]["state"]["vst3_component_b64"];
            assert_eq!(state["bytes"].as_u64(), Some(blob.len() as u64), "{state}");
            state["bytes"] = bytes.into();
            fs::write(song.join(PROJECT_FILE), serde_json::to_vec_pretty(&v).unwrap()).unwrap();
        };
        declare(blob.len() as u64 + 1);
        let loaded = load_project_dir(&song).unwrap();
        assert!(crate::plugin_state::unresolved_reference(&loaded.channels[0].instrument.state).is_some(), "the loader keeps the reference");
        let t = bin(&root);
        assert!(trash_replaced(&t, &r.old).is_err(), "so the old project is kept");
        assert!(r.old.is_dir() && t.got.lock().unwrap().is_empty());
        // and over the size limit
        declare(crate::plugin_state::MAX_STATE_FILE_BYTES + 1);
        assert!(trash_replaced(&t, &r.old).is_err());
        fs::write(song.join(PROJECT_FILE), manifest).unwrap();
        trash_replaced(&t, &r.old).unwrap();
        assert!(!r.old.exists());
    }

    #[test]
    fn a_save_into_the_name_of_an_interrupted_replace_settles_it_first() {
        // a crash between the renames left "Song.rawdawg" absent; an unrelated project is saved there
        let root = tmp("pending-name");
        let (song, s, r, _) = interrupted(&root, &DEAD, false, true, true, Some(TxState::Authorized));
        let unrelated = project("Unrelated");
        // straight to the publication: refused while the replace is not settled (also through the
        // plain public Save As, which takes the same path)
        assert!(matches!(crate::persist::save_as_locked(None, &song, &unrelated), Err(PersistError::ReplacePending(_))));
        assert!(matches!(crate::persist::save_as(None, &song, &unrelated), Err(PersistError::ReplacePending(_))));
        assert!(!song.exists() && s.is_dir() && r.is_dir(), "nothing touched");
        // the save as rawDAWg runs it: the replace is finished first, then the name is taken: asked again
        let t = bin(&root);
        let saved = settled(None, &song, &unrelated, None, &t);
        assert!(matches!(&saved, Err(PersistError::ReplaceTargetChanged(p)) if *p == song), "{:?}", saved.err());
        assert_eq!(load_project_dir(&song).unwrap().name, "New work", "the interrupted replace was finished");
        assert_eq!(names(&root), vec!["Song.rawdawg"]);
        assert_eq!(load_project_dir(&t.got.lock().unwrap()[0]).unwrap().name, "Old");
        // the question answered: the replace of what is there now goes through
        let check = check_replace(None, &song).unwrap();
        let Settled { replaced: old, lock: _lock, .. } = settled(None, &song, &unrelated, Some(check), &t).unwrap();
        assert_eq!(load_project_dir(&song).unwrap().name, "Unrelated");
        assert!(old.is_some());
        // a replace still under way into that name (here: running in this process; recovery keeps
        // out of it, as of another running rawDAWg's): nothing is saved there
        let root = tmp("pending-name-live");
        let live = format!("{}-{}-0123abcd-{}", std::process::id(), crate::lock::now_ms(), name_tag("Song.rawdawg"));
        let (song, s, r, _) = interrupted(&root, &live, false, true, true, Some(TxState::Authorized));
        let _running = ActiveTx::new(live.clone());
        let saved = settled(None, &song, &unrelated, None, &bin(&root));
        assert!(matches!(saved, Err(PersistError::ReplacePending(_))), "{:?}", saved.err());
        assert!(!song.exists() && s.is_dir() && r.is_dir());
        // a copy staged for a project that has gone since (never swapped): it goes to the trash, so
        // the name is not held up for good
        let root = tmp("pending-name-staged");
        let (song, ..) = interrupted(&root, &DEAD, false, true, false, Some(TxState::Staged));
        let t = bin(&root);
        let Settled { lock, .. } = settled(None, &song, &unrelated, None, &t).unwrap();
        drop(lock);
        assert_eq!(load_project_dir(&song).unwrap().name, "Unrelated");
        assert_eq!((names(&root), t.got.lock().unwrap().len()), (vec!["Song.rawdawg".to_owned()], 1));
        // a free name with no transaction is saved as before
        let Settled { lock, .. } = settled(None, &root.join("Other.rawdawg"), &unrelated, None, &bin(&root)).unwrap();
        drop(lock);
        assert_eq!(load_project_dir(&root.join("Other.rawdawg")).unwrap().name, "Unrelated");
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
    fn a_name_stays_reserved_while_its_journal_cannot_be_read() {
        let root = tmp("unreadable-journal");
        let (song, s, r, j) = interrupted(&root, &DEAD, false, true, true, Some(TxState::Authorized));
        let journal = fs::read(&j).unwrap();
        fs::write(&j, "{ not json").unwrap();
        let unrelated = project("Unrelated");
        let t = bin(&root);
        let saved = settled(None, &song, &unrelated, None, &t);
        assert!(matches!(&saved, Err(PersistError::ReplacePending(m)) if m.contains("not settled")), "{:?}", saved.err());
        assert!(matches!(crate::persist::save_as_locked(None, &song, &unrelated), Err(PersistError::ReplacePending(_))));
        assert!(!song.exists() && s.is_dir() && r.is_dir() && t.got.lock().unwrap().is_empty(), "nothing moved");
        // other names in that folder are not held up
        let Settled { lock, .. } = settled(None, &root.join("Other.rawdawg"), &unrelated, None, &t).unwrap();
        drop(lock);
        // readable again: recovery finishes the replace, and the name is then a question of its own
        fs::write(&j, journal).unwrap();
        let saved = settled(None, &song, &unrelated, None, &t);
        assert!(matches!(saved, Err(PersistError::ReplaceTargetChanged(_))), "{:?}", saved.err());
        assert_eq!(load_project_dir(&song).unwrap().name, "New work");
    }

    #[test]
    fn replacing_again_keeps_an_unfinished_earlier_replace_visible_instead_of_cutting_it_loose() {
        let root = tmp("replace-again");
        let (song, _) = with_sample(&root, "Song");
        // the first replace: the old project cannot go to the trash, and the installed copy then
        // fails its check (its sample is gone): recovery keeps the old project and its journal
        let (src, first) = with_sample(&root, "First");
        let check = check_replace(Some(&src), &song).unwrap();
        let refusing = TestTrash { bin: root.join("bin"), refuse: true, got: Mutex::new(vec![]) };
        let Settled { replaced, lock, .. } = settled(Some(&src), &song, &first, Some(check), &refusing).unwrap();
        drop(lock);
        let (old, _active) = replaced.unwrap();
        assert!(trash_replaced(&refusing, &old).is_err());
        drop(_active);
        fs::remove_file(song.join(sample_rel())).unwrap();
        let t = bin(&root);
        assert_eq!(clean_leftovers(&root, &t).len(), 1, "kept and reported");
        assert!(old.is_dir());
        // a replace straight away is refused: the earlier one is not settled
        let second = project("Second");
        assert!(matches!(replace_with(None, check_replace(None, &song).unwrap(), &second), Err(PersistError::ReplacePending(_))));
        // through the save: the earlier replace ends with its old project kept, visible, and said,
        // also when the save itself then fails (here: a project that does not validate)
        let mut invalid = second.clone();
        invalid.ppq = 1;
        let SaveReport { result, kept } = save_as_settled(None, &song, &invalid, Some(check_replace(None, &song).unwrap()), &t);
        assert!(result.is_err());
        assert_eq!(kept, vec![root.join("Song (kept by an unfinished replace).rawdawg")], "reported though the save failed");
        assert_eq!(load_project_dir(&song).unwrap().name, "First", "the project there is unchanged");
        let SaveReport { result, kept: none } = save_as_settled(None, &song, &second, Some(check_replace(None, &song).unwrap()), &t);
        let Settled { replaced, lock } = result.unwrap();
        drop(lock);
        assert!(none.is_empty(), "ended once");
        assert_eq!(load_project_dir(&kept[0]).unwrap().name, "Song", "the first old project");
        assert_eq!(fs::read(kept[0].join(sample_rel())).unwrap(), SAMPLE, "with its sample");
        assert!(!old.exists());
        let (mid, _active) = replaced.unwrap();
        trash_replaced(&t, &mid).unwrap();
        assert_eq!(load_project_dir(&song).unwrap().name, "Second");
        let mut expected = vec!["First.rawdawg".to_owned(), "Song (kept by an unfinished replace).rawdawg".to_owned(), "Song.rawdawg".to_owned()];
        expected.sort();
        assert_eq!(names(&root), expected, "no transaction left");
        // one still running is never cut loose
        let (song, ..) = (root.join("Song.rawdawg"), ());
        let running = Tx::new(&song);
        fs::create_dir(&running.replaced).unwrap();
        // (its journal reads and names the target: only its running keeps it from ending)
        write_journal(&running.journal, &Journal { tx: running.id.clone(), target: "Song.rawdawg".into(), state: TxState::Installed, files: Vec::new(), missing: Vec::new() })
            .unwrap();
        let r = settled(None, &song, &project("Third"), Some(check_replace(None, &song).unwrap()), &t);
        assert!(matches!(r, Err(PersistError::ReplacePending(_))), "{:?}", r.err());
        assert!(running.replaced.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_listed_keeps_every_name_in_it_reserved() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp("unlistable");
        let (song, s, r, _) = interrupted(&root, &DEAD, false, true, true, Some(TxState::Authorized));
        let unrelated = project("Unrelated");
        // write and search allowed, listing not
        fs::set_permissions(&root, fs::Permissions::from_mode(0o300)).unwrap();
        if fs::read_dir(&root).is_ok() {
            // running as root: permissions deny nothing
            fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let saved = settled(None, &song, &unrelated, None, &bin(&root));
        let direct = crate::persist::save_as(None, &song, &unrelated);
        let other = settled(None, &root.join("Other.rawdawg"), &unrelated, None, &bin(&root));
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(&saved, Err(PersistError::ReplacePending(m)) if m.contains("cannot be read")), "{:?}", saved.err());
        assert!(matches!(direct, Err(PersistError::ReplacePending(_))), "{:?}", direct.err());
        assert!(other.is_err(), "no name in it can be shown to be free");
        assert!(!song.exists() && s.is_dir() && r.is_dir(), "nothing published, nothing moved");
        // readable again: the replace is finished as usual
        assert!(clean_leftovers(&root, &bin(&root)).is_empty());
        assert_eq!(load_project_dir(&song).unwrap().name, "New work");
    }

    #[test]
    fn a_save_a_replace_and_recovery_never_change_a_folders_names_at_once() {
        // (a claim from another thread of this process waits as one from another rawDAWg does:
        // each opens the claim file anew)
        let root = tmp("claim-replace");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let pending = Mutex::new(Some(check_replace(None, &song).unwrap()));
        let (journaled, wait) = std::sync::mpsc::channel();
        let (published, replaced) = std::thread::scope(|s| {
            let running = Mutex::new(None);
            // a Save As into the name, checked free and claimed: a replace of it starts meanwhile
            let published = save_as_new_hooked(None, &song, &project("Unrelated"), &[], &|| {
                let check = pending.lock().unwrap().take().unwrap();
                let journaled = journaled.clone();
                *running.lock().unwrap() =
                    Some(s.spawn(move || replace_with_hooks(None, check, &project("Replacement"), &[], &|| journaled.send(()).unwrap(), &|| {}).map(|r| r.old)));
                wait.recv().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(500));
                assert_eq!(load_project_dir(&song).unwrap().name, "Old", "the replace waits: nothing moved aside while the save holds the folder");
            });
            (published, running.lock().unwrap().take().unwrap().join().unwrap())
        });
        // the save never lands in the gap of the swap; the replace then goes through whole
        assert!(matches!(published, Err(PersistError::Collision(_))), "{:?}", published.err());
        let old = replaced.unwrap();
        assert_eq!(load_project_dir(&song).unwrap().name, "Replacement");
        assert_eq!(load_project_dir(&old).unwrap().name, "Old");
        trash_replaced(&bin(&root), &old).unwrap();
        assert_eq!(names(&root), vec!["Song.rawdawg"]);

        // recovery of another name in the folder waits for a publication too
        let root = tmp("claim-recovery");
        let (song, s, r, _) = interrupted(&root, &DEAD, false, true, true, Some(TxState::Authorized));
        let other = root.join("Other.rawdawg");
        let lock = std::thread::scope(|sc| {
            let running = Mutex::new(None);
            let lock = save_as_new_hooked(None, &other, &project("Other"), &[], &|| {
                let root = root.clone();
                *running.lock().unwrap() = Some(sc.spawn(move || clean_leftovers(&root, &bin(&root))));
                std::thread::sleep(std::time::Duration::from_millis(500));
                assert!(!song.exists() && s.is_dir() && r.is_dir(), "recovery waits for the claim");
            });
            assert!(running.lock().unwrap().take().unwrap().join().unwrap().is_empty());
            lock
        });
        drop(lock.unwrap());
        assert_eq!(load_project_dir(&song).unwrap().name, "New work", "finished once the folder was free");
        assert_eq!(load_project_dir(&other).unwrap().name, "Other");
    }

    #[test]
    fn keeping_an_unfinished_replaces_folders_never_takes_a_name_another_replace_needs() {
        let root = tmp("kept-name-reserved");
        let (song, _) = with_sample(&root, "Song");
        // the first replace of Song: its old project could not go to the trash, and then could
        // not be thrown away (the copy in place lost its sample): kept with its journal
        let (src, first) = with_sample(&root, "First");
        let refusing = TestTrash { bin: root.join("bin"), refuse: true, got: Mutex::new(vec![]) };
        let Settled { replaced, lock } = settled(Some(&src), &song, &first, Some(check_replace(Some(&src), &song).unwrap()), &refusing).unwrap();
        drop(lock);
        let (old, active) = replaced.unwrap();
        drop(active);
        fs::remove_file(song.join(sample_rel())).unwrap();
        // a second replace, of the name the first one's folders would be kept under, stopped
        // between its renames (authorized, the whole copy staged), its journal unreadable for now
        let kept_name = "Song (kept by an unfinished replace).rawdawg";
        let tx = format!("999999999-1000-0badc0de-{}", name_tag(kept_name));
        let kept_at = root.join(kept_name);
        let (s, r, j) = (tx_path(&kept_at, &tx, SAVING), tx_path(&kept_at, &tx, REPLACED), tx_path(&kept_at, &tx, JOURNAL));
        save_project_dir(&s, &project("Kept new")).unwrap();
        fs::write(install_mark(&s, &tx), "").unwrap();
        save_project_dir(&r, &project("Kept old")).unwrap();
        let files = inventory(&s).unwrap();
        write_journal(&j, &Journal { tx: tx.clone(), target: kept_name.into(), state: TxState::Authorized, files, missing: Vec::new() }).unwrap();
        let journal = fs::read(&j).unwrap();
        fs::write(&j, "{ not json").unwrap();
        // replacing Song again keeps the first replace's old project under a name nobody needs
        let t = bin(&root);
        let SaveReport { result, kept } = save_as_settled(None, &song, &project("Second"), Some(check_replace(None, &song).unwrap()), &t);
        let Settled { replaced, lock } = result.unwrap();
        drop(lock);
        let second_kept = root.join("Song (kept by an unfinished replace 2).rawdawg");
        assert_eq!(kept, vec![second_kept.clone()]);
        assert!(!old.exists() && !kept_at.exists(), "the reserved name stays free");
        assert_eq!(load_project_dir(&second_kept).unwrap().name, "Song", "the first old project");
        let (mid, _active) = replaced.unwrap();
        trash_replaced(&t, &mid).unwrap();
        // its journal readable again: the second replace still finishes
        fs::write(&j, journal).unwrap();
        assert!(clean_leftovers(&root, &t).is_empty());
        assert_eq!(load_project_dir(&kept_at).unwrap().name, "Kept new");
        assert!(!s.exists() && !r.exists() && !j.exists());
        assert_eq!(load_project_dir(&song).unwrap().name, "Second");
    }

    #[test]
    fn a_replace_checks_the_name_again_once_it_holds_the_folder() {
        let root = tmp("claim-recheck");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let check = check_replace(None, &song).unwrap();
        // while this replace writes its copy, another rawDAWg's replace of the name stops halfway
        let theirs = (tx_path(&song, &DEAD, REPLACED), tx_path(&song, &DEAD, JOURNAL));
        let r = replace_with_hooks(
            None,
            check,
            &project("New"),
            &[],
            &|| {
                save_project_dir(&theirs.0, &project("Theirs")).unwrap();
                write_journal(&theirs.1, &Journal { tx: DEAD.clone(), target: "Song.rawdawg".into(), state: TxState::Installed, files: Vec::new(), missing: Vec::new() }).unwrap();
            },
            &|| {},
        );
        assert!(matches!(&r, Err(PersistError::ReplacePending(m)) if m.contains("not settled")), "{:?}", r.as_ref().err());
        assert_eq!(load_project_dir(&song).unwrap().name, "Old", "nothing swapped");
        let mut expected = vec![file_name(&theirs.0), file_name(&theirs.1), "Song.rawdawg".to_owned()];
        expected.sort();
        assert_eq!(names(&root), expected, "only our own copy and journal went");
    }

    fn file_name(p: &Path) -> String {
        p.file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn opening_or_writing_a_project_in_the_gap_of_a_swap_never_makes_its_folder_again() {
        // between the two renames (as another rawDAWg's replace, or a crash, leaves it): the
        // project's name is empty; an open resolved before it, a Save, an autosave or an import
        // fail there and make nothing
        let root = tmp("gap-open");
        let (song, s, r, _) = interrupted(&root, &DEAD, false, true, true, Some(TxState::Authorized));
        let wav = root.join("tone.wav");
        fs::write(&wav, SAMPLE).unwrap();
        assert!(ProjectLock::acquire(&song, false).is_err());
        assert!(crate::persist::save_project_in_place(&song, &project("Late")).is_err());
        assert!(crate::persist::autosave(&song, &project("Late")).is_err());
        assert!(crate::assets::import_asset(&song, &wav).is_err());
        assert!(!song.exists(), "the name stays empty");
        // so the swap still finishes
        assert!(clean_leftovers(&root, &bin(&root)).is_empty());
        assert_eq!(load_project_dir(&song).unwrap().name, "New work");
        assert!(!s.exists() && !r.exists());
        // a folder at the name that is not a project (any more) is not locked, nor written into
        let empty = root.join("Empty.rawdawg");
        fs::create_dir(&empty).unwrap();
        assert!(ProjectLock::acquire(&empty, false).is_err());
        assert_eq!(fs::read_dir(&empty).unwrap().count(), 0, "nothing made in it");
    }

    #[test]
    fn an_open_waits_for_a_replace_holding_the_folder_and_gives_up_after_a_while() {
        let root = tmp("open-waits");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &project("Old")).unwrap();
        let check = check_replace(None, &song).unwrap();
        let ours = check.lock.info.clone();
        let opened = std::sync::atomic::AtomicBool::new(false);
        let r = std::thread::scope(|sc| {
            let running = Mutex::new(None);
            let r = replace_with_hooks(None, check, &project("New"), &[], &|| {}, &|| {
                // another window opens the project while this replace holds the folder for its swap
                let (song, opened) = (&song, &opened);
                *running.lock().unwrap() = Some(sc.spawn(move || {
                    let l = ProjectLock::acquire(song, false);
                    opened.store(true, std::sync::atomic::Ordering::SeqCst);
                    l.map(|l| l.info.clone())
                }));
                std::thread::sleep(std::time::Duration::from_millis(500));
                assert!(!opened.load(std::sync::atomic::Ordering::SeqCst), "the open waits for the swap");
                assert_eq!(ProjectLock::read(song), Some(ours.clone()), "and has written nothing");
            });
            // after the swap it meets the new project (here in the same process, whose locks are
            // never live for itself, so it takes that lock; another rawDAWg's would be refused)
            assert!(running.lock().unwrap().take().unwrap().join().unwrap().is_ok());
            r
        });
        let r = r.expect("the swap went through whole");
        assert_eq!(load_project_dir(&song).unwrap().name, "New");
        assert_eq!(load_project_dir(&r.old).unwrap().name, "Old");
        // held past the wait: the open fails and writes nothing
        let held = claim(&root).unwrap();
        let other = root.join("Other.rawdawg");
        save_project_dir(&other, &project("Other")).unwrap();
        let l = ProjectLock::acquire_within(&other, false, std::time::Duration::from_millis(200));
        assert!(matches!(&l, Err(crate::lock::LockError::Io(m)) if m.contains("another rawDAWg is moving projects")), "{:?}", l.as_ref().err());
        assert!(ProjectLock::read(&other).is_none());
        drop(held);
        assert!(ProjectLock::acquire(&other, false).is_ok());
    }
}
