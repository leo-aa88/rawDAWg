//! Directory project persistence with atomic manifest replacement.

use crate::model::Project;
use crate::validate::{ValidationError, validate};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const PROJECT_FILE: &str = "project.json";
/// Fixed-name marker written into every saved project folder so desktops can associate a
/// *file* with rawDAWg (folders cannot be associated by suffix). Opening it resolves to the
/// sibling `project.json`; its content is informational only and never read as a path.
pub const PROJECT_MARKER: &str = "project.rawdawg";
const MARKER_TEXT: &str = "rawDAWg project. Open this file (or the folder) with rawDAWg; the project itself is project.json next to it.\n";
pub const ASSETS_DIR: &str = "assets/sha256";
pub const PLUGIN_STATE_DIR: &str = "plugin-state";
pub const RECOVERY_DIR: &str = "recovery";
pub const CACHE_DIR: &str = "cache";
const PREVIOUS_MANIFEST: &str = "recovery/project.previous.json";

#[derive(Debug, thiserror::Error)]
pub enum PersistError {
    #[error("I/O error at {path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error("{0} already exists and is not empty")]
    Collision(PathBuf),
    #[error("project file too large ({bytes} bytes, max {max})")]
    TooLarge { bytes: u64, max: usize },
    #[error("project.json is not valid JSON: {0}")]
    Json(String),
    #[error("project is invalid: {0}")]
    Invalid(#[from] ValidationError),
    #[error("{0} is not a project directory (missing project.json)")]
    NotAProject(PathBuf),
    #[error("{0}")]
    Replace(String),
    #[error("{0} changed or was taken by another rawDAWg after you agreed to replace it")]
    ReplaceTargetChanged(PathBuf),
    #[error("another rawDAWg is saving into {0}")]
    Reserved(PathBuf),
    /// A replace failed halfway and the old project could not be put back: both projects are
    /// kept, and the message says where each one is. Nothing is moved or deleted later on its own.
    #[error("{0}")]
    BothKept(String),
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> PersistError + '_ {
    move |source| PersistError::Io { path: path.to_path_buf(), source }
}

/// Resolve a user-supplied path (directory, `project.json`, or marker) to the project directory.
pub fn resolve_project_dir(path: &Path) -> Result<PathBuf, PersistError> {
    if path.is_dir() {
        if path.join(PROJECT_FILE).is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(PersistError::NotAProject(path.to_path_buf()));
    }
    if path.file_name().is_some_and(|n| n == PROJECT_FILE || n == PROJECT_MARKER)
        && let Some(parent) = path.parent()
        && path.is_file()
        && parent.join(PROJECT_FILE).is_file()
    {
        return Ok(parent.to_path_buf());
    }
    Err(PersistError::NotAProject(path.to_path_buf()))
}

/// Load and validate a project. Never rewrites anything on disk.
pub fn load_project_dir(path: &Path) -> Result<Project, PersistError> {
    let dir = resolve_project_dir(path)?;
    let file = dir.join(PROJECT_FILE);
    let meta = fs::metadata(&file).map_err(io(&file))?;
    if meta.len() > crate::MAX_PROJECT_JSON_BYTES as u64 {
        return Err(PersistError::TooLarge { bytes: meta.len(), max: crate::MAX_PROJECT_JSON_BYTES });
    }
    let bytes = fs::read(&file).map_err(io(&file))?;
    let mut project = parse_project(&bytes)?;
    // large plugin states saved beside the manifest; unreadable ones stay references and the
    // instance opens as a stand-in (crate::plugin_state)
    let _ = crate::plugin_state::inline(&dir, &mut project);
    Ok(project)
}

/// Parse and validate project JSON bytes.
pub fn parse_project(bytes: &[u8]) -> Result<Project, PersistError> {
    if bytes.len() > crate::MAX_PROJECT_JSON_BYTES {
        return Err(PersistError::TooLarge { bytes: bytes.len() as u64, max: crate::MAX_PROJECT_JSON_BYTES });
    }
    // Check the schema version first so a newer file produces a clear message.
    #[derive(serde::Deserialize)]
    struct Head {
        schema_version: u32,
    }
    let head: Head = serde_json::from_slice(bytes).map_err(|e| PersistError::Json(e.to_string()))?;
    if head.schema_version > crate::SCHEMA_VERSION {
        return Err(ValidationError::UnsupportedSchema { found: head.schema_version, supported: crate::SCHEMA_VERSION }.into());
    }
    let project: Project = if head.schema_version < crate::SCHEMA_VERSION {
        // older manifest: migrate a copy in memory; the file is rewritten only on save
        let (v, _) = migrate_json(bytes)?;
        serde_json::from_value(v).map_err(|e| PersistError::Json(e.to_string()))?
    } else {
        serde_json::from_slice(bytes).map_err(|e| PersistError::Json(e.to_string()))?
    };
    validate(&project)?;
    Ok(project)
}

/// Serialize a project to canonical pretty JSON.
pub fn project_to_json(p: &Project) -> Vec<u8> {
    let mut v = serde_json::to_vec_pretty(p).expect("project model always serializes");
    v.push(b'\n');
    v
}

/// Save atomically: write temp → fsync → keep previous manifest in recovery → rename.
/// On any failure before the final rename the existing project stays intact.
pub fn save_project_dir(dir: &Path, p: &Project) -> Result<(), PersistError> {
    validate(p)?;
    fs::create_dir_all(dir).map_err(io(dir))?;
    save_project_in_place(dir, p)
}

/// Save into a project folder that is there (Save of the open project): never makes the folder
/// itself, so a project folder that is gone (moved aside by a replace, deleted, renamed) is not
/// made again as an empty shell at its name; the save fails instead.
pub fn save_project_in_place(dir: &Path, p: &Project) -> Result<(), PersistError> {
    validate(p)?;
    for sub in [ASSETS_DIR, PLUGIN_STATE_DIR, RECOVERY_DIR, CACHE_DIR] {
        make_dirs_in(dir, sub).map_err(io(&dir.join(sub)))?;
    }
    let on_disk = crate::plugin_state::spill(dir, p)?;
    let bytes = project_to_json(on_disk.as_ref().unwrap_or(p));
    let target = dir.join(PROJECT_FILE);
    let tmp = dir.join(format!("{PROJECT_FILE}.tmp-{}", std::process::id()));
    {
        let mut f = fs::File::create(&tmp).map_err(io(&tmp))?;
        f.write_all(&bytes).map_err(io(&tmp))?;
        f.sync_all().map_err(io(&tmp))?;
    }
    // verify what we wrote parses
    if let Err(e) = fs::read(&tmp).map_err(io(&tmp)).and_then(|b| parse_project(&b)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if target.exists() {
        let prev = dir.join(PREVIOUS_MANIFEST);
        if let Err(e) = fs::copy(&target, &prev) {
            let _ = fs::remove_file(&tmp);
            return Err(PersistError::Io { path: prev, source: e });
        }
    }
    // std::fs::rename replaces an existing destination on both Unix and Windows
    // (MoveFileEx with MOVEFILE_REPLACE_EXISTING).
    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(PersistError::Io { path: target, source: e });
    }
    // association marker (best effort: a read-only marker never fails the save)
    let marker = dir.join(PROJECT_MARKER);
    if !marker.is_file() {
        let _ = fs::write(&marker, MARKER_TEXT);
    }
    crate::plugin_state::prune_unreferenced(dir);
    #[cfg(unix)]
    {
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

/// Make `rel` (folders separated by `/`) inside `dir`, which must be there: `dir` itself is never
/// made. Writes into a project folder go through this, so a project folder that is gone (moved
/// aside by a replace in another rawDAWg, between its two renames) is never made again at its
/// name. Returns the folder.
pub(crate) fn make_dirs_in(dir: &Path, rel: &str) -> std::io::Result<PathBuf> {
    let mut at = dir.to_path_buf();
    for part in rel.split('/') {
        at.push(part);
        match fs::create_dir(&at) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && at.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(at)
}

/// Path of the previous manifest kept by the last save, if any.
pub fn previous_manifest_path(dir: &Path) -> PathBuf {
    dir.join(PREVIOUS_MANIFEST)
}

/// Autosaves live here, newest `AUTOSAVE_KEEP` kept.
pub const AUTOSAVE_DIR: &str = "recovery/autosave";
pub const AUTOSAVE_KEEP: usize = 10;

/// Write an autosave manifest (`<unix ms>-<revision>.json`, atomic) and prune the ring.
/// Never touches `project.json` or the dirty state.
pub fn autosave(dir: &Path, p: &Project) -> Result<PathBuf, PersistError> {
    validate(p)?;
    let d = make_dirs_in(dir, AUTOSAVE_DIR).map_err(io(&dir.join(AUTOSAVE_DIR)))?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_millis() as u64).unwrap_or(0);
    let target = d.join(format!("{now:013}-{:08}.json", p.revision));
    let tmp = d.join(format!("{now:013}-{:08}.json.tmp-{}", p.revision, std::process::id()));
    let on_disk = crate::plugin_state::spill(dir, p)?;
    {
        let mut f = fs::File::create(&tmp).map_err(io(&tmp))?;
        f.write_all(&project_to_json(on_disk.as_ref().unwrap_or(p))).map_err(io(&tmp))?;
        f.sync_all().map_err(io(&tmp))?;
    }
    fs::rename(&tmp, &target).map_err(|e| PersistError::Io { path: target.clone(), source: e })?;
    // prune: keep the newest AUTOSAVE_KEEP by name (timestamp-ordered)
    let mut names: Vec<PathBuf> = fs::read_dir(&d).map_err(io(&d))?.flatten().map(|e| e.path()).filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json")).collect();
    names.sort();
    while names.len() > AUTOSAVE_KEEP {
        let old = names.remove(0);
        let _ = fs::remove_file(old);
    }
    crate::plugin_state::prune_unreferenced(dir);
    Ok(target)
}

/// A manifest that may be newer than the saved project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryCandidate {
    pub path: PathBuf,
    /// The project folder the file belongs to (its media and large plugin states live there).
    pub dir: PathBuf,
    pub revision: u64,
    pub saved_unix_ms: u64,
    /// `true` for autosaves, `false` for a never-saved project's working manifest.
    pub autosave: bool,
}

/// Whether two versions hold the same work: equal apart from bookkeeping (the revision and the
/// selected pattern). Large plugin states must be inlined in both (`plugin_state::inline`).
pub fn same_work(a: &Project, b: &Project) -> bool {
    let plain = |p: &Project| Project { revision: 0, selected_pattern: None, ..p.clone() };
    plain(a) == plain(b)
}

/// `<unix ms>-<revision>.json` → (ms, revision).
fn autosave_name_parts(name: &str) -> Option<(u64, u64)> {
    let (ts, rev) = name.strip_suffix(".json")?.split_once('-')?;
    Some((ts.parse().ok()?, rev.parse().ok()?))
}

/// The autosave files of a project folder with their (ms, revision), newest first.
fn autosave_files(dir: &Path) -> Vec<(PathBuf, u64, u64)> {
    let mut out: Vec<(PathBuf, u64, u64)> = fs::read_dir(dir.join(AUTOSAVE_DIR))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let (ts, rev) = autosave_name_parts(path.file_name()?.to_str()?)?;
            Some((path, ts, rev))
        })
        .collect();
    out.sort_by_key(|f| std::cmp::Reverse((f.1, f.2)));
    out
}

/// The highest revision among a folder's autosaves (read from their names). Edits after an
/// open are numbered above it, so a later save is newer than every autosave it leaves behind.
pub fn highest_autosave_revision(dir: &Path) -> u64 {
    autosave_files(dir).iter().map(|f| f.2).max().unwrap_or(0)
}

/// Read a recovery candidate's file with its large plugin states inlined from its folder.
pub fn load_candidate(c: &RecoveryCandidate) -> Result<Project, PersistError> {
    let bytes = fs::read(&c.path).map_err(io(&c.path))?;
    let mut p = parse_project(&bytes)?;
    let _ = crate::plugin_state::inline(&c.dir, &mut p);
    Ok(p)
}

/// Autosaves (newest first) with work the saved manifest lacks: what to offer after a crash.
/// An autosave counts when its revision is above the manifest's or it was written after the
/// manifest (revisions restarted at 0 on open in earlier versions), and it holds different
/// work (`same_work`: anything but the revision and the selection). Without a manifest every
/// autosave counts. Unparseable files are skipped.
pub fn recovery_candidates(dir: &Path) -> Vec<RecoveryCandidate> {
    let saved = load_project_dir(dir).ok();
    let saved_ms = fs::metadata(dir.join(PROJECT_FILE)).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64);
    candidates_against(dir, saved.as_ref(), saved_ms)
}

/// `recovery_candidates` against a saved version already read (its plugin states inlined).
pub(crate) fn candidates_against(dir: &Path, saved: Option<&Project>, saved_ms: Option<u64>) -> Vec<RecoveryCandidate> {
    let saved_rev = saved.map_or(0, |p| p.revision);
    let mut out = Vec::new();
    for (path, ts, rev) in autosave_files(dir) {
        // by time with a second's margin: file times come from a coarse clock that can lag
        // the autosave's own stamp by milliseconds (the revision rule needs no margin)
        if !(rev > saved_rev || saved_ms.is_none_or(|ms| ts > ms + 1000)) {
            continue;
        }
        let c = RecoveryCandidate { path, dir: dir.to_path_buf(), revision: rev, saved_unix_ms: ts, autosave: true };
        let Ok(p) = load_candidate(&c) else { continue };
        if saved.is_none_or(|s| !same_work(s, &p)) {
            out.push(RecoveryCandidate { revision: p.revision, ..c });
        }
    }
    out
}

/// A never-saved project's newest readable version: its newest autosave, or the working
/// manifest written when media were first imported into it (newer by file time wins).
pub fn latest_snapshot(dir: &Path) -> Option<RecoveryCandidate> {
    let manifest = dir.join(PROJECT_FILE);
    let manifest_ms = fs::metadata(&manifest).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64);
    let mut all: Vec<RecoveryCandidate> =
        autosave_files(dir).into_iter().map(|(path, ts, rev)| RecoveryCandidate { path, dir: dir.to_path_buf(), revision: rev, saved_unix_ms: ts, autosave: true }).collect();
    if let Some(ms) = manifest_ms {
        all.push(RecoveryCandidate { path: manifest, dir: dir.to_path_buf(), revision: 0, saved_unix_ms: ms, autosave: false });
    }
    all.sort_by(|a, b| b.saved_unix_ms.cmp(&a.saved_unix_ms).then(b.autosave.cmp(&a.autosave)).then(b.revision.cmp(&a.revision)));
    all.into_iter().find_map(|c| load_candidate(&c).ok().map(|p| RecoveryCandidate { revision: p.revision, ..c }))
}

/// Remove every autosave (after a successful save, or when the user discards them).
pub fn clear_autosaves(dir: &Path) {
    if let Ok(rd) = fs::read_dir(dir.join(AUTOSAVE_DIR)) {
        for e in rd.flatten() {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// What a Save As target holds (a few file-system reads; nothing is parsed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveTarget {
    /// Missing, or (on Ubuntu) an empty folder: Save As can put a project there in one rename.
    /// On Windows, where nothing is renamed onto a folder, only a missing name is free.
    Free,
    /// A folder with a `project.json`: a project Save As may replace only after confirmation
    /// (`replace::check_replace` reads it before anything is done).
    Project,
    /// A folder that is not a project (on Windows also an empty one): never written into,
    /// never replaced, never removed.
    Occupied,
    /// A file (or something unreadable) where the folder would go.
    NotAFolder,
}

/// Classify a Save As target folder.
pub fn classify_save_target(dst: &Path) -> SaveTarget {
    match fs::symlink_metadata(dst) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SaveTarget::Free,
        Err(_) => SaveTarget::NotAFolder,
        Ok(m) if !m.is_dir() => SaveTarget::NotAFolder,
        Ok(_) => match fs::read_dir(dst).map(|mut d| d.next().is_none()) {
            Err(_) => SaveTarget::NotAFolder,
            // (an empty folder is taken by the publishing rename only where the system renames
            // onto one; elsewhere taking it would mean removing the user's folder first)
            Ok(true) if cfg!(windows) => SaveTarget::Occupied,
            Ok(true) => SaveTarget::Free,
            Ok(false) if dst.join(PROJECT_FILE).is_file() => SaveTarget::Project,
            Ok(false) => SaveTarget::Occupied,
        },
    }
}

/// Whether Save As can write a new project at `dst` without touching anything there.
pub fn save_as_target_is_free(dst: &Path) -> bool {
    classify_save_target(dst) == SaveTarget::Free
}

/// Save As: an independent project folder at `dst` (must not exist or be empty) with the
/// manifest and every referenced asset and plugin-state file copied from `src`. The source
/// is never modified. Returns the project as saved (same ids; the name is kept).
pub fn save_as(src: Option<&Path>, dst: &Path, p: &Project) -> Result<(), PersistError> {
    // the same staged, checked publication as every Save As (the lock is not needed)
    save_as_locked(src, dst, p).map(drop)
}

/// Save As holding the new folder's lock from before its manifest exists, so no other rawDAWg
/// can open it first; the lock is handed to the caller. If it cannot be taken nothing is written
/// (a folder made for it is removed again).
pub fn save_as_locked(src: Option<&Path>, dst: &Path, p: &Project) -> Result<crate::lock::ProjectLock, PersistError> {
    check_save_as_target(src, dst)?;
    crate::replace::save_as_new(src, dst, p, &[])
}

pub(crate) fn check_save_as_target(src: Option<&Path>, dst: &Path) -> Result<(), PersistError> {
    check_save_as_target_with(src, dst, &|p| fs::canonicalize(p))
}

fn check_save_as_target_with(src: Option<&Path>, dst: &Path, canonicalize: &dyn Fn(&Path) -> std::io::Result<PathBuf>) -> Result<(), PersistError> {
    if !save_as_target_is_free(dst) {
        return Err(PersistError::Collision(dst.to_path_buf()));
    }
    // never inside the project being saved (its folder may go once the save is done: a
    // never-saved project's working folder does); if the source exists on disk, refuse when
    // either path cannot be resolved rather than assuming they are separate. Whether it exists
    // follows a link (an open path reached through a folder link whose folder went away is a
    // missing source: Save As elsewhere is how the user rescues its edits)
    if let Some(s) = src {
        let src_real = match fs::metadata(s) {
            Ok(_) => Some(
                canonicalize(s)
                    .map_err(|e| PersistError::Replace(format!("could not confirm the path of {} ({e}); cannot check whether {} is inside it", s.display(), dst.display())))?,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(PersistError::Replace(format!("could not inspect {} ({e}); cannot check whether {} is inside it", s.display(), dst.display()))),
        };
        if let Some(src_real) = src_real {
            let existing_ancestor = dst.ancestors().map(|a| if a.as_os_str().is_empty() { Path::new(".") } else { a }).find(|a| match fs::symlink_metadata(a) {
                Ok(_) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => true,
            });
            let Some(ancestor) = existing_ancestor else {
                return Err(PersistError::Replace(format!("could not confirm the path of {}; cannot check whether it is inside the project being saved", dst.display())));
            };
            let ancestor_real = canonicalize(ancestor).map_err(|e| {
                PersistError::Replace(format!(
                    "could not confirm the path of {} ({e}); cannot check whether {} is inside the project being saved",
                    ancestor.display(),
                    dst.display()
                ))
            })?;
            if ancestor_real.starts_with(&src_real) {
                return Err(PersistError::Replace(format!("{} is inside the project being saved; choose a folder outside it", dst.display())));
            }
        }
    }
    Ok(())
}

/// The manifest and every referenced asset and plugin-state file of `src`, written into `dst`.
pub(crate) fn write_copy(src: Option<&Path>, dst: &Path, p: &Project) -> Result<(), PersistError> {
    fs::create_dir_all(dst).map_err(io(dst))?;
    for sub in [ASSETS_DIR, PLUGIN_STATE_DIR, RECOVERY_DIR, CACHE_DIR] {
        let d = dst.join(sub);
        fs::create_dir_all(&d).map_err(io(&d))?;
    }
    if let Some(src) = src {
        // a file the source does not have (no file there at all) is left out: the project plays a
        // stand-in for it; any other failure to read it fails the copy (never a silent gap)
        for a in &p.assets {
            let Some(from) = crate::assets::asset_path(src, a) else { continue };
            match fs::metadata(&from) {
                Ok(m) if m.is_file() => {
                    let to = dst.join(&a.path);
                    if let Some(parent) = to.parent() {
                        fs::create_dir_all(parent).map_err(io(parent))?;
                    }
                    fs::copy(&from, &to).map_err(io(&from))?;
                }
                // (not a file: nothing to copy, the copy does not resolve it either)
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(PersistError::Io { path: from, source: e }),
            }
        }
        let ps = src.join(PLUGIN_STATE_DIR);
        match fs::read_dir(&ps) {
            Ok(rd) => {
                for e in rd {
                    let e = e.map_err(io(&ps))?;
                    let to = dst.join(PLUGIN_STATE_DIR).join(e.file_name());
                    fs::copy(e.path(), &to).map_err(io(&e.path()))?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(PersistError::Io { path: ps, source: e }),
        }
    }
    save_project_dir(dst, p)
}

/// Migrate an older manifest to the current schema, one version at a time, on a copy.
/// Returns the migrated JSON and the version it started from. v1 is the first schema, so
/// anything older is treated as v1 with defaults (documented); the hook is where future
/// steps go.
pub fn migrate_json(bytes: &[u8]) -> Result<(serde_json::Value, u32), PersistError> {
    let mut v: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| PersistError::Json(e.to_string()))?;
    let from = v.get("schema_version").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    if from > crate::SCHEMA_VERSION {
        return Err(ValidationError::UnsupportedSchema { found: from, supported: crate::SCHEMA_VERSION }.into());
    }
    let mut version = from;
    while version < crate::SCHEMA_VERSION {
        // v0 → v1: the pre-release shape is v1 without the explicit version/revision fields
        if let Some(obj) = v.as_object_mut() {
            obj.insert("schema_version".into(), serde_json::json!(version + 1));
            obj.entry("revision").or_insert(serde_json::json!(0));
        }
        version += 1;
    }
    Ok((v, from))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rawdawg-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_preset_link_round_trips_and_an_unlinked_instance_saves_as_before() {
        let mut p = Project::new_default("Song", serde_json::json!({"name": "Bass"}));
        // no link: the instance is written without the key, as before links existed
        let unlinked = project_to_json(&p);
        let v: serde_json::Value = serde_json::from_slice(&unlinked).unwrap();
        assert!(v["channels"][0]["instrument"].get("preset").is_none(), "{}", v["channels"][0]["instrument"]);
        assert_eq!(parse_project(&unlinked).unwrap(), p);
        // a link is written and read back exactly
        let link = crate::PresetRef { preset_id: rawdawg_types::PresetId::new(), name: "My Bass".into(), file: "My Bass.rawdawgpreset".into(), revision: "0f3a".into() };
        p.channels[0].instrument.preset = Some(link.clone());
        let linked = parse_project(&project_to_json(&p)).unwrap();
        assert_eq!(linked.channels[0].instrument.preset, Some(link));
        assert_eq!(linked, p);
    }

    /// The policy that lets a rawDAWg from before links open a linked project: a field the model
    /// does not know is ignored, not refused.
    #[test]
    fn an_unknown_instance_field_is_ignored_on_open() {
        let p = Project::new_default("Song", serde_json::json!({}));
        let mut v: serde_json::Value = serde_json::from_slice(&project_to_json(&p)).unwrap();
        v["channels"][0]["instrument"]["a_field_from_a_newer_version"] = serde_json::json!({"preset_id": "x"});
        assert_eq!(parse_project(&serde_json::to_vec(&v).unwrap()).unwrap(), p);
    }

    #[test]
    fn save_as_locked_holds_the_new_folder_from_before_its_manifest_and_hands_the_lock_over() {
        let root = tmpdir("save-as-locked");
        let dst = root.join("Song.rawdawg");
        let lock = save_as_locked(None, &dst, &Project::new_default("Song", serde_json::json!({}))).unwrap();
        assert!(dst.join(PROJECT_FILE).is_file());
        assert_eq!(crate::lock::ProjectLock::read(&dst).as_ref(), Some(&lock.info), "locked by the caller");
        drop(lock);
        assert!(crate::lock::ProjectLock::read(&dst).is_none());
        // the same collision rules as save_as
        assert!(matches!(save_as_locked(None, &dst, &Project::new_default("x", serde_json::json!({}))), Err(PersistError::Collision(_))));
    }

    #[test]
    fn a_save_as_never_overwrites_or_removes_anything_at_its_target() {
        let root = tmpdir("competing");
        let dst = root.join("Song.rawdawg");
        let a = Project::new_default("A", serde_json::json!({}));
        let b = Project::new_default("B", serde_json::json!({}));
        let nothing_beside = |root: &Path| fs::read_dir(root).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".rawdawg-tx-"));
        // B checks the name (free), then A saves there completely, then B goes on
        check_save_as_target(None, &dst).unwrap();
        let a_lock = save_as_locked(None, &dst, &a).unwrap();
        assert!(matches!(crate::replace::save_as_new(None, &dst, &b, &[]), Err(PersistError::Collision(_))));
        assert_eq!(load_project_dir(&dst).unwrap().name, "A", "A's project is whole");
        assert_eq!(crate::lock::ProjectLock::read(&dst).as_ref(), Some(&a_lock.info), "and still A's");
        assert!(nothing_beside(&root), "B's staging copy is gone");
        drop(a_lock);
        // a file arrives in an empty target (a sync client) before the save publishes: refused, kept
        let shared = root.join("Shared.rawdawg");
        fs::create_dir_all(&shared).unwrap();
        // (an empty folder is a target only where a rename takes one: not on Windows)
        assert_eq!(check_save_as_target(None, &shared).is_ok(), !cfg!(windows));
        fs::write(shared.join("notes.txt"), "keep").unwrap();
        assert!(matches!(crate::replace::save_as_new(None, &shared, &b, &[]), Err(PersistError::Collision(_))));
        assert_eq!(fs::read_to_string(shared.join("notes.txt")).unwrap(), "keep");
        assert_eq!(fs::read_dir(&shared).unwrap().count(), 1, "nothing of ours in it");
        // ... or while the save fails: nothing at the target is touched either
        let mut bad = Project::new_default("bad", serde_json::json!({}));
        bad.schema_version = crate::SCHEMA_VERSION + 1;
        assert!(crate::replace::save_as_new(None, &shared, &bad, &[]).is_err());
        assert_eq!(fs::read_to_string(shared.join("notes.txt")).unwrap(), "keep");
        let missing = root.join("Missing.rawdawg");
        assert!(save_as_locked(None, &missing, &bad).is_err());
        assert!(!missing.exists(), "a failed save leaves no folder");
        // failing at the publish: the empty folder there stays as it was
        let empty = root.join("Empty.rawdawg");
        fs::create_dir_all(&empty).unwrap();
        assert!(crate::replace::save_as_new(None, &empty, &a, &[crate::replace::Step::Publish]).is_err());
        assert!(empty.is_dir() && fs::read_dir(&empty).unwrap().next().is_none());
        assert!(nothing_beside(&root));
        // an empty folder there is taken by the publishing rename where the system renames onto
        // one; on Windows it is refused and stays as it is (it would have to be removed first)
        let taken = save_as_locked(None, &empty, &a);
        assert_eq!(taken.is_ok(), !cfg!(windows), "{:?}", taken.as_ref().err());
        match taken {
            Ok(lock) => {
                assert_eq!(load_project_dir(&empty).unwrap().name, "A");
                assert_eq!(crate::lock::ProjectLock::read(&empty).as_ref(), Some(&lock.info));
            }
            Err(e) => {
                assert!(matches!(e, PersistError::Collision(_)), "{e}");
                assert!(empty.is_dir() && fs::read_dir(&empty).unwrap().next().is_none());
                assert!(nothing_beside(&root));
            }
        }
    }

    #[test]
    fn save_targets_are_told_apart_without_parsing_anything() {
        let root = tmpdir("classify");
        assert_eq!(classify_save_target(&root.join("missing.rawdawg")), SaveTarget::Free);
        let empty = root.join("Empty.rawdawg");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(classify_save_target(&empty), if cfg!(windows) { SaveTarget::Occupied } else { SaveTarget::Free });
        let docs = root.join("Docs.rawdawg");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("letter.txt"), "x").unwrap();
        assert_eq!(classify_save_target(&docs), SaveTarget::Occupied);
        let file = root.join("File.rawdawg");
        fs::write(&file, "x").unwrap();
        assert_eq!(classify_save_target(&file), SaveTarget::NotAFolder);
        let song = root.join("Song.rawdawg");
        fs::create_dir_all(&song).unwrap();
        fs::write(song.join(PROJECT_FILE), "not even json").unwrap();
        assert_eq!(classify_save_target(&song), SaveTarget::Project, "classified by its project.json, read only when replacing");
        assert_eq!(save_as_target_is_free(&empty), !cfg!(windows));
        assert!(!save_as_target_is_free(&song) && !save_as_target_is_free(&docs) && !save_as_target_is_free(&file));
    }

    #[test]
    fn save_load_round_trip_and_structure() {
        let root = tmpdir("roundtrip");
        let dir = root.join("Song.rawdawg");
        let p = Project::new_default("Song", serde_json::json!({"patch": 1}));
        save_project_dir(&dir, &p).unwrap();
        assert!(dir.join("project.json").is_file());
        assert!(dir.join("assets/sha256").is_dir());
        assert!(dir.join("recovery").is_dir());
        let loaded = load_project_dir(&dir).unwrap();
        assert_eq!(loaded, p);
        let via_file = load_project_dir(&dir.join("project.json")).unwrap();
        assert_eq!(via_file, p);
        // second save keeps previous manifest
        let mut p2 = p.clone();
        p2.name = "Song 2".into();
        save_project_dir(&dir, &p2).unwrap();
        assert!(previous_manifest_path(&dir).is_file());
        let prev = parse_project(&fs::read(previous_manifest_path(&dir)).unwrap()).unwrap();
        assert_eq!(prev.name, "Song");
        assert_eq!(load_project_dir(&dir).unwrap().name, "Song 2");
        assert!(fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains(".tmp-")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_newer_schema_and_garbage_without_touching_disk() {
        let root = tmpdir("reject");
        let dir = root.join("X.rawdawg");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("project.json"), b"{\"schema_version\": 2}").unwrap();
        let err = load_project_dir(&dir).unwrap_err();
        assert!(matches!(err, PersistError::Invalid(ValidationError::UnsupportedSchema { found: 2, .. })), "{err}");
        fs::write(dir.join("project.json"), b"nope").unwrap();
        assert!(matches!(load_project_dir(&dir), Err(PersistError::Json(_))));
        assert_eq!(fs::read(dir.join("project.json")).unwrap(), b"nope");
        assert!(matches!(load_project_dir(&root), Err(PersistError::NotAProject(_))));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_project_is_not_saved() {
        let root = tmpdir("invalid");
        let dir = root.join("X.rawdawg");
        let mut p = Project::new_default("X", serde_json::json!({}));
        save_project_dir(&dir, &p).unwrap();
        p.ppq = 1;
        assert!(save_project_dir(&dir, &p).is_err());
        assert_eq!(load_project_dir(&dir).unwrap().ppq, 960);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_as_target_refuses_when_existing_source_or_target_ancestor_cannot_be_resolved() {
        let root = tmpdir("unresolved-save-as");
        let src = root.join("Song.rawdawg");
        save_project_dir(&src, &Project::new_default("Song", serde_json::json!({}))).unwrap();
        let inside = src.join("Inner.rawdawg");
        let sibling = root.join("Copy.rawdawg");
        let fail = |_: &Path| Err(std::io::Error::from(std::io::ErrorKind::NotFound));

        // Existing source whose path cannot be canonicalized (e.g. a driveless Windows volume):
        // refused rather than skipping the inside-source check.
        let r = check_save_as_target_with(Some(&src), &inside, &fail);
        assert!(matches!(&r, Err(PersistError::Replace(m)) if m.contains("could not confirm")), "{r:?}");

        // Source resolves, target's existing ancestor fails to canonicalize: refused.
        let ancestor_fails = |p: &Path| {
            if p == root { Err(std::io::Error::from(std::io::ErrorKind::NotFound)) } else { fs::canonicalize(p) }
        };
        let r = check_save_as_target_with(Some(&src), &sibling, &ancestor_fails);
        assert!(matches!(&r, Err(PersistError::Replace(m)) if m.contains("could not confirm")), "{r:?}");

        // Source genuinely gone from disk: rescue Save As to a new folder is still allowed.
        let gone = root.join("Gone.rawdawg");
        check_save_as_target_with(Some(&gone), &sibling, &fail).unwrap();

        // Real paths still distinguish inside-source from a valid sibling.
        assert!(matches!(check_save_as_target(Some(&src), &inside), Err(PersistError::Replace(m)) if m.contains("inside the project being saved")));
        check_save_as_target(Some(&src), &sibling).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_source_reached_through_a_link_whose_folder_is_gone_can_still_be_saved_elsewhere() {
        let root = tmpdir("dangling-source-link");
        let song = root.join("Song.rawdawg");
        save_project_dir(&song, &Project::new_default("Song", serde_json::json!({}))).unwrap();
        let alias = root.join("Alias.rawdawg");
        std::os::unix::fs::symlink(&song, &alias).unwrap();
        // the folder behind the open path goes away: the link stays, pointing at nothing
        fs::rename(&song, root.join("Moved.rawdawg")).unwrap();
        assert!(fs::symlink_metadata(&alias).is_ok() && fs::metadata(&alias).is_err());
        // rescue Save As to a fresh folder: the source is missing, not unresolvable
        check_save_as_target(Some(&alias), &root.join("Rescued.rawdawg")).unwrap();
        // a link to a folder that is there still has to resolve, and still counts as the source
        fs::rename(root.join("Moved.rawdawg"), &song).unwrap();
        assert!(matches!(check_save_as_target(Some(&alias), &alias.join("Inner.rawdawg")), Err(PersistError::Replace(m)) if m.contains("inside the project being saved")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn deeply_nested_json_is_rejected_not_crashing() {
        let nested = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
        assert!(matches!(parse_project(nested.as_bytes()), Err(PersistError::Json(_))));
    }
}
