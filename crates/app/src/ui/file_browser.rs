//! What the Save As and Open windows' folder browser reads (DATA-01, CORE-06; ADR 0009, ADR
//! 0013): what a folder holds, read on a thread of its own so a slow or network folder never
//! stalls the window, the places in the sidebar, the rules a project name and its target folder
//! follow on both systems, and what a name typed to open means. No egui here: `file_window`,
//! `save_as` and `open_window` draw it.

use rawdawg_project::persist::{SaveTarget, classify_save_target};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::SystemTime;

/// Characters Windows refuses in file names (Ubuntu refuses only `/`; projects travel between
/// both, so both follow Windows).
pub(crate) const FORBIDDEN_IN_NAMES: &str = "<>:\"/\\|?*";

/// The project folder suffix.
pub(crate) const SUFFIX: &str = "rawdawg";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Folder,
    /// A folder with a `project.json`.
    Project,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub kind: EntryKind,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
    /// A project's id as its manifest said when the folder was read, or why it could not be read
    /// (`list_dir_with_ids`, the Open window's listing: an open checks it is still the project at
    /// that path). `None` for folders and files, and where ids are not read (Save As).
    pub project_id: Option<Result<rawdawg_types::ProjectId, String>>,
}

/// One folder's contents, or why they could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Listing {
    pub dir: PathBuf,
    pub entries: Vec<Entry>,
    pub error: Option<String>,
}

fn is_hidden(name: &str, _meta: Option<&std::fs::Metadata>) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_HIDDEN
        if _meta.is_some_and(|m| m.file_attributes() & 0x2 != 0) {
            return true;
        }
    }
    name.starts_with('.')
}

/// Read a folder: folders first, then projects, then other files, each by name (ignoring case).
pub(crate) fn list_dir(dir: &Path) -> Listing {
    list(dir, false)
}

/// `list_dir`, with each listed project's id read from its manifest (the Open window's list:
/// what is opened from it must be the project that was listed).
pub(crate) fn list_dir_with_ids(dir: &Path) -> Listing {
    list(dir, true)
}

fn list(dir: &Path, ids: bool) -> Listing {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            let error = match e.kind() {
                std::io::ErrorKind::PermissionDenied => format!("You do not have permission to open {}", dir.display()),
                std::io::ErrorKind::NotFound => format!("{} does not exist", dir.display()),
                _ => format!("Could not read {}: {e}", dir.display()),
            };
            return Listing { dir: dir.to_path_buf(), entries: vec![], error: Some(error) };
        }
    };
    let mut entries: Vec<Entry> = rd
        .flatten()
        .map(|e| {
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            // follows links: a linked folder opens like a folder
            let meta = std::fs::metadata(&path).ok();
            let (kind, project_id) = match &meta {
                Some(m) if m.is_dir() => match has_manifest(&path) {
                    Ok(true) => (EntryKind::Project, ids.then(|| project_id_of(&path))),
                    Ok(false) => (EntryKind::Folder, None),
                    // its project file cannot be looked up: in the Open window's list a project
                    // that is not opened from it (and not gone into as a plain folder), saying
                    // why; Save As lists it as before, as a folder
                    Err(e) if ids => (EntryKind::Project, Some(Err(format!("its project file could not be looked up: {e}")))),
                    Err(_) => (EntryKind::Folder, None),
                },
                _ => (EntryKind::File, None),
            };
            Entry { hidden: is_hidden(&name, meta.as_ref()), modified: meta.and_then(|m| m.modified().ok()), name, path, kind, project_id }
        })
        .collect();
    let rank = |k: EntryKind| match k {
        EntryKind::Folder => 0,
        EntryKind::Project => 1,
        EntryKind::File => 2,
    };
    entries.sort_by(|a, b| rank(a.kind).cmp(&rank(b.kind)).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())).then_with(|| a.name.cmp(&b.name)));
    Listing { dir: dir.to_path_buf(), entries, error: None }
}

/// Whether folder `dir` has a project file: `Ok(false)` only when the file system says there is
/// none (or something else than a file is there), an error when it cannot tell (a link that
/// loops, a folder that cannot be searched).
pub(crate) fn has_manifest(dir: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(dir.join(rawdawg_project::persist::PROJECT_FILE)) {
        Ok(m) => Ok(m.is_file()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The id of the project in folder `dir`, read from its manifest, or why it could not be read
/// (missing, larger than a manifest may be, not a project file). At most
/// `MAX_PROJECT_JSON_BYTES` are read, counted on the open file itself (a file that grows while
/// it is read is refused at that limit). Reads the disk: off the UI thread.
pub(crate) fn project_id_of(dir: &Path) -> Result<rawdawg_types::ProjectId, String> {
    use std::io::Read;
    #[derive(serde::Deserialize)]
    struct Manifest {
        project_id: rawdawg_types::ProjectId,
    }
    let path = dir.join(rawdawg_project::persist::PROJECT_FILE);
    let file = std::fs::File::open(&path).map_err(|e| format!("its project file could not be read: {e}"))?;
    let limit = rawdawg_project::MAX_PROJECT_JSON_BYTES as u64;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).map_err(|e| format!("its project file could not be read: {e}"))?;
    if bytes.len() as u64 > limit {
        return Err("its project file is larger than a project file may be".into());
    }
    serde_json::from_slice::<Manifest>(&bytes).map(|m| m.project_id).map_err(|e| format!("its project file is not one rawDAWg can read ({e})"))
}

pub(crate) type ListFn = Arc<dyn Fn(&Path) -> Listing + Send + Sync>;

/// Lists folders on worker threads; only the answer to the latest request is kept.
pub(crate) struct Lister {
    list: ListFn,
    tx: mpsc::Sender<(u64, Listing)>,
    rx: mpsc::Receiver<(u64, Listing)>,
    generation: u64,
    pub pending: bool,
}

impl Lister {
    pub fn new(list: ListFn) -> Self {
        let (tx, rx) = mpsc::channel();
        Self { list, tx, rx, generation: 0, pending: false }
    }

    /// Start reading `dir` (an earlier request still running is forgotten).
    pub fn request(&mut self, dir: PathBuf) {
        self.generation += 1;
        self.pending = true;
        let (generation, tx, list) = (self.generation, self.tx.clone(), self.list.clone());
        let started = std::thread::Builder::new().name("rawdawg-list-folder".into()).spawn(move || {
            let _ = tx.send((generation, list(&dir)));
        });
        if let Err(e) = started {
            let _ = self.tx.send((self.generation, Listing { dir: PathBuf::new(), entries: vec![], error: Some(format!("Could not read the folder: {e}")) }));
        }
    }

    /// Forget the request running (its answer, when it comes, is dropped).
    pub fn forget(&mut self) {
        self.generation += 1;
        self.pending = false;
    }

    /// The latest request's listing, once it arrived.
    pub fn poll(&mut self) -> Option<Listing> {
        let mut latest = None;
        while let Ok((generation, listing)) = self.rx.try_recv() {
            if generation == self.generation {
                latest = Some(listing);
            }
        }
        if latest.is_some() {
            self.pending = false;
        }
        latest
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    pub label: String,
    pub path: PathBuf,
}

/// The sidebar: the user's own folders, the open project's folder, the folders of recent
/// projects and (Windows) the drives. Reads the disk (a drive letter may be a slow network
/// drive): call it off the UI thread.
pub(crate) fn places(recent: &[PathBuf], project_parent: Option<&Path>) -> Vec<Place> {
    let mut out: Vec<Place> = Vec::new();
    let push = |label: String, path: PathBuf, out: &mut Vec<Place>| {
        if path.is_dir() && !out.iter().any(|p| p.path == path) {
            out.push(Place { label, path });
        }
    };
    if let Some(u) = directories::UserDirs::new() {
        push("Home".into(), u.home_dir().to_path_buf(), &mut out);
        for (label, dir) in [("Desktop", u.desktop_dir()), ("Documents", u.document_dir()), ("Music", u.audio_dir())] {
            if let Some(d) = dir {
                push(label.into(), d.to_path_buf(), &mut out);
            }
        }
    } else if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
        push("Home".into(), PathBuf::from(home), &mut out);
    }
    if let Some(p) = project_parent {
        push(format!("Project folder ({})", folder_label(p)), p.to_path_buf(), &mut out);
    }
    for r in recent.iter().filter_map(|r| r.parent()).take(8) {
        push(folder_label(r), r.to_path_buf(), &mut out);
    }
    #[cfg(windows)]
    for letter in b'A'..=b'Z' {
        let root = PathBuf::from(format!("{}:\\", letter as char));
        push(format!("{}:", letter as char), root, &mut out);
    }
    #[cfg(not(windows))]
    push("Computer (/)".into(), PathBuf::from("/"), &mut out);
    out
}

/// The user's documents folder (their home folder where there is none), where a file window
/// starts when nothing better is known.
pub(crate) fn documents_folder() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|u| u.document_dir().map(Path::to_path_buf).or_else(|| Some(u.home_dir().to_path_buf())))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// A folder's last part ("Projects"), or the whole path for a root.
pub(crate) fn folder_label(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// `Song` → `Song.rawdawg`; `Song v1.2` → `Song v1.2.rawdawg` (not `Song v1.rawdawg`).
pub(crate) fn with_project_suffix(path: PathBuf) -> PathBuf {
    if path.extension().is_some_and(|e| e == SUFFIX) {
        path
    } else {
        let mut name = path.into_os_string();
        name.push(".");
        name.push(SUFFIX);
        PathBuf::from(name)
    }
}

/// Why a project folder name cannot be used on Windows or Ubuntu, if it cannot.
pub(crate) fn name_problem(name: &str) -> Option<String> {
    let stem = name.strip_suffix(".rawdawg").unwrap_or(name);
    if stem.trim().is_empty() {
        return Some("Type a name for the project".into());
    }
    if let Some(c) = name.chars().find(|c| c.is_control() || FORBIDDEN_IN_NAMES.contains(*c)) {
        let shown = if c.is_control() { "a control character".to_owned() } else { format!("“{c}”") };
        return Some(format!("A name cannot contain {shown} (not allowed on Windows: < > : \" / \\ | ? *)"));
    }
    if name.ends_with(['.', ' ']) || stem.ends_with(['.', ' ']) {
        return Some("A name cannot end with a dot or a space".into());
    }
    let base = stem.split('.').next().unwrap_or(stem).trim_end().to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (base.len() == 4 && (base.starts_with("COM") || base.starts_with("LPT")) && base.as_bytes()[3].is_ascii_digit() && base.as_bytes()[3] != b'0');
    if reserved {
        return Some(format!("“{stem}” is a reserved name on Windows"));
    }
    if stem.len() + ".rawdawg".len() > 255 {
        return Some("That name is too long".into());
    }
    None
}

/// The project folder a typed name means in `dir`. A name with a folder in it (`mixes/Song`,
/// `/home/me/Song`, `~/Song`) is a path: relative ones are in `dir`.
pub(crate) fn resolve_target(dir: &Path, typed: &str) -> Result<PathBuf, String> {
    let typed = typed.trim();
    // "Song/" means the project Song, not a nameless ".rawdawg" inside a folder Song
    let trimmed = typed.trim_end_matches(|c| c == '/' || (cfg!(windows) && c == '\\'));
    let typed = if trimmed.is_empty() { typed } else { trimmed };
    let is_path = typed.contains('/') || (cfg!(windows) && typed.contains('\\')) || Path::new(typed).is_absolute();
    if !is_path {
        if let Some(p) = name_problem(typed) {
            return Err(p);
        }
        return Ok(with_project_suffix(dir.join(typed)));
    }
    let path = if let Some(rest) = typed.strip_prefix("~/").or_else(|| typed.strip_prefix("~\\")) {
        directories::UserDirs::new().map(|u| u.home_dir().join(rest)).ok_or("No home folder to start from")?
    } else if Path::new(typed).is_absolute() {
        PathBuf::from(typed)
    } else {
        dir.join(typed)
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(p) = name_problem(&name) {
        return Err(p);
    }
    Ok(with_project_suffix(path))
}

/// What Save As would do with a target folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TargetState {
    /// Nothing there: a new folder.
    New(PathBuf),
    /// A project is there: Replace asks first.
    Project(PathBuf),
    /// Cannot be used, and why.
    Problem(String),
}

/// What Save does with `typed` in `dir`. Reads the disk (a few metadata calls): call it off the
/// UI thread (`target_info`).
pub(crate) fn target_state(dir: &Path, typed: &str) -> TargetState {
    let target = match resolve_target(dir, typed) {
        Ok(t) => t,
        Err(e) => return TargetState::Problem(e),
    };
    let name = folder_label(&target);
    // a file where a folder of the path should be (Windows reports such a path as missing): the
    // nearest part of the path that exists decides
    let nearest = target.ancestors().skip(1).find_map(|a| std::fs::symlink_metadata(a).ok().map(|m| (a, m.is_dir())));
    if let Some((file, false)) = nearest {
        return TargetState::Problem(format!("“{}” is a file, not a folder", folder_label(file)));
    }
    match classify_save_target(&target) {
        SaveTarget::Free => TargetState::New(target),
        SaveTarget::Project => TargetState::Project(target),
        SaveTarget::Occupied => TargetState::Problem(format!("A folder named “{name}” is already here and is not a rawDAWg project: choose another name")),
        SaveTarget::NotAFolder if std::fs::symlink_metadata(&target).is_ok() => TargetState::Problem(format!("A file named “{name}” is already here: choose another name")),
        SaveTarget::NotAFolder => TargetState::Problem(format!("{} cannot be read", target.display())),
    }
}

/// How many names `free_name` tries before it gives up on numbers.
const FREE_NAME_TRIES: u64 = 200;

/// The first free "Song 2", "Song 3", … in `dir` ("Song 2" goes on with "Song 3"). Reads the
/// disk (up to `FREE_NAME_TRIES` names): call it off the UI thread.
pub(crate) fn free_name(dir: &Path, stem: &str) -> String {
    let stem = stem.strip_suffix(".rawdawg").unwrap_or(stem).trim();
    // "Song 41" goes on from 42; a number too large to count on is part of the name
    let (base, from) = match stem.rsplit_once(' ').and_then(|(b, n)| Some((b.trim(), n.parse::<u64>().ok()?.checked_add(1)?))) {
        Some((b, next)) if !b.is_empty() && next >= 3 => (b, next),
        _ => (stem, 2),
    };
    let free = |n: &String| classify_save_target(&with_project_suffix(dir.join(n))) == SaveTarget::Free;
    (0..FREE_NAME_TRIES).filter_map(|i| from.checked_add(i)).map(|n| format!("{base} {n}")).find(free).unwrap_or_else(|| format!("{base} copy"))
}

/// A free name beside a project, as shown ("Old 2") and as it goes into the name field (the
/// folder the user typed kept: "Drafts/Old 2").
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Alternative {
    pub label: String,
    pub typed: String,
}

/// The free name beside the project at `target` that `typed` resolved to. Reads the disk.
pub(crate) fn alternative(typed: &str, target: &Path) -> Alternative {
    let label = free_name(target.parent().unwrap_or(target), &folder_label(target));
    let typed = typed.trim();
    let cut = typed.rfind(|c| c == '/' || (cfg!(windows) && c == '\\')).map_or(0, |i| i + 1);
    Alternative { typed: format!("{}{label}", &typed[..cut]), label }
}

/// What Save does with a name in a folder, and a free name to offer beside a project there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TargetInfo {
    pub state: TargetState,
    pub free: Option<Alternative>,
}

/// `target_state`, the open project (saved with Save, never replaced by Save As) told apart, and
/// the free name, all read from the disk: run it on a worker thread.
pub(crate) fn target_info(dir: &Path, typed: &str, open_project: Option<&Path>) -> TargetInfo {
    let state = match target_state(dir, typed) {
        TargetState::Project(p) if open_project.is_some_and(|o| same_folder(o, &p)) => {
            TargetState::Problem("This is the project you have open: Save (Ctrl+S) saves it in place".into())
        }
        state => state,
    };
    let free = match &state {
        TargetState::Project(p) => Some(alternative(typed, p)),
        _ => None,
    };
    TargetInfo { state, free }
}

/// What a name or path typed into the Open window is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OpenTarget {
    /// An existing folder that is not a project: a place to go.
    Folder(PathBuf),
    /// Anything else, also something that does not exist: opening it says whether it can be
    /// opened (`App::open_project_checked` is the one judge of that).
    Candidate(PathBuf),
    /// What is at the typed path could not be told (an error other than "not there": a link
    /// that loops, a folder that cannot be read): nothing is opened, not even a project of that
    /// name with `.rawdawg` beside it, and this says why.
    Unknown(String),
}

/// What `typed` in `dir` means to the Open window: a name in `dir` (`Song`, `Song.rawdawg`), a
/// relative or absolute path, or one from the home folder (`~/Song`). A name that is not there
/// as typed (the file system says so) is the project of that name when that one is; when what
/// is there cannot be told, that is the answer, never another project. Reads the disk (a few
/// metadata calls): call it off the UI thread.
pub(crate) fn resolve_open(dir: &Path, typed: &str) -> OpenTarget {
    // ("Song/" is Song: `as_typed` rebuilds the path from its parts, and a root keeps its
    // separator)
    let typed = typed.trim();
    let home = || directories::UserDirs::new().map(|u| u.home_dir().to_path_buf());
    let path = match typed.strip_prefix("~/").or_else(|| typed.strip_prefix("~\\")) {
        Some(rest) => home().map_or_else(|| dir.join(typed), |h| h.join(rest)),
        None if typed == "~" => home().unwrap_or_else(|| dir.join(typed)),
        None if Path::new(typed).is_absolute() => PathBuf::from(typed),
        None => dir.join(typed),
    };
    // `..` stays for the file system to follow: after a link it is the link target's parent
    let path = as_typed(&path);
    // (follows links: a linked folder is a folder)
    let unknown = |p: &Path, e: std::io::Error| OpenTarget::Unknown(format!("{} cannot be looked up: {e}", p.display()));
    match std::fs::metadata(&path) {
        // a folder: a place to go only when the file system says it has no project file (when
        // that cannot be told, the error is the answer, and the field keeps the text)
        Ok(m) if m.is_dir() => match has_manifest(&path) {
            Ok(true) => OpenTarget::Candidate(path),
            Ok(false) => OpenTarget::Folder(folder_as_meant(path)),
            Err(e) => unknown(&path.join(rawdawg_project::persist::PROJECT_FILE), e),
        },
        Ok(_) => OpenTarget::Candidate(path),
        // not there: the project of that name, if that one is (and not a failure to look)
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let named = with_project_suffix(path.clone());
            match std::fs::metadata(&named) {
                // the folder found by its suffix, judged as if typed so (its project file looked
                // up the same way: an error is the answer before anything is asked)
                Ok(m) if m.is_dir() => match has_manifest(&named) {
                    Ok(true) => OpenTarget::Candidate(named),
                    Ok(false) => OpenTarget::Folder(folder_as_meant(named)),
                    Err(e) => unknown(&named.join(rawdawg_project::persist::PROJECT_FILE), e),
                },
                Ok(_) => OpenTarget::Candidate(path),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => OpenTarget::Candidate(path),
                Err(e) => unknown(&named, e),
            }
        }
        Err(e) => unknown(&path, e),
    }
}

/// `a/./b/../c` → `a/b/../c`: the path as typed, without `.` and trailing separators. `..` is
/// kept: the file system resolves it, and after a link that is the link target's parent, not
/// the folder the link is in (folding it by the text would open another project). On Windows a
/// drive without a root (`C:`, `C:Song`) is that drive's root: the drive's current folder,
/// which is what Windows means by it, is nothing a file window shows.
fn as_typed(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    let mut parts = path.components().peekable();
    while let Some(c) = parts.next() {
        match c {
            Component::CurDir => {}
            Component::Prefix(p) => {
                out.push(p.as_os_str());
                if matches!(p.kind(), std::path::Prefix::Disk(_)) && !matches!(parts.peek(), Some(Component::RootDir)) {
                    out.push(std::path::MAIN_SEPARATOR_STR);
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// A folder to go into, as the path bar shows it: without `..`. On Ubuntu the file system's
/// own answer (the real path: what `..` after a link meant); on Windows `..` is folded by the
/// text, which is how Windows itself reads it.
fn folder_as_meant(path: PathBuf) -> PathBuf {
    if !path.components().any(|c| c == std::path::Component::ParentDir) {
        return path;
    }
    #[cfg(not(windows))]
    {
        std::fs::canonicalize(&path).unwrap_or(path)
    }
    #[cfg(windows)]
    {
        use std::path::Component;
        let mut out = PathBuf::new();
        for c in path.components() {
            match c {
                // (the folder above a root is that root)
                Component::ParentDir => {
                    if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                        out.pop();
                    }
                }
                c => out.push(c),
            }
        }
        out
    }
}

/// Whether two paths are the same folder (by their real paths where they exist).
pub(crate) fn same_folder(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rawdawg-browser-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn song(dir: &Path, name: &str) {
        rawdawg_project::save_project_dir(&dir.join(name), &rawdawg_project::Project::new_default(name, serde_json::json!({}))).unwrap();
    }

    #[test]
    fn folders_come_first_then_projects_then_files_and_hidden_ones_are_marked() {
        let root = tmp("list");
        for d in ["beta", "Alpha", ".cache"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        song(&root, "Zed.rawdawg");
        song(&root, "apple.rawdawg");
        std::fs::write(root.join("notes.txt"), "x").unwrap();
        let l = list_dir(&root);
        assert!(l.error.is_none());
        let names: Vec<(&str, EntryKind, bool)> = l.entries.iter().map(|e| (e.name.as_str(), e.kind, e.hidden)).collect();
        assert_eq!(
            names,
            vec![
                (".cache", EntryKind::Folder, true),
                ("Alpha", EntryKind::Folder, false),
                ("beta", EntryKind::Folder, false),
                ("apple.rawdawg", EntryKind::Project, false),
                ("Zed.rawdawg", EntryKind::Project, false),
                ("notes.txt", EntryKind::File, false),
            ]
        );
        let missing = list_dir(&root.join("gone"));
        assert!(missing.entries.is_empty() && missing.error.as_deref().is_some_and(|e| e.contains("does not exist")), "{missing:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_without_permission_says_so() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp("perm");
        let locked = root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable_anyway = std::fs::read_dir(&locked).is_ok(); // root ignores permissions
        let l = list_dir(&locked);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !readable_anyway {
            assert!(l.error.as_deref().is_some_and(|e| e.contains("permission")), "{l:?}");
        }
    }

    #[test]
    fn listing_never_waits_for_a_slow_folder_and_keeps_only_the_latest_answer() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let slow = PathBuf::from("/slow");
        let list: ListFn = Arc::new(move |dir: &Path| {
            if dir == Path::new("/slow") {
                // a network folder that answers when the test says so
                let _ = release_rx.lock().unwrap().recv();
            }
            Listing { dir: dir.to_path_buf(), entries: vec![], error: None }
        });
        let mut lister = Lister::new(list);
        let t = std::time::Instant::now();
        lister.request(slow.clone());
        assert!(t.elapsed() < std::time::Duration::from_millis(500), "request returns at once");
        assert!(lister.poll().is_none() && lister.pending, "still reading");
        // the user moves on before the slow folder answered
        lister.request(PathBuf::from("/fast"));
        let got = (0..500).find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(2));
            lister.poll()
        });
        assert_eq!(got.map(|l| l.dir), Some(PathBuf::from("/fast")));
        release_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(lister.poll().is_none(), "the forgotten slow answer is dropped");
        assert!(!lister.pending);
    }

    #[test]
    fn names_follow_the_rules_of_both_systems() {
        assert_eq!(name_problem("Song"), None);
        assert_eq!(name_problem("Song v1.2"), None);
        assert_eq!(name_problem("Señor Ñandú ♪"), None);
        assert!(name_problem("   ").unwrap().contains("Type a name"));
        assert!(name_problem(".rawdawg").unwrap().contains("Type a name"));
        for bad in ["a<b", "a>b", "a:b", "a\"b", "a|b", "a?b", "a*b", "a\\b", "a/b", "tab\there"] {
            assert!(name_problem(bad).is_some_and(|p| p.contains("cannot contain")), "{bad}");
        }
        assert!(name_problem("Song.").unwrap().contains("dot or a space"));
        assert!(name_problem("Song ").unwrap().contains("dot or a space"));
        for reserved in ["CON", "nul", "Aux.mix", "COM1", "lpt9", "com3.rawdawg"] {
            assert!(name_problem(reserved).is_some_and(|p| p.contains("reserved")), "{reserved}");
        }
        for fine in ["CONCERT", "COM0", "COM10", "nullify", "Lpt"] {
            assert_eq!(name_problem(fine), None, "{fine}");
        }
        assert!(name_problem(&"x".repeat(250)).unwrap().contains("too long"));
    }

    #[test]
    fn typed_names_and_paths_resolve_to_a_project_folder() {
        let dir = Path::new("/music/projects");
        assert_eq!(resolve_target(dir, "Song").unwrap(), PathBuf::from("/music/projects/Song.rawdawg"));
        assert_eq!(resolve_target(dir, " Song v1.2 ").unwrap(), PathBuf::from("/music/projects/Song v1.2.rawdawg"));
        assert_eq!(resolve_target(dir, "Song.rawdawg").unwrap(), PathBuf::from("/music/projects/Song.rawdawg"));
        assert_eq!(resolve_target(dir, "mixes/Song").unwrap(), PathBuf::from("/music/projects/mixes/Song.rawdawg"));
        #[cfg(unix)]
        assert_eq!(resolve_target(dir, "/tmp/Other").unwrap(), PathBuf::from("/tmp/Other.rawdawg"));
        assert!(resolve_target(dir, "mixes/CON").is_err());
        assert!(resolve_target(dir, "").is_err());
        if let Some(u) = directories::UserDirs::new() {
            assert_eq!(resolve_target(dir, "~/Song").unwrap(), u.home_dir().join("Song.rawdawg"));
        }
    }

    #[test]
    fn targets_tell_new_folders_projects_and_obstacles_apart_and_free_names_count_on() {
        let root = tmp("targets");
        assert_eq!(target_state(&root, "Fresh"), TargetState::New(root.join("Fresh.rawdawg")));
        song(&root, "Song.rawdawg");
        assert_eq!(target_state(&root, "Song"), TargetState::Project(root.join("Song.rawdawg")));
        std::fs::create_dir_all(root.join("Docs.rawdawg")).unwrap();
        std::fs::write(root.join("Docs.rawdawg/letter.txt"), "x").unwrap();
        assert!(matches!(target_state(&root, "Docs"), TargetState::Problem(p) if p.contains("not a rawDAWg project")));
        std::fs::write(root.join("File.rawdawg"), "x").unwrap();
        assert!(matches!(target_state(&root, "File"), TargetState::Problem(p) if p.contains("A file named")));
        assert!(matches!(target_state(&root, "File.rawdawg/inside"), TargetState::Problem(p) if p.contains("“File.rawdawg” is a file, not a folder")));
        assert!(matches!(target_state(&root, "a?b"), TargetState::Problem(_)));
        assert_eq!(free_name(&root, "Song"), "Song 2");
        song(&root, "Song 2.rawdawg");
        assert_eq!(free_name(&root, "Song"), "Song 3");
        assert_eq!(free_name(&root, "Song 2"), "Song 3");
        assert_eq!(free_name(&root, "Song 2.rawdawg"), "Song 3");
        assert_eq!(free_name(&root, "Docs"), "Docs 2");
        // numbers too large to count on are part of the name (no overflow)
        assert_eq!(free_name(&root, "Song 4294967295"), "Song 4294967296");
        assert_eq!(free_name(&root, &format!("Song {}", u64::MAX)), format!("Song {} 2", u64::MAX));
        assert_eq!(free_name(&root, "Song 99999999999999999999999"), "Song 99999999999999999999999 2");
        // the tries are bounded: past them it offers a copy name
        for n in 2..(2 + FREE_NAME_TRIES) {
            std::fs::create_dir_all(root.join(format!("Many {n}.rawdawg"))).unwrap();
            std::fs::write(root.join(format!("Many {n}.rawdawg/x")), "").unwrap();
        }
        assert_eq!(free_name(&root, "Many"), "Many copy");
        // the open project is not offered for replacing; another one comes with a free name
        let info = target_info(&root, "Song", Some(&root.join("Song.rawdawg")));
        assert!(matches!(info.state, TargetState::Problem(p) if p.starts_with("This is the project you have open")));
        let info = target_info(&root, "Song", None);
        assert_eq!(info, TargetInfo { state: TargetState::Project(root.join("Song.rawdawg")), free: Some(Alternative { label: "Song 3".into(), typed: "Song 3".into() }) });
        // a typed folder stays in the alternative (relative or absolute), checked in that folder
        std::fs::create_dir_all(root.join("Drafts")).unwrap();
        song(&root.join("Drafts"), "Song.rawdawg");
        let info = target_info(Path::new("/elsewhere"), &format!("{}/Drafts/Song", root.display()), None);
        assert_eq!(info.free, Some(Alternative { label: "Song 2".into(), typed: format!("{}/Drafts/Song 2", root.display()) }), "Drafts has no Song 2");
        let info = target_info(&root, "Drafts/Song.rawdawg", None);
        assert_eq!(info.free, Some(Alternative { label: "Song 2".into(), typed: "Drafts/Song 2".into() }));
    }

    #[test]
    fn the_sidebar_lists_existing_folders_once() {
        let root = tmp("places");
        let a = root.join("A");
        let b = root.join("B");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let recent = vec![a.join("One.rawdawg"), a.join("Two.rawdawg"), b.join("Three.rawdawg"), root.join("gone/Four.rawdawg")];
        let p = places(&recent, Some(&b));
        let paths: Vec<&PathBuf> = p.iter().map(|p| &p.path).collect();
        assert!(paths.contains(&&a) && paths.contains(&&b));
        assert_eq!(paths.iter().filter(|p| ***p == a).count(), 1, "one entry per folder");
        assert!(!paths.contains(&&root.join("gone")), "missing folders are not offered");
        assert!(p.iter().any(|p| p.label.starts_with("Project folder")));
    }

    #[test]
    fn what_is_typed_to_open_is_a_folder_to_go_into_or_something_to_open() {
        let root = tmp("open");
        song(&root, "Song.rawdawg");
        std::fs::create_dir_all(root.join("Mixes")).unwrap();
        song(&root.join("Mixes"), "Deep.rawdawg");
        std::fs::write(root.join("notes.txt"), "x").unwrap();
        let project = root.join("Song.rawdawg");
        // a project by its name, with or without the suffix, and with a slash after it
        for typed in ["Song", "Song.rawdawg", " Song ", "Song/", "./Song.rawdawg"] {
            assert_eq!(resolve_open(&root, typed), OpenTarget::Candidate(project.clone()), "{typed:?}");
        }
        // (`..` is left for the file system to follow)
        assert_eq!(resolve_open(&root, "Mixes/../Song"), OpenTarget::Candidate(root.join("Mixes").join("..").join("Song.rawdawg")));
        // by a path: relative, absolute, its manifest and its marker (the open resolves those)
        assert_eq!(resolve_open(&root, "Mixes/Deep"), OpenTarget::Candidate(root.join("Mixes").join("Deep.rawdawg")));
        assert_eq!(resolve_open(Path::new("/elsewhere"), &project.display().to_string()), OpenTarget::Candidate(project.clone()));
        assert_eq!(resolve_open(&root, "Song.rawdawg/project.json"), OpenTarget::Candidate(project.join("project.json")));
        assert_eq!(resolve_open(&root, "Song.rawdawg/project.rawdawg"), OpenTarget::Candidate(project.join("project.rawdawg")));
        // a folder that is no project is a place to go, also the one above
        assert_eq!(resolve_open(&root, "Mixes"), OpenTarget::Folder(root.join("Mixes")));
        assert_eq!(resolve_open(&root.join("Mixes"), ".."), OpenTarget::Folder(root.clone()));
        assert_eq!(resolve_open(&root, &root.join("Mixes").display().to_string()), OpenTarget::Folder(root.join("Mixes")));
        // what is not there, and what is no project, are for the open to refuse: never a guess
        assert_eq!(resolve_open(&root, "Gone"), OpenTarget::Candidate(root.join("Gone")));
        assert_eq!(resolve_open(&root, "Gone.rawdawg"), OpenTarget::Candidate(root.join("Gone.rawdawg")));
        assert_eq!(resolve_open(&root, "notes.txt"), OpenTarget::Candidate(root.join("notes.txt")));
        // a plain folder wins over the project of the same name with the suffix (it is what was typed)
        std::fs::create_dir_all(root.join("Song")).unwrap();
        assert_eq!(resolve_open(&root, "Song"), OpenTarget::Folder(root.join("Song")));
        assert_eq!(resolve_open(&root, "Song.rawdawg"), OpenTarget::Candidate(project.clone()));
        if let Some(u) = directories::UserDirs::new() {
            assert!(matches!(resolve_open(&root, "~"), OpenTarget::Folder(p) | OpenTarget::Candidate(p) if p == u.home_dir()));
            assert_eq!(resolve_open(&root, "~/rawdawg-no-such-project-here"), OpenTarget::Candidate(u.home_dir().join("rawdawg-no-such-project-here")));
        }
    }

    #[test]
    fn a_typed_path_keeps_its_parent_steps_for_the_file_system() {
        for (typed, means) in [("/a/./b/../c", "/a/b/../c"), ("a/../../b", "a/../../b"), ("../../b", "../../b"), ("./a/", "a"), ("a/", "a")] {
            assert_eq!(as_typed(Path::new(typed)), PathBuf::from(means), "{typed:?}");
        }
    }

    /// (Ubuntu.) What is at a typed name cannot be told (a link that loops): that is the answer,
    /// never the project of that name with `.rawdawg` beside it; nor when the name is not there
    /// and the one with `.rawdawg` cannot be told.
    #[cfg(unix)]
    #[test]
    fn a_name_that_cannot_be_looked_up_is_never_another_project() {
        let root = tmp("lookup-error");
        song(&root, "Mix.rawdawg");
        std::os::unix::fs::symlink(root.join("Mix"), root.join("Mix")).unwrap();
        let r = resolve_open(&root, "Mix");
        assert!(matches!(&r, OpenTarget::Unknown(why) if why.contains("Mix")), "{r:?}");
        song(&root, "Loop");
        std::os::unix::fs::symlink(root.join("Loop.rawdawg"), root.join("Loop.rawdawg")).unwrap();
        std::fs::remove_dir_all(root.join("Loop")).unwrap();
        let r = resolve_open(&root, "Loop");
        assert!(matches!(&r, OpenTarget::Unknown(why) if why.contains("Loop.rawdawg")), "{r:?}");
        // (not there: the project of that name, as before)
        std::fs::remove_file(root.join("Mix")).unwrap();
        assert_eq!(resolve_open(&root, "Mix"), OpenTarget::Candidate(root.join("Mix.rawdawg")));
        // a readable folder whose project file cannot be looked up is not a plain folder: typed,
        // the error; in the Open window's list a project with that error as its id (Save As's
        // list shows it as a folder, as before)
        let odd = root.join("Odd.rawdawg");
        std::fs::create_dir_all(&odd).unwrap();
        std::os::unix::fs::symlink(odd.join("project.json"), odd.join("project.json")).unwrap();
        let r = resolve_open(&root, "Odd.rawdawg");
        assert!(matches!(&r, OpenTarget::Unknown(why) if why.contains("project.json")), "{r:?}");
        // and by its name without the suffix: judged the same (not a candidate to be asked about)
        let r = resolve_open(&root, "Odd");
        assert!(matches!(&r, OpenTarget::Unknown(why) if why.contains("Odd.rawdawg") && why.contains("project.json")), "{r:?}");
        // (a folder with the suffix and no project file, named without it: a place to go, as
        // when typed with it)
        std::fs::create_dir_all(root.join("Plain.rawdawg")).unwrap();
        assert_eq!(resolve_open(&root, "Plain"), OpenTarget::Folder(root.join("Plain.rawdawg")));
        assert_eq!(resolve_open(&root, "Plain.rawdawg"), OpenTarget::Folder(root.join("Plain.rawdawg")));
        let listed = |l: Listing| l.entries.into_iter().find(|e| e.name == "Odd.rawdawg").map(|e| (e.kind, e.project_id.map(|id| id.is_err())));
        assert_eq!(listed(list_dir_with_ids(&root)), Some((EntryKind::Project, Some(true))));
        assert_eq!(listed(list_dir(&root)), Some((EntryKind::Folder, None)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// (Ubuntu: a link to a folder elsewhere, and a project of the same name beside the link and
    /// beside its target.) `link/../Song` is the one beside the target, as the system reads it.
    #[cfg(unix)]
    #[test]
    fn parent_steps_after_a_link_follow_the_link() {
        let root = tmp("link-parent");
        let (work, archive) = (root.join("work"), root.join("archive"));
        std::fs::create_dir_all(archive.join("set")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::os::unix::fs::symlink(archive.join("set"), work.join("link")).unwrap();
        song(&work, "Song.rawdawg");
        song(&archive, "Song.rawdawg");
        let OpenTarget::Candidate(p) = resolve_open(&work, "link/../Song.rawdawg") else { panic!("a project") };
        assert_eq!(std::fs::canonicalize(&p).unwrap(), std::fs::canonicalize(archive.join("Song.rawdawg")).unwrap(), "{}", p.display());
        let OpenTarget::Candidate(p) = resolve_open(&work, "link/../Song") else { panic!("a project by its name") };
        assert_eq!(std::fs::canonicalize(&p).unwrap(), std::fs::canonicalize(archive.join("Song.rawdawg")).unwrap(), "{}", p.display());
        // and the folder `link/..` is the target's parent, shown without the `..`
        assert_eq!(resolve_open(&work, "link/.."), OpenTarget::Folder(std::fs::canonicalize(&archive).unwrap()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_listed_project_carries_the_id_its_manifest_had() {
        let root = tmp("listed-id");
        song(&root, "Song.rawdawg");
        std::fs::create_dir_all(root.join("Folder")).unwrap();
        std::fs::create_dir_all(root.join("Broken.rawdawg")).unwrap();
        std::fs::write(root.join("Broken.rawdawg").join("project.json"), "{ not json").unwrap();
        let id = rawdawg_project::load_project_dir(&root.join("Song.rawdawg")).unwrap().project_id;
        let listing = list_dir_with_ids(&root);
        let of = |n: &str| listing.entries.iter().find(|e| e.name == n).unwrap().project_id.clone();
        assert_eq!(of("Song.rawdawg"), Some(Ok(id)));
        assert_eq!(of("Folder"), None);
        assert!(matches!(of("Broken.rawdawg"), Some(Err(why)) if why.contains("not one rawDAWg can read")), "{:?}", of("Broken.rawdawg"));
        // Save As's listing reads no manifest
        assert!(list_dir(&root).entries.iter().all(|e| e.project_id.is_none()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_project_file_larger_than_the_limit_is_not_read_past_it() {
        let root = tmp("id-limit");
        song(&root, "Big.rawdawg");
        // (a sparse file: one byte over the limit, nothing written but its last byte)
        let f = std::fs::OpenOptions::new().write(true).truncate(true).open(root.join("Big.rawdawg").join("project.json")).unwrap();
        f.set_len(rawdawg_project::MAX_PROJECT_JSON_BYTES as u64 + 1).unwrap();
        assert_eq!(project_id_of(&root.join("Big.rawdawg")), Err("its project file is larger than a project file may be".into()));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// (Windows only: a drive's root keeps its separator, and a drive alone is its root.)
    #[cfg(windows)]
    #[test]
    fn a_typed_drive_is_its_root() {
        for (typed, means) in [("C:\\", "C:\\"), ("C:/", "C:\\"), ("C:", "C:\\"), ("C:Song", "C:\\Song"), ("C:\\a\\..\\b", "C:\\a\\..\\b")] {
            assert_eq!(as_typed(Path::new(typed)).as_os_str(), std::ffi::OsStr::new(means), "{typed:?}");
        }
        // a folder to go into is shown without `..`, folded as Windows reads it (also above the root)
        assert_eq!(folder_as_meant(PathBuf::from("C:\\a\\..\\..\\b")).as_os_str(), std::ffi::OsStr::new("C:\\b"));
        // the root of the drive the temporary folder is on is a folder to go into, typed either way
        let root = tmp("drive");
        if let Some(std::path::Component::Prefix(p)) = root.components().next()
            && matches!(p.kind(), std::path::Prefix::Disk(_))
        {
            let drive = p.as_os_str().to_string_lossy().into_owned();
            for typed in [format!("{drive}\\"), drive.clone()] {
                assert_eq!(resolve_open(&root, &typed), OpenTarget::Folder(PathBuf::from(format!("{drive}\\"))), "{typed:?}");
            }
        }
    }

    #[test]
    fn a_name_typed_with_a_trailing_slash_is_the_project_of_that_name() {
        let dir = Path::new("/music");
        assert_eq!(resolve_target(dir, "Song/").unwrap(), dir.join("Song.rawdawg"));
        assert_eq!(resolve_target(dir, "mixes/Song/").unwrap(), dir.join("mixes").join("Song.rawdawg"));
    }
}
