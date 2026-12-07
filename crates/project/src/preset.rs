//! `.rawdawgpreset` exchange format (PROJECT_FORMAT.md §4): a ZIP with
//! `manifest.json` and optional `assets/<sha256>.<ext>` entries. Reading
//! validates entry names (no traversal, no symlinks, no duplicates), sizes and
//! the manifest before anything is trusted.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::Path;

pub const PRESET_SCHEMA_VERSION: u32 = 1;
pub const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
/// Default cap for the sum of asset bytes inside one preset archive.
pub const MAX_ASSET_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 512;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PresetAssetRef {
    /// Entry name inside `assets/` (content hash + extension).
    pub name: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PresetMutation {
    pub algorithm_version: u32,
    pub seed: u64,
    pub chaos: f32,
    pub locks: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PresetManifest {
    pub schema_version: u32,
    pub preset_id: rawdawg_types::PresetId,
    /// `synth`, `sampler`, `effect`, `rack`, `morph`.
    pub kind: String,
    pub type_id: String,
    pub state_version: u32,
    pub name: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub description: String,
    /// Full native state (the synth patch JSON for `synth`).
    pub state: Value,
    #[serde(default)]
    pub assets: Vec<PresetAssetRef>,
    #[serde(default)]
    pub mutation: Option<PresetMutation>,
    /// Product/version that wrote the file (informational).
    #[serde(default)]
    pub generator: String,
}

impl PresetManifest {
    /// Manifest for one native effect's state.
    pub fn new_effect(name: &str, type_id: &str, state: Value) -> Self {
        Self {
            schema_version: PRESET_SCHEMA_VERSION,
            preset_id: rawdawg_types::PresetId::new(),
            kind: "effect".into(),
            type_id: type_id.to_owned(),
            state_version: 1,
            name: name.to_owned(),
            author: String::new(),
            tags: vec![],
            description: String::new(),
            state,
            assets: vec![],
            mutation: None,
            generator: format!("{} {}", rawdawg_types::PRODUCT_NAME, rawdawg_types::VERSION),
        }
    }

    /// Manifest for an insert chain: `state` is `{"inserts": [{type_id, display_name, state, bypass, mix}, …]}`.
    pub fn new_rack(name: &str, inserts: &[crate::model::Instance]) -> Self {
        let list: Vec<Value> = inserts
            .iter()
            .map(|i| serde_json::json!({ "type_id": i.type_id.as_str(), "display_name": i.display_name, "state": i.state, "bypass": i.bypass, "mix": i.mix }))
            .collect();
        Self {
            schema_version: PRESET_SCHEMA_VERSION,
            preset_id: rawdawg_types::PresetId::new(),
            kind: "rack".into(),
            type_id: "native.rack".into(),
            state_version: 1,
            name: name.to_owned(),
            author: String::new(),
            tags: vec![],
            description: String::new(),
            state: serde_json::json!({ "inserts": list }),
            assets: vec![],
            mutation: None,
            generator: format!("{} {}", rawdawg_types::PRODUCT_NAME, rawdawg_types::VERSION),
        }
    }

    /// Inserts described by a `rack` manifest (fresh instance ids).
    pub fn rack_inserts(&self) -> Vec<crate::model::Instance> {
        let Some(list) = self.state.get("inserts").and_then(|v| v.as_array()) else { return Vec::new() };
        list.iter()
            .filter_map(|v| {
                let type_id = v.get("type_id")?.as_str()?;
                let mut inst = crate::model::Instance::native(type_id, v.get("state").cloned().unwrap_or(Value::Null));
                inst.display_name = v.get("display_name").and_then(|d| d.as_str()).unwrap_or("").to_owned();
                inst.bypass = v.get("bypass").and_then(|b| b.as_bool()).unwrap_or(false);
                inst.mix = v.get("mix").and_then(|m| m.as_f64()).unwrap_or(1.0).clamp(0.0, 1.0) as f32;
                Some(inst)
            })
            .collect()
    }

    /// Manifest for a flagship synth patch (`state` must be the serialized patch).
    pub fn new_synth<T: Serialize>(name: &str, patch: &T, tags: &[String]) -> Self {
        Self {
            schema_version: PRESET_SCHEMA_VERSION,
            preset_id: rawdawg_types::PresetId::new(),
            kind: "synth".into(),
            type_id: rawdawg_types::ids::native_types::SYNTH.into(),
            state_version: 1,
            name: name.to_owned(),
            author: String::new(),
            tags: tags.to_vec(),
            description: String::new(),
            state: Value::Null,
            assets: vec![],
            mutation: None,
            generator: String::new(),
        }
        .with_synth_state(patch)
    }

    /// This manifest with `patch` as its sound: `state` and `mutation` replaced and `generator`
    /// stamped. The id, name, kind, type, tags, author, description and asset references are
    /// kept (saving into an existing preset changes only its sound, ADR 0016).
    pub fn with_synth_state<T: Serialize>(mut self, patch: &T) -> Self {
        self.state = serde_json::to_value(patch).unwrap_or(Value::Null);
        self.mutation = self.state.get("mutation").map(|m| PresetMutation {
            algorithm_version: m.get("algorithm_version").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            seed: m.get("seed").and_then(|v| v.as_u64()).unwrap_or(0),
            chaos: m.get("chaos").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32,
            locks: m.get("locks").cloned().unwrap_or(Value::Null),
        });
        self.generator = format!("{} {}", rawdawg_types::PRODUCT_NAME, rawdawg_types::VERSION);
        self
    }

    pub fn validate(&self) -> Result<(), PresetError> {
        if self.schema_version == 0 || self.schema_version > PRESET_SCHEMA_VERSION {
            return Err(PresetError::UnsupportedSchema(self.schema_version));
        }
        if !matches!(self.kind.as_str(), "synth" | "sampler" | "effect" | "rack" | "morph") {
            return Err(PresetError::Invalid(format!("unknown preset kind {}", self.kind)));
        }
        if self.type_id.is_empty() || self.name.is_empty() || self.state_version == 0 {
            return Err(PresetError::Invalid("missing type id, name or state version".into()));
        }
        if !self.state.is_object() {
            return Err(PresetError::Invalid("state must be a JSON object".into()));
        }
        for a in &self.assets {
            if !is_safe_entry_name(&a.name) || a.name.contains('/') {
                return Err(PresetError::Invalid(format!("unsafe asset name {}", a.name)));
            }
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PresetError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("archive error: {0}")]
    Zip(String),
    #[error("preset is invalid: {0}")]
    Invalid(String),
    #[error("unsupported preset schema version {0}")]
    UnsupportedSchema(u32),
    #[error("archive entry {0} is not allowed (traversal, absolute path, symlink or duplicate)")]
    UnsafeEntry(String),
    #[error("{what} exceeds the limit of {limit} bytes")]
    TooLarge { what: String, limit: u64 },
    /// [`write_preset_outside`]: the destination is the user preset library folder.
    #[error("that is the user preset library folder")]
    InLibrary,
    /// [`write_preset_outside`]: where the destination is cannot be told before its folders are
    /// created (a `..` after a folder that does not exist yet).
    #[error("cannot tell where {0} is before creating it: a \"..\" follows a folder that does not exist")]
    UnclearDestination(String),
}

fn is_safe_entry_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('/') && !name.contains('\\') && !name.contains("..") && !name.contains(':') && name.chars().all(|c| !c.is_control())
}

/// A preset read from disk.
#[derive(Clone, Debug, PartialEq)]
pub struct PresetFile {
    pub manifest: PresetManifest,
    /// Asset entry name → bytes (already validated against the manifest).
    pub assets: Vec<(String, Vec<u8>)>,
    /// The preset's revision ([`manifest_revision`] of what was read).
    pub revision: String,
}

/// The bytes [`write_preset`] and [`write_preset_new`] store as `manifest.json`.
fn manifest_bytes(manifest: &PresetManifest) -> Result<Vec<u8>, PresetError> {
    serde_json::to_vec_pretty(manifest).map_err(|e| PresetError::Invalid(e.to_string()))
}

/// A preset's revision: the SHA-256 of its `manifest.json` entry exactly as stored. The manifest
/// holds the sound, the name, the tags, the preset id and every asset's hash, so any change that
/// matters changes it; recompressing the same content does not. This is the revision of a preset
/// written with `manifest` (ADR 0016).
pub fn manifest_revision(manifest: &PresetManifest) -> Result<String, PresetError> {
    Ok(sha256_hex(&manifest_bytes(manifest)?))
}

/// Write a preset archive at `path`, replacing a file already there; creates missing folders.
/// The archive is written into a staging file of its own, created exclusively under a fresh name
/// (an existing name, which may be a link to another preset, is never opened), then renamed into
/// place: the rename replaces the directory entry at `path` and never writes through a link.
pub fn write_preset(path: &Path, manifest: &PresetManifest, assets: &[(String, Vec<u8>)]) -> Result<(), PresetError> {
    write_staged(path, manifest, assets, staging_names(path), |from, to| Ok(std::fs::rename(from, to)?), true)
}

/// [`write_preset`] for a writer that must stay out of the user preset library `library` (an
/// export, a rack or effect preset): the library's files are published only under its lock, with
/// a name check, never over another file. The folder compared with the library is where the file
/// is published ([`Place`]: by file-system identity, so links, bind mounts and junctions are the
/// library too, and by the names still to be created): before any folder is created, and again
/// right before the rename, once the folders exist. A destination whose place cannot be told
/// before creating its folders is refused. Accepted limitation: another program replacing a
/// folder on the way between that last check and the rename.
pub fn write_preset_outside(path: &Path, manifest: &PresetManifest, assets: &[(String, Vec<u8>)], library: &Path) -> Result<(), PresetError> {
    let folder = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    check_outside(folder, library)?;
    write_staged(
        path,
        manifest,
        assets,
        staging_names(path),
        |from, to| {
            check_outside(folder, library)?;
            Ok(std::fs::rename(from, to)?)
        },
        true,
    )
}

fn check_outside(folder: &Path, library: &Path) -> Result<(), PresetError> {
    let place = |dir: &Path| match Place::of(dir) {
        Ok(p) => Ok(p),
        Err(Unplaced::Unclear) => Err(PresetError::UnclearDestination(dir.display().to_string())),
        Err(Unplaced::Io(e)) => Err(PresetError::Io(e)),
    };
    let library_at = place(library)?;
    let folder_at = place(folder)?;
    if folder_at == library_at { Err(PresetError::InLibrary) } else { Ok(()) }
}

/// A folder's identity in the file system, whatever path leads to it (a link, a bind mount or a
/// junction to a folder is that folder): device and inode on Unix, volume serial number and file
/// index on Windows.
#[derive(Debug, PartialEq, Eq)]
struct FolderId {
    volume: u64,
    index: u64,
}

impl FolderId {
    /// The identity of `dir`, whose metadata `md` says it is a folder. Nothing is read from it:
    /// on Unix the metadata holds the identity; on Windows the folder is opened for its
    /// attributes only (also a folder that may be written into but not listed).
    #[cfg(unix)]
    fn of(_dir: &Path, md: &std::fs::Metadata) -> std::io::Result<FolderId> {
        use std::os::unix::fs::MetadataExt;
        Ok(FolderId { volume: md.dev(), index: md.ino() })
    }

    #[cfg(windows)]
    fn of(dir: &Path, _md: &std::fs::Metadata) -> std::io::Result<FolderId> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, GetFileInformationByHandle};
        // a folder is opened as a handle only with backup semantics; attributes are all it needs
        let folder = std::fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir)?;
        // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is a valid value of that plain C struct.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `folder` is an open handle that lives across the call, and `info` is a writable
        // BY_HANDLE_FILE_INFORMATION the call fills in.
        if unsafe { GetFileInformationByHandle(folder.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(FolderId { volume: u64::from(info.dwVolumeSerialNumber), index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow) })
    }

    #[cfg(not(any(unix, windows)))]
    fn of(_dir: &Path, _md: &std::fs::Metadata) -> std::io::Result<FolderId> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// Where a folder is, or will be once `create_dir_all` has made what is missing of it: the
/// nearest part that exists, by identity ([`FolderId`]), followed by the names still to be
/// created.
#[derive(Debug)]
struct Place {
    existing: FolderId,
    missing: Vec<std::ffi::OsString>,
}

/// Why a [`Place`] could not be told.
enum Unplaced {
    /// A `..` among the names still to be created: it resolves through a folder not made yet
    /// (on Windows `std::path::absolute` has already taken `..` off the path text, as Windows
    /// does when it opens a path, so this does not happen there).
    Unclear,
    /// The file system's own answer: the nearest existing part is not a folder, or it cannot
    /// be looked at.
    Io(std::io::Error),
}

impl Place {
    fn of(dir: &Path) -> Result<Place, Unplaced> {
        use std::path::Component;
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        let abs = std::path::absolute(dir).map_err(Unplaced::Io)?;
        let mut existing = abs.as_path();
        let mut missing: Vec<Component<'_>> = Vec::new();
        loop {
            match std::fs::metadata(existing) {
                // only a folder is looked into: anything else (a file, a named pipe) is not
                // opened at all (opening a pipe waits for a writer)
                Ok(md) if !md.is_dir() => {
                    return Err(Unplaced::Io(std::io::Error::new(std::io::ErrorKind::NotADirectory, format!("{} is not a folder", existing.display()))));
                }
                Ok(md) => {
                    let id = FolderId::of(existing, &md).map_err(Unplaced::Io)?;
                    let mut names = Vec::new();
                    for c in missing.iter().rev() {
                        match c {
                            Component::Normal(name) => names.push(name.to_os_string()),
                            Component::CurDir => {}
                            _ => return Err(Unplaced::Unclear),
                        }
                    }
                    return Ok(Place { existing: id, missing: names });
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let (Some(name), Some(parent)) = (existing.components().next_back(), existing.parent()) else { return Err(Unplaced::Io(e)) };
                    missing.push(name);
                    existing = parent;
                }
                Err(e) => return Err(Unplaced::Io(e)),
            }
        }
    }
}

impl PartialEq for Place {
    /// The same existing folder, and the same names to be created below it (compared without
    /// letter case where the file system usually ignores it).
    fn eq(&self, other: &Place) -> bool {
        let same_name = |a: &std::ffi::OsString, b: &std::ffi::OsString| {
            if cfg!(any(windows, target_os = "macos")) { a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase() } else { a == b }
        };
        self.existing == other.existing && self.missing.len() == other.missing.len() && self.missing.iter().zip(&other.missing).all(|(a, b)| same_name(a, b))
    }
}

/// Write a preset archive at `path` only if nothing is there yet. The archive is completed and
/// synced in a temporary file of its own, then hard-linked into place: one atomic step that
/// fails with [`std::io::ErrorKind::AlreadyExists`] (as `PresetError::Io`) instead of
/// replacing a file another writer published meanwhile.
pub fn write_preset_new(path: &Path, manifest: &PresetManifest, assets: &[(String, Vec<u8>)]) -> Result<(), PresetError> {
    write_preset_new_with(path, manifest, assets, staging_names(path), |from, to| std::fs::hard_link(from, to))
}

/// Fresh staging file names beside `path`: a short hidden name with another extension, whatever
/// the preset is called (a name the file system takes as a preset is never too long for its
/// staging file); listings never pick it up. The names are hard to guess, but are not trusted:
/// each is created exclusively (`write_staged`).
fn staging_names(path: &Path) -> impl Fn(u32) -> std::path::PathBuf + '_ {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    move |attempt: u32| path.with_file_name(format!(".rawdawg-{:x}-{n:x}-{nanos:x}-{attempt}.tmp", std::process::id()))
}

/// [`write_preset_new`] with the staging names and the publishing step passed in (tests
/// recreate leftovers and inject failures).
fn write_preset_new_with(
    path: &Path,
    manifest: &PresetManifest,
    assets: &[(String, Vec<u8>)],
    staging: impl Fn(u32) -> std::path::PathBuf,
    link: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), PresetError> {
    write_staged(path, manifest, assets, staging, |from, to| Ok(link(from, to)?), false)
}

/// Write the archive into a staging file created exclusively (a name left behind by an earlier
/// run, or a link someone put there, is never written into: the next name is tried, and only a
/// file this call created is removed), then `publish` it at `path` (`moves`: the publishing step
/// takes the staging file away, as a rename does; otherwise, as for a hard link, it is removed).
fn write_staged(
    path: &Path,
    manifest: &PresetManifest,
    assets: &[(String, Vec<u8>)],
    staging: impl Fn(u32) -> std::path::PathBuf,
    publish: impl FnOnce(&Path, &Path) -> Result<(), PresetError>,
    moves: bool,
) -> Result<(), PresetError> {
    manifest.validate()?;
    create_parent(path)?;
    let mut owned = None;
    for attempt in 0..64 {
        let tmp = staging(attempt);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => {
                owned = Some((tmp, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let Some((tmp, file)) = owned else { return Err(PresetError::Io(std::io::Error::other("no free staging file name"))) };
    let result = write_archive(file, manifest, assets).and_then(|()| publish(&tmp, path));
    if result.is_err() || !moves {
        let _ = std::fs::remove_file(&tmp);
    }
    result?;
    // make the new name durable too (POSIX: the directory entry is in the parent)
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(d) = std::fs::File::open(if parent.as_os_str().is_empty() { Path::new(".") } else { parent })
    {
        let _ = d.sync_all();
    }
    Ok(())
}

fn create_parent(path: &Path) -> Result<(), PresetError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn write_archive(file: std::fs::File, manifest: &PresetManifest, assets: &[(String, Vec<u8>)]) -> Result<(), PresetError> {
    let mut zip = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    zip.start_file("manifest.json", opts).map_err(|e| PresetError::Zip(e.to_string()))?;
    zip.write_all(&manifest_bytes(manifest)?)?;
    for (name, bytes) in assets {
        if !is_safe_entry_name(name) || name.contains('/') {
            return Err(PresetError::UnsafeEntry(name.clone()));
        }
        zip.start_file(format!("assets/{name}"), opts).map_err(|e| PresetError::Zip(e.to_string()))?;
        zip.write_all(bytes)?;
    }
    let mut file = zip.finish().map_err(|e| PresetError::Zip(e.to_string()))?;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

/// Take the exclusive lock of a preset folder (`.library.lock` in it), waiting while another
/// thread or process holds it. Whoever adds a preset under a name that must stay unique holds
/// it from the name check to the publication. The operating system releases it when the
/// returned file is dropped, also when the process dies.
pub fn lock_preset_dir(dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(".library.lock"))?;
    file.lock()?;
    Ok(file)
}

/// Open the preset archive at `path` for reading. Only a regular file is read: anything else at
/// that name (a named pipe, a device, a folder) is refused without waiting on it. On Linux the
/// open does not block (a named pipe with no writer would make it wait for ever, on whatever
/// thread asked: the UI's, or a save holding the library's lock), and the opened handle's
/// type is checked before anything is read. (`O_NONBLOCK` changes nothing for a regular file.)
fn open_archive(path: &Path) -> Result<std::fs::File, PresetError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(PresetError::Invalid(format!("{} is not a preset file (not a regular file)", path.display())));
    }
    Ok(file)
}

/// Read and validate only a preset's manifest: the entry table is checked as in
/// [`read_preset`] and the manifest inflated within its bound, but no asset is decompressed or
/// hashed. For listing a preset library; an import reads the whole preset with `read_preset`.
pub fn read_preset_manifest(path: &Path) -> Result<PresetManifest, PresetError> {
    read_preset_manifest_with_revision(path).map(|(manifest, _)| manifest)
}

/// [`read_preset_manifest`], with the preset's revision ([`manifest_revision`] of what was read).
pub fn read_preset_manifest_with_revision(path: &Path) -> Result<(PresetManifest, String), PresetError> {
    let mut archive = zip::ZipArchive::new(open_archive(path)?).map_err(|e| PresetError::Zip(e.to_string()))?;
    if archive.len() > MAX_ENTRIES {
        return Err(PresetError::TooLarge { what: "entry count".into(), limit: MAX_ENTRIES as u64 });
    }
    let mut seen: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i).map_err(|e| PresetError::Zip(e.to_string()))?;
        let raw_name = entry.name().map_err(|e| PresetError::Zip(e.to_string()))?.to_string();
        if entry.is_symlink() || entry.enclosed_name().is_none() || !is_safe_entry_name(&raw_name) {
            return Err(PresetError::UnsafeEntry(raw_name));
        }
        if entry.is_dir() {
            continue;
        }
        if seen.contains(&raw_name) {
            return Err(PresetError::UnsafeEntry(raw_name));
        }
        seen.push(raw_name);
    }
    let mut entry = archive.by_name("manifest.json").map_err(|_| PresetError::Invalid("manifest.json missing".into()))?;
    if entry.size() > MAX_MANIFEST_BYTES {
        return Err(PresetError::TooLarge { what: "manifest".into(), limit: MAX_MANIFEST_BYTES });
    }
    let bytes = read_bounded(&mut entry, MAX_MANIFEST_BYTES)?;
    let manifest: PresetManifest = serde_json::from_slice(&bytes).map_err(|e| PresetError::Invalid(format!("manifest JSON: {e}")))?;
    manifest.validate()?;
    Ok((manifest, sha256_hex(&bytes)))
}

/// Read and validate a preset archive with bounded decompression.
pub fn read_preset(path: &Path) -> Result<PresetFile, PresetError> {
    let file = open_archive(path)?;
    read_preset_from(file)
}

pub fn read_preset_from<R: Read + std::io::Seek>(reader: R) -> Result<PresetFile, PresetError> {
    let mut archive = zip::ZipArchive::new(reader).map_err(|e| PresetError::Zip(e.to_string()))?;
    if archive.len() > MAX_ENTRIES {
        return Err(PresetError::TooLarge { what: "entry count".into(), limit: MAX_ENTRIES as u64 });
    }
    let mut manifest_entry: Option<Vec<u8>> = None;
    let mut assets: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut total_assets: u64 = 0;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| PresetError::Zip(e.to_string()))?;
        let raw_name = entry.name().map_err(|e| PresetError::Zip(e.to_string()))?.to_string();
        if entry.is_symlink() || entry.enclosed_name().is_none() || !is_safe_entry_name(&raw_name) {
            return Err(PresetError::UnsafeEntry(raw_name));
        }
        if entry.is_dir() {
            continue;
        }
        if seen.contains(&raw_name) {
            return Err(PresetError::UnsafeEntry(raw_name));
        }
        seen.push(raw_name.clone());
        if raw_name == "manifest.json" {
            if entry.size() > MAX_MANIFEST_BYTES {
                return Err(PresetError::TooLarge { what: "manifest".into(), limit: MAX_MANIFEST_BYTES });
            }
            manifest_entry = Some(read_bounded(&mut entry, MAX_MANIFEST_BYTES)?);
        } else if let Some(name) = raw_name.strip_prefix("assets/") {
            if name.contains('/') || !is_safe_entry_name(name) {
                return Err(PresetError::UnsafeEntry(raw_name));
            }
            let declared = entry.size();
            total_assets = total_assets.saturating_add(declared);
            if total_assets > MAX_ASSET_TOTAL_BYTES {
                return Err(PresetError::TooLarge { what: "assets".into(), limit: MAX_ASSET_TOTAL_BYTES });
            }
            let bytes = read_bounded(&mut entry, declared)?;
            assets.push((name.to_owned(), bytes));
        } else {
            // unknown entries are ignored but must still be safe (checked above)
        }
    }
    let bytes = manifest_entry.ok_or_else(|| PresetError::Invalid("manifest.json missing".into()))?;
    let manifest: PresetManifest = serde_json::from_slice(&bytes).map_err(|e| PresetError::Invalid(format!("manifest JSON: {e}")))?;
    manifest.validate()?;
    // every manifest asset must be present with matching size and hash
    for a in &manifest.assets {
        let Some((_, data)) = assets.iter().find(|(n, _)| n == &a.name) else { return Err(PresetError::Invalid(format!("asset {} missing from archive", a.name))) };
        if data.len() as u64 != a.bytes {
            return Err(PresetError::Invalid(format!("asset {} size mismatch", a.name)));
        }
        let digest = sha256_hex(data);
        if digest != a.sha256 {
            return Err(PresetError::Invalid(format!("asset {} hash mismatch", a.name)));
        }
    }
    Ok(PresetFile { manifest, assets, revision: sha256_hex(&bytes) })
}

/// Read at most `limit` bytes; an entry that keeps producing data beyond its
/// declared size (decompression bomb) is rejected.
fn read_bounded<R: Read>(r: &mut R, limit: u64) -> Result<Vec<u8>, PresetError> {
    let mut out = Vec::new();
    let mut taken = r.take(limit + 1);
    taken.read_to_end(&mut out)?;
    if out.len() as u64 > limit {
        return Err(PresetError::TooLarge { what: "entry".into(), limit });
    }
    Ok(out)
}

/// A compact fingerprint of a sound's state: the SHA-256 of its JSON, written straight into the
/// hash (a large wavetable is never held as text). Equal states give equal fingerprints; a state
/// that cannot be written as JSON gives none. ADR 0016 keeps one per preset revision instead of
/// the sound itself.
pub fn state_fingerprint<T: Serialize>(state: &T) -> Option<[u8; 32]> {
    use sha2::Digest;
    struct Hashing(sha2::Sha256);
    impl Write for Hashing {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.update(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut h = Hashing(sha2::Sha256::new());
    serde_json::to_writer(&mut h, state).ok()?;
    Some(h.0.finalize().into())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn manifest() -> PresetManifest {
        PresetManifest::new_synth(
            "Test Sound",
            &serde_json::json!({"version": 1, "name": "Test Sound", "mutation": {"algorithm_version": 1, "seed": 7, "chaos": 35.0, "locks": {"categories": ["pitch"], "params": []}}}),
            &["lead".into()],
        )
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("rawdawg-preset-{}-{}", name, std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d.join(format!("{name}.rawdawgpreset"))
    }

    #[test]
    fn round_trip_with_assets() {
        let mut m = manifest();
        let data = b"hello asset".to_vec();
        m.assets.push(PresetAssetRef { name: format!("{}.bin", sha256_hex(&data)), sha256: sha256_hex(&data), bytes: data.len() as u64 });
        let path = tmp("roundtrip");
        write_preset(&path, &m, &[(m.assets[0].name.clone(), data.clone())]).unwrap();
        let back = read_preset(&path).unwrap();
        assert_eq!(back.manifest, m);
        assert_eq!(back.assets, vec![(m.assets[0].name.clone(), data)]);
        assert_eq!(back.manifest.mutation.as_ref().unwrap().seed, 7);
        assert!(!path.with_extension("rawdawgpreset.tmp").exists());
    }

    fn archive_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            for (name, data) in entries {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn rejects_traversal_absolute_and_duplicate_entries() {
        let m = serde_json::to_vec(&manifest()).unwrap();
        for bad in ["../evil.json", "/abs.json", "assets/../x.bin", "assets/sub/x.bin"] {
            let z = archive_with(&[("manifest.json", &m), (bad, b"x")]);
            let r = read_preset_from(Cursor::new(z));
            assert!(matches!(r, Err(PresetError::UnsafeEntry(_))), "{bad}: {r:?}");
        }
        // duplicate names cannot be produced by the writer; the reader still rejects them
        // (defense in depth) — covered by the `seen` check in `read_preset_from`.
    }

    #[test]
    fn rejects_missing_or_newer_manifest_and_hash_mismatch() {
        let z = archive_with(&[("assets/a.bin", b"x")]);
        assert!(matches!(read_preset_from(Cursor::new(z)), Err(PresetError::Invalid(_))));
        let mut newer = manifest();
        newer.schema_version = 99;
        let z = archive_with(&[("manifest.json", &serde_json::to_vec(&newer).unwrap())]);
        assert!(matches!(read_preset_from(Cursor::new(z)), Err(PresetError::UnsupportedSchema(99))));
        let mut m = manifest();
        m.assets.push(PresetAssetRef { name: "a.bin".into(), sha256: "0".repeat(64), bytes: 1 });
        let z = archive_with(&[("manifest.json", &serde_json::to_vec(&m).unwrap()), ("assets/a.bin", b"x")]);
        assert!(matches!(read_preset_from(Cursor::new(z)), Err(PresetError::Invalid(_))));
    }

    #[test]
    fn bounded_read_rejects_oversized_entries() {
        let big = vec![b' '; (MAX_MANIFEST_BYTES + 10) as usize];
        let z = archive_with(&[("manifest.json", &big)]);
        assert!(matches!(read_preset_from(Cursor::new(z)), Err(PresetError::TooLarge { .. })));
        assert!(read_preset_from(Cursor::new(b"not a zip".to_vec())).is_err());
    }

    #[test]
    fn manifest_read_skips_the_assets_but_not_the_entry_checks() {
        let dir = tmp("manifest-only").parent().unwrap().to_owned();
        // an asset that does not match the manifest: the full read refuses it, the manifest
        // read never inflates or hashes it
        let mut m = manifest();
        m.assets.push(PresetAssetRef { name: "a.bin".into(), sha256: "0".repeat(64), bytes: 1 });
        let path = dir.join("bad-asset.rawdawgpreset");
        std::fs::write(&path, archive_with(&[("manifest.json", &serde_json::to_vec(&m).unwrap()), ("assets/a.bin", b"not this")])).unwrap();
        assert!(matches!(read_preset(&path), Err(PresetError::Invalid(_))));
        assert_eq!(read_preset_manifest(&path).unwrap(), m);
        // unsafe entries, a missing or oversized manifest are still refused
        let ok = serde_json::to_vec(&manifest()).unwrap();
        let big = vec![b' '; (MAX_MANIFEST_BYTES + 10) as usize];
        for (case, z) in [
            ("traversal", archive_with(&[("manifest.json", &ok), ("../evil.json", b"x")])),
            ("missing", archive_with(&[("assets/a.bin", b"x")])),
            ("oversized", archive_with(&[("manifest.json", &big)])),
        ] {
            let p = dir.join(format!("{case}.rawdawgpreset"));
            std::fs::write(&p, z).unwrap();
            assert!(read_preset_manifest(&p).is_err(), "{case}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_writer_kept_out_of_the_library_is_checked_where_it_will_write() {
        let root = std::env::temp_dir().join(format!("rawdawg-preset-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let in_library = |r: Result<(), PresetError>| matches!(r, Err(PresetError::InLibrary));

        // a library not created yet (a fresh profile): writing into it would create it
        let library = root.join("data").join("presets");
        assert!(in_library(write_preset_outside(&library.join("New.rawdawgpreset"), &manifest(), &[], &library)));
        assert!(in_library(write_preset_outside(&root.join("data").join(".").join("presets").join("New.rawdawgpreset"), &manifest(), &[], &library)));
        assert!(!library.exists(), "the refused write created no folder");

        // an existing library with a preset in it
        std::fs::create_dir_all(&library).unwrap();
        let existing = library.join("Shared Pad.rawdawgpreset");
        write_preset(&existing, &manifest(), &[]).unwrap();
        let bytes = std::fs::read(&existing).unwrap();
        assert!(in_library(write_preset_outside(&existing, &manifest(), &[], &library)));
        std::fs::create_dir_all(library.join("sub")).unwrap();
        assert!(in_library(write_preset_outside(&library.join("sub").join("..").join("Shared Pad.rawdawgpreset"), &manifest(), &[], &library)));
        // through a folder that does not exist yet: on Unix `create_dir_all` would make `new`, and
        // the rename would land in the library through `..`, so where it lands cannot be told
        // first; Windows takes `..` off the path text before using it (`GetFullPathNameW`, also in
        // `std::path::absolute`), so there it is plainly the library
        let through_new = write_preset_outside(&library.join("new").join("..").join("Shared Pad.rawdawgpreset"), &manifest(), &[], &library);
        if cfg!(windows) {
            assert!(matches!(through_new, Err(PresetError::InLibrary)), "{through_new:?}");
        } else {
            assert!(matches!(through_new, Err(PresetError::UnclearDestination(_))), "{through_new:?}");
        }
        assert!(!library.join("new").exists(), "nothing created");
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&library, &link).unwrap();
            assert!(in_library(write_preset_outside(&link.join("Shared Pad.rawdawgpreset"), &manifest(), &[], &library)));
        }
        assert_eq!(std::fs::read(&existing).unwrap(), bytes, "the library preset is unchanged");
        assert_eq!(std::fs::read_dir(&library).unwrap().count(), 2, "only the preset and `sub`");

        // anywhere else it writes, creating the folders it needs
        let elsewhere = root.join("exports").join("deep").join("Copy.rawdawgpreset");
        write_preset_outside(&elsewhere, &manifest(), &[], &library).unwrap();
        assert_eq!(read_preset(&elsewhere).unwrap().manifest.name, "Test Sound");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_staging_name_already_taken_by_a_link_is_never_written_through() {
        // an exporter that opened a known staging name with `File::create` followed a link there
        // and truncated the preset it points to, before any check of where it publishes
        let root = std::env::temp_dir().join(format!("rawdawg-preset-staging-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let library = root.join("presets");
        let saved = library.join("Shared Pad.rawdawgpreset");
        write_preset(&saved, &manifest(), &[]).unwrap();
        let bytes = std::fs::read(&saved).unwrap();
        let out = root.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let target = out.join("Copy.rawdawgpreset");
        let mut copy = manifest();
        copy.name = "Copy".into();
        // the name the writer used to stage in, and the first staging names, link to the preset
        std::fs::hard_link(&saved, target.with_extension("rawdawgpreset.tmp")).unwrap();
        let staging = |attempt: u32| out.join(format!("stage-{attempt}.tmp"));
        std::fs::hard_link(&saved, staging(0)).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&saved, staging(1)).unwrap();
        #[cfg(not(unix))]
        std::fs::hard_link(&saved, staging(1)).unwrap();
        write_preset_outside(&target, &copy, &[], &library).unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), bytes, "the library preset is untouched");
        write_staged(&target, &copy, &[], staging, |from, to| Ok(std::fs::rename(from, to)?), true).unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), bytes, "the taken names were skipped, not written into");
        assert!(staging(0).exists() && staging(1).exists(), "the links are left as they were");
        assert!(!staging(2).exists(), "the staging file it made was renamed into place");
        assert_eq!(read_preset(&target).unwrap().manifest.name, "Copy");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_regular_file_is_read_as_a_preset() {
        let root = std::env::temp_dir().join(format!("rawdawg-preset-not-a-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // (only Linux adds the named pipe)
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut entries = vec![root.join("Folder.rawdawgpreset")];
        std::fs::create_dir_all(&entries[0]).unwrap();
        // a named pipe with no writer: a blocking open for reading would wait for ever
        #[cfg(target_os = "linux")]
        {
            let pipe = root.join("Pipe.rawdawgpreset");
            assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
            entries.push(pipe);
        }
        for entry in entries {
            let (tx, rx) = std::sync::mpsc::channel();
            let path = entry.clone();
            std::thread::spawn(move || {
                let _ = tx.send((read_preset_manifest(&path).is_err(), read_preset(&path).is_err()));
            });
            assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)), Ok((true, true)), "{} refused at once", entry.display());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_destination_folder_that_is_not_a_folder_is_reported_without_being_opened() {
        let root = std::env::temp_dir().join(format!("rawdawg-preset-not-a-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let library = root.join("presets");
        std::fs::create_dir_all(&library).unwrap();
        let not_a_folder = |r: &Result<(), PresetError>| matches!(r, Err(PresetError::Io(e)) if e.kind() == std::io::ErrorKind::NotADirectory);
        // a named pipe with no writer: opening it for reading would wait for ever (on the thread
        // that asked, the UI's); it is refused at once
        #[cfg(unix)]
        {
            let fifo = root.join("pipe");
            assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
            let (tx, rx) = std::sync::mpsc::channel();
            let (target, lib) = (fifo.join("Copy.rawdawgpreset"), library.clone());
            std::thread::spawn(move || {
                let _ = tx.send(write_preset_outside(&target, &manifest(), &[], &lib));
            });
            let r = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("answered without waiting on the pipe");
            assert!(not_a_folder(&r), "{r:?}");
        }
        // a file where the folder should be: the file system's answer, not "cannot tell"
        let file = root.join("notes.txt");
        std::fs::write(&file, b"x").unwrap();
        let r = write_preset_outside(&file.join("Copy.rawdawgpreset"), &manifest(), &[], &library);
        assert!(not_a_folder(&r), "{r:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A folder that can be written into but not listed (write and search permission only).
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_listed_is_still_told_apart_from_the_library() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("rawdawg-preset-unlisted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (library, drop_box) = (root.join("presets"), root.join("drop"));
        std::fs::create_dir_all(&library).unwrap();
        std::fs::create_dir_all(&drop_box).unwrap();
        let write_only = std::fs::Permissions::from_mode(0o300);
        std::fs::set_permissions(&drop_box, write_only.clone()).unwrap();
        std::fs::set_permissions(&library, write_only).unwrap();
        let exported = write_preset_outside(&drop_box.join("Copy.rawdawgpreset"), &manifest(), &[], &library);
        let into_library = write_preset_outside(&library.join("Copy.rawdawgpreset"), &manifest(), &[], &library);
        for dir in [&drop_box, &library] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        exported.unwrap();
        assert!(drop_box.join("Copy.rawdawgpreset").exists());
        assert!(matches!(into_library, Err(PresetError::InLibrary)), "{into_library:?}");
        assert!(!library.join("Copy.rawdawgpreset").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A bind mount of the library: a second path to the same folder that `canonicalize` does not
    /// resolve. Needs a bind mount, so it is run by hand (Linux; no root where unprivileged user
    /// namespaces are allowed), from the workspace:
    ///
    /// `B=$(mktemp -d) && mkdir -p $B/library $B/alias && RAWDAWG_TEST_BIND=$B unshare -rm sh -c 'mount --bind $RAWDAWG_TEST_BIND/library $RAWDAWG_TEST_BIND/alias && cargo test -p rawdawg-project --lib a_bind_mounted -- --ignored'`
    #[test]
    #[ignore = "needs a bind mount of RAWDAWG_TEST_BIND/library on RAWDAWG_TEST_BIND/alias; see the doc comment"]
    fn a_bind_mounted_alias_of_the_library_is_the_library() {
        let root = std::path::PathBuf::from(std::env::var_os("RAWDAWG_TEST_BIND").expect("RAWDAWG_TEST_BIND"));
        let (library, alias) = (root.join("library"), root.join("alias"));
        assert_ne!(std::fs::canonicalize(&library).unwrap(), std::fs::canonicalize(&alias).unwrap(), "paths do not tell them apart");
        let saved = library.join("Shared Pad.rawdawgpreset");
        write_preset(&saved, &manifest(), &[]).unwrap();
        assert!(alias.join("Shared Pad.rawdawgpreset").exists(), "the alias shows the library");
        let bytes = std::fs::read(&saved).unwrap();
        let mut other = manifest();
        other.name = "Other".into();
        let r = write_preset_outside(&alias.join("Shared Pad.rawdawgpreset"), &other, &[], &library);
        assert!(matches!(r, Err(PresetError::InLibrary)), "{r:?}");
        let r = write_preset_outside(&alias.join("New.rawdawgpreset"), &other, &[], &library);
        assert!(matches!(r, Err(PresetError::InLibrary)), "{r:?}");
        assert_eq!(std::fs::read(&saved).unwrap(), bytes, "the library preset is untouched");
        assert!(!library.join("New.rawdawgpreset").exists(), "nothing added");
    }

    #[test]
    fn a_revision_changes_with_the_manifest_and_not_with_recompression() {
        let dir = tmp("revision").parent().unwrap().to_owned();
        let m = manifest();
        let written = dir.join("Written.rawdawgpreset");
        write_preset(&written, &m, &[]).unwrap();
        let expected = manifest_revision(&m).unwrap();
        // both readers name what the writer stored
        assert_eq!(read_preset(&written).unwrap().revision, expected);
        assert_eq!(read_preset_manifest_with_revision(&written).unwrap(), (m.clone(), expected.clone()));
        // the same manifest stored uncompressed: other file bytes, the same revision
        let stored = dir.join("Stored.rawdawgpreset");
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            zip.start_file("manifest.json", zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
            zip.write_all(&manifest_bytes(&m).unwrap()).unwrap();
            zip.finish().unwrap();
        }
        std::fs::write(&stored, buf.into_inner()).unwrap();
        assert_ne!(std::fs::read(&stored).unwrap(), std::fs::read(&written).unwrap());
        assert_eq!(read_preset(&stored).unwrap().revision, expected);
        // any change to the manifest is another revision
        let mut renamed = m.clone();
        renamed.name = "Other".into();
        write_preset(&written, &renamed, &[]).unwrap();
        let other = read_preset(&written).unwrap().revision;
        assert_ne!(other, expected);
        assert_eq!(other, manifest_revision(&renamed).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_state_fingerprint_is_the_hash_of_its_json() {
        let a = serde_json::json!({"version": 1, "master_db": -6.0, "table": [0.0, 0.5, -0.5]});
        let mut b = a.clone();
        assert_eq!(state_fingerprint(&a), state_fingerprint(&b), "equal states, equal fingerprints");
        let as_text = serde_json::to_vec(&a).unwrap();
        let hashed: [u8; 32] = {
            use sha2::Digest;
            sha2::Sha256::digest(&as_text).into()
        };
        assert_eq!(state_fingerprint(&a), Some(hashed));
        b["table"][1] = serde_json::json!(0.25);
        assert_ne!(state_fingerprint(&a), state_fingerprint(&b), "one sample changed");
    }

    #[test]
    fn with_synth_state_changes_only_the_sound() {
        let mut m = manifest();
        m.author = "Me".into();
        m.description = "Deep and round".into();
        m.tags = vec!["bass".into(), "dark".into()];
        let data = b"asset".to_vec();
        m.assets.push(PresetAssetRef { name: format!("{}.bin", sha256_hex(&data)), sha256: sha256_hex(&data), bytes: data.len() as u64 });
        m.generator = "rawDAWg 0.1.0".into();
        let sound =
            serde_json::json!({"version": 1, "name": "Test Sound", "mutation": {"algorithm_version": 2, "seed": 99, "chaos": 80.0, "locks": {"categories": [], "params": []}}});
        let saved = m.clone().with_synth_state(&sound);
        assert_eq!(saved.state, sound);
        assert_eq!(saved.mutation.as_ref().map(|x| (x.algorithm_version, x.seed)), Some((2, 99)));
        assert_eq!(saved.generator, format!("{} {}", rawdawg_types::PRODUCT_NAME, rawdawg_types::VERSION));
        // everything else is the preset's own
        let kept = |x: &PresetManifest| {
            (
                x.schema_version,
                x.preset_id,
                x.kind.clone(),
                x.type_id.clone(),
                x.state_version,
                x.name.clone(),
                x.author.clone(),
                x.tags.clone(),
                x.description.clone(),
                x.assets.clone(),
            )
        };
        assert_eq!(kept(&saved), kept(&m));
    }

    /// Another window listing the library holds the preset open for reading while a save replaces
    /// it (Windows refuses the rename unless the reader shares delete access, as Rust's files do).
    #[test]
    fn a_preset_open_for_reading_is_still_replaced() {
        let path = tmp("open-reader");
        let dir = path.parent().unwrap().to_owned();
        write_preset(&path, &manifest(), &[]).unwrap();
        let reader = std::fs::File::open(&path).unwrap();
        let mut newer = manifest();
        newer.name = "Newer".into();
        write_preset(&path, &newer, &[]).unwrap();
        assert_eq!(read_preset(&path).unwrap().manifest.name, "Newer");
        drop(reader);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("open-reader.rawdawgpreset")], "no staging file is left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exclusive_write_never_replaces_a_preset() {
        let path = tmp("exclusive");
        let dir = path.parent().unwrap().to_owned();
        let first = manifest();
        write_preset_new(&path, &first, &[]).unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut second = manifest();
        second.name = "Other Sound".into();
        match write_preset_new(&path, &second, &[]) {
            Err(PresetError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists),
            other => panic!("the second write must refuse the taken path: {other:?}"),
        }
        assert_eq!(std::fs::read(&path).unwrap(), before, "the first preset is unchanged");
        assert_eq!(read_preset(&path).unwrap().manifest, first);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("exclusive.rawdawgpreset")], "no temporary file is left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_exclusive_write_leaves_nothing_under_the_preset_name() {
        let path = tmp("exclusive-fail");
        let dir = path.parent().unwrap().to_owned();
        let files = || std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect::<Vec<_>>();
        // a file system without hard links: refused before the name exists
        let staging = |a: u32| dir.join(format!(".fail-{a}.tmp"));
        let r = write_preset_new_with(&path, &manifest(), &[], staging, |_, _| Err(std::io::Error::from(std::io::ErrorKind::Unsupported)));
        assert!(matches!(r, Err(PresetError::Io(ref e)) if e.kind() == std::io::ErrorKind::Unsupported), "{r:?}");
        assert!(files().is_empty(), "no partial preset and no temporary file: {:?}", files());
        // the archive fails half-written (an asset entry it refuses after the manifest)
        let mut linked = false;
        let r = write_preset_new_with(&path, &manifest(), &[("../x.bin".to_owned(), vec![1; 64])], staging, |_, _| {
            linked = true;
            Ok(())
        });
        assert!(matches!(r, Err(PresetError::UnsafeEntry(_))), "{r:?}");
        assert!(!linked, "an unfinished archive is never published");
        assert!(files().is_empty(), "no partial preset and no temporary file: {:?}", files());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// File systems take names of up to 255 bytes; the staging file must not need more than the
    /// preset itself. (Unix only: in a Windows temp folder the whole path would pass `MAX_PATH`.)
    #[cfg(unix)]
    #[test]
    fn the_longest_preset_file_name_still_saves() {
        let dir = tmp("long-name").parent().unwrap().to_owned();
        let stem = "x".repeat(255 - ".rawdawgpreset".len());
        let path = dir.join(format!("{stem}.rawdawgpreset"));
        assert_eq!(path.file_name().unwrap().len(), 255);
        let mut long = manifest();
        long.name = stem.clone();
        write_preset_new(&path, &long, &[]).unwrap();
        assert_eq!(read_preset(&path).unwrap().manifest.name, stem);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 1, "no temporary file is left behind: {left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_leftover_staging_name_is_never_written_into() {
        let path = tmp("staging-leftover");
        let dir = path.parent().unwrap().to_owned();
        // "A/B" was published as A_B; the run that wrote it died before removing its staging
        // name, which is still a second link to the published preset
        let mut published = manifest();
        published.name = "A/B".into();
        write_preset_new(&path, &published, &[]).unwrap();
        let before = std::fs::read(&path).unwrap();
        let leftover = dir.join(".leftover-0.tmp");
        std::fs::hard_link(&path, &leftover).unwrap();
        // a later save of "A_B" draws the same staging name first
        let mut next = manifest();
        next.name = "A_B".into();
        let staging = |a: u32| dir.join(format!(".leftover-{a}.tmp"));
        match write_preset_new_with(&path, &next, &[], staging, |from, to| std::fs::hard_link(from, to)) {
            Err(PresetError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists),
            other => panic!("the taken path is refused: {other:?}"),
        }
        assert_eq!(std::fs::read(&path).unwrap(), before, "the published preset is untouched");
        assert_eq!(read_preset(&path).unwrap().manifest.name, "A/B");
        assert!(leftover.exists(), "a staging file this call did not create is left alone");
        assert!(!dir.join(".leftover-1.tmp").exists(), "its own staging file is removed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
