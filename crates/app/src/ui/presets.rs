//! Preset browser (SYN-08): factory presets by character, user presets in the
//! per-user data dir, audition on click (live preview), save / rename /
//! favorite, import/export as `.rawdawgpreset`.

use super::{App, EditorView};
use crate::theme;
use rawdawg_dsp::processor::Processor;
use rawdawg_project::{Command, PresetRef};
use rawdawg_synthesizer::Patch;
use rawdawg_synthesizer::presets::{Character, factory_presets};
use rawdawg_types::{InstanceId, PresetId};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

pub(crate) struct UserPreset {
    pub path: PathBuf,
    pub name: String,
    /// The file name, shown as a badge beside the name when another user preset has the same
    /// name (saved before names had to be unique, or copied into the folder). Kept apart from
    /// the name, so no preset name can look like a name with its badge.
    pub file_badge: Option<String>,
    pub character: String,
    pub patch: Patch,
    /// The manifest's preset id: what a link to this preset names (ADR 0016).
    pub preset_id: PresetId,
    /// The preset's revision when it was read, from the same read as `patch`.
    pub revision: String,
}

impl UserPreset {
    /// The link a Load of this preset records, with the revision its listed sound is.
    pub(crate) fn linked(&self) -> Linked {
        Linked { link: PresetRef { preset_id: self.preset_id, name: self.name.clone(), file: file_name(&self.path) }, revision: self.revision.clone() }
    }
}

/// A 👤 preset as listed: the link a Load records, and the revision of the listed sound.
#[derive(Clone, Debug)]
pub(crate) struct Linked {
    pub link: PresetRef,
    pub revision: String,
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
}

/// A preset a save wrote.
#[derive(Debug, PartialEq)]
pub(crate) struct SavedPreset {
    pub path: PathBuf,
    pub preset_id: PresetId,
    pub name: String,
    /// The revision written (`manifest_revision` of its manifest).
    pub revision: String,
}

/// What a save on the library thread came to.
#[derive(Debug, PartialEq)]
pub(crate) enum SaveOutcome {
    Saved(SavedPreset),
    /// Save as: a factory preset or a preset in the folder already has the name; nothing was
    /// written.
    Taken,
    /// Save into: the preset is not the revision this window loaded or last saved (it changed
    /// elsewhere): `revision` is what it is now. Nothing was written.
    Changed {
        revision: String,
    },
    /// Save into: no preset in the folder carries the link's id. Nothing was written.
    Gone,
    /// Save into: several files carry the link's id and none has its file name (copies); their
    /// file names. Nothing was written.
    Ambiguous(Vec<String>),
    /// Cancelled (closing the app) before anything was written.
    Cancelled,
    Failed(String),
}

/// What a running save does, and for which instrument.
#[derive(Clone, Debug)]
pub(crate) enum SaveKind {
    /// Save as preset: a new preset, linked to `instance` once written (owner decision 4), if the
    /// instrument still has the link it had when the save started (`linked_before`): a preset
    /// loaded while the save waited is not replaced by it.
    New { instance: InstanceId, linked_before: Option<PresetRef> },
    /// Save preset: the sound into the preset `link` names.
    Into { instance: InstanceId, link: PresetRef },
}

/// The row under the preset header that a Save preset opens.
#[derive(Clone, Debug)]
pub(crate) enum ConfirmRow {
    /// "Replace the sound saved in 👤 … with this one?", with why the last try failed, if it did.
    Replace { instance: InstanceId, link: PresetRef, error: Option<String> },
    /// The preset changed elsewhere since it was loaded (`found`: its revision now).
    Changed { instance: InstanceId, link: PresetRef, found: String },
    /// The preset cannot be saved into (it is gone, or copies cannot be told apart): why.
    Missing { instance: InstanceId, why: String },
}

impl ConfirmRow {
    fn instance(&self) -> InstanceId {
        match self {
            ConfirmRow::Replace { instance, .. } | ConfirmRow::Changed { instance, .. } | ConfirmRow::Missing { instance, .. } => *instance,
        }
    }
}

/// Where a save stands, shared by the app and the save thread: it may be cancelled only while
/// it is waiting, and once it starts writing it is never cancelled (the app waits for it).
#[derive(Clone, Default)]
pub(crate) struct SaveTicket(Arc<AtomicU8>);

const WAITING: u8 = 0;
const WRITING: u8 = 1;
const CANCELLED: u8 = 2;

impl SaveTicket {
    /// Cancel a save that has not started writing; false when it has (it then completes).
    pub(crate) fn cancel(&self) -> bool {
        self.0.compare_exchange(WAITING, CANCELLED, Ordering::AcqRel, Ordering::Acquire).is_ok() || self.0.load(Ordering::Acquire) == CANCELLED
    }

    /// The save thread, right before writing: false when the save was cancelled.
    fn start_writing(&self) -> bool {
        self.0.compare_exchange(WAITING, WRITING, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    #[cfg(test)]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == CANCELLED
    }
}

/// A library read: the presets that can be offered, and why some files could not be read.
pub(crate) type Library = (Vec<UserPreset>, Option<String>);

/// Reads the user preset library on the library thread.
#[derive(Clone)]
pub(crate) struct LibraryReader(pub Arc<dyn Fn(&Path) -> Library + Send + Sync>);

impl Default for LibraryReader {
    fn default() -> Self {
        Self(Arc::new(read_library))
    }
}

/// A save running on its own thread.
pub(crate) struct PendingSave {
    pub name: String,
    pub rx: Receiver<SaveOutcome>,
    pub ticket: SaveTicket,
    pub kind: SaveKind,
}

#[derive(Default)]
pub(crate) struct PresetBrowserState {
    pub search: String,
    pub character: Option<Character>,
    pub favorites_only: bool,
    /// Folder of the user's presets (`None`: this system has no per-user data folder).
    pub dir: Option<PathBuf>,
    pub user: Vec<UserPreset>,
    pub scanned: bool,
    pub save_name: String,
    pub save_character: usize,
    pub show_save: bool,
    /// Why the last Save was refused; shown under the name until the name changes.
    pub save_error: Option<String>,
    pub import_path: String,
    pub export_path: String,
    pub preview_backup: Option<(InstanceId, Vec<u8>)>,
    /// The library read in progress (off the UI thread); the list shown is the previous one.
    /// One at a time: every archive is read whole, so reads are not stacked up.
    pub scan_rx: Option<Receiver<Library>>,
    /// The library was asked to be read again while a read ran (Rescan, a published save): one
    /// more read follows it, so what changed meanwhile is listed.
    pub rescan_after: bool,
    /// What reads the library on its thread (`read_library`; tests hold a read in flight).
    pub reader: LibraryReader,
    /// Why the last library read is incomplete (shown under the list).
    pub library_error: Option<String>,
    /// The save in progress (off the UI thread). The app polls it every frame, whichever
    /// editor is shown; the save row is held and closing the app waits until it answers.
    pub save: Option<PendingSave>,
    /// The window was asked to close while a save ran: it closes when the save is written.
    pub close_after_save: bool,
    /// A library read has completed (until then a link cannot be told to be gone).
    pub listed: bool,
    /// For each instrument and the preset it links to: the preset's revision this window last
    /// loaded into, or saved from, that instrument (ADR 0016). A save into the preset expects to
    /// find it there; a link this window has not loaded takes the revision first listed.
    pub known: HashMap<(InstanceId, PresetId), String>,
    /// The 👤 preset being previewed, and on which instrument: the preview bar's Load links it
    /// there.
    pub previewing: Option<(InstanceId, Linked)>,
    /// The Save preset row (the question before replacing, or an answer that needs one).
    pub confirm: Option<ConfirmRow>,
    /// A Save as preset's link, waiting for a frame in which the project takes edits (no slider
    /// gesture, no Save As holding it): the instrument, the link it had when the save started (it
    /// is linked only if it still has that one), and the new link.
    pub link_after_save: Option<(InstanceId, Option<PresetRef>, PresetRef)>,
}

/// Shown when a save would give a second preset the same name.
pub(crate) const DUPLICATE_NAME: &str = "A preset with this name already exists.";

pub(crate) fn user_preset_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", rawdawg_types::PACKAGE_NAME).map(|d| d.data_dir().join("presets"))
}

/// The preset name field of the save row.
pub(crate) fn save_name_id() -> egui::Id {
    egui::Id::unique("preset-save-name")
}

/// The form in which preset names are compared: letter case and extra spaces do not make two
/// names different (they would look alike in the browser, and on Windows their files collide).
/// Case is removed by full Unicode case folding, not lowercasing: lowercase keeps "ς" apart from
/// "σ" (the lowercase of "Σ") and "ß" apart from "ss", though both pairs differ only in case.
pub(crate) fn name_key(name: &str) -> String {
    unicase::UniCase::new(name.split_whitespace().collect::<Vec<_>>().join(" ")).to_folded_case()
}

/// Write a preset file at a path the user chose (Export, rack and effect presets), never into the
/// user preset library `library`: only Save as preset writes there (under the folder's lock,
/// after the name check, never over another file), and these writers could add a second preset
/// of a taken name or replace one. The check is made where the file will really be written
/// (`write_preset_outside`), also when the library or a folder on the way is still to be created.
pub(crate) fn write_preset_file(library: Option<&Path>, path: &Path, manifest: &rawdawg_project::preset::PresetManifest) -> Result<(), rawdawg_project::preset::PresetError> {
    match library {
        Some(library) => rawdawg_project::preset::write_preset_outside(path, manifest, &[], library),
        None => rawdawg_project::preset::write_preset(path, manifest, &[]),
    }
}

/// The `.rawdawgpreset` files in `dir`, sorted; an error when the folder cannot be listed.
fn preset_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
    let mut files = Vec::new();
    for entry in rd {
        let path = entry.map_err(|e| format!("cannot list {}: {e}", dir.display()))?.path();
        if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e == "rawdawgpreset") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Read the user preset library for the browser (runs on the library thread). Each archive is
/// read and validated whole, as Import reads it (entries, sizes, every embedded asset against its
/// manifest hash), so the browser holds only the patches that passed: preview and Load play
/// exactly what was validated. What cannot be read is left out and reported. (The save's name
/// check reads manifests only: a preset whose archive is broken still holds its name.)
pub(crate) fn read_library(dir: &Path) -> Library {
    let files = match preset_files(dir) {
        Ok(f) => f,
        // a folder not created yet holds no presets
        Err(_) if !dir.exists() => return (Vec::new(), None),
        Err(e) => return (Vec::new(), Some(e)),
    };
    let mut unreadable = Vec::new();
    let mut user = Vec::new();
    for path in files {
        match rawdawg_project::preset::read_preset(&path).map(|p| (p.manifest, p.revision)) {
            Ok((m, revision)) if m.type_id == rawdawg_synthesizer::TYPE_ID => match Patch::from_json(&serde_json::to_vec(&m.state).unwrap_or_default()) {
                Ok(patch) => {
                    user.push(UserPreset { path, name: m.name, file_badge: None, character: m.tags.first().cloned().unwrap_or_default(), patch, preset_id: m.preset_id, revision })
                }
                // a sound that cannot be decoded is reported like a damaged archive (Import
                // refuses it too); its readable name stays taken for saving
                Err(e) => {
                    log::warn!("skipping preset {}: its sound cannot be read: {e}", path.display());
                    unreadable.push(path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default());
                }
            },
            Ok(_) => {}
            Err(e) => {
                log::warn!("skipping preset {}: {e}", path.display());
                unreadable.push(path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default());
            }
        }
    }
    // presets that share a name are told apart by their file names (the files always differ)
    let mut uses: HashMap<String, usize> = HashMap::new();
    for p in &user {
        *uses.entry(name_key(&p.name)).or_default() += 1;
    }
    for p in &mut user {
        if uses[&name_key(&p.name)] > 1 {
            p.file_badge = p.path.file_name().map(|f| f.to_string_lossy().into_owned());
        }
    }
    let error = (!unreadable.is_empty()).then(|| format!("Could not read {}", unreadable.join(", ")));
    (user, error)
}

/// Whether a synth preset in `dir` has the name `key` (`name_key`). Unlike the browser's list,
/// this is the guard of a save: a folder or a preset file that cannot be read is an error,
/// since its name could be the one being saved.
/// A readable preset with the name settles it (`Ok(true)`) even when other files cannot be
/// read; without one, the first read error is returned.
fn name_in_folder(dir: &Path, key: &str) -> Result<bool, String> {
    let mut unreadable = None;
    for path in preset_files(dir)? {
        match rawdawg_project::preset::read_preset_manifest(&path) {
            Ok(m) if m.type_id == rawdawg_synthesizer::TYPE_ID && name_key(&m.name) == key => return Ok(true),
            Ok(_) => {}
            Err(e) => {
                unreadable.get_or_insert_with(|| format!("cannot read {}: {e}", path.display()));
            }
        }
    }
    unreadable.map_or(Ok(false), Err)
}

/// Reread the library on a thread of its own; `poll_library` takes the result.
fn scan_user_presets(st: &mut PresetBrowserState) {
    st.scanned = true;
    let Some(dir) = st.dir.clone() else {
        st.user.clear();
        return;
    };
    // one read at a time: asked again while one runs, one more read follows it (`poll_library`)
    if st.scan_rx.is_some() {
        st.rescan_after = true;
        return;
    }
    let (tx, rx) = channel::<Library>();
    let reader = st.reader.clone();
    match std::thread::Builder::new().name("preset-library".into()).spawn(move || {
        let _ = tx.send((reader.0)(&dir));
    }) {
        Ok(_) => st.scan_rx = Some(rx),
        Err(e) => {
            log::warn!("could not start the preset library reader: {e}");
            // no read is coming: say so, rather than "Reading your presets…" for ever
            st.library_error = Some(format!("Could not read your presets ({e})"));
            st.listed = true;
        }
    }
}

/// Save `patch` as a user preset named `name` in `dir`, unless a factory preset or a synth
/// preset in `dir` already has that name. The check and the publication happen under the
/// folder's lock, so two saves (also from two rawDAWg windows) cannot both claim one name, and
/// the file is published without replacing any other. Different names that make the same file
/// name ("A/B", "A_B") get numbered files. A folder or preset that cannot be read refuses the
/// save (the name cannot be shown to be free). A `ticket` cancelled before the writing starts
/// writes nothing. `checked` runs between the check and the publication (tests interleave a
/// second save there).
pub(crate) fn save_unique(dir: &Path, patch: &Patch, name: &str, character: &str, ticket: &SaveTicket, checked: impl FnOnce()) -> SaveOutcome {
    let key = name_key(name);
    if factory_presets().iter().any(|p| name_key(p.name) == key) {
        return SaveOutcome::Taken;
    }
    let _lock = match rawdawg_project::preset::lock_preset_dir(dir) {
        Ok(l) => l,
        Err(e) => return SaveOutcome::Failed(e.to_string()),
    };
    match name_in_folder(dir, &key) {
        Ok(true) => return SaveOutcome::Taken,
        Ok(false) => {}
        Err(e) => return SaveOutcome::Failed(format!("could not check that the name is free: {e}")),
    }
    checked();
    if !ticket.start_writing() {
        return SaveOutcome::Cancelled;
    }
    let mut p = patch.clone();
    p.name = name.to_owned();
    let manifest = rawdawg_project::preset::PresetManifest::new_synth(name, &p, &[character.to_owned()]);
    let revision = match rawdawg_project::preset::manifest_revision(&manifest) {
        Ok(r) => r,
        Err(e) => return SaveOutcome::Failed(e.to_string()),
    };
    let safe: String = name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' { c } else { '_' }).collect();
    let stem = safe.trim();
    for n in 1..=1000 {
        let path = if n == 1 { dir.join(format!("{stem}.rawdawgpreset")) } else { dir.join(format!("{stem} {n}.rawdawgpreset")) };
        match rawdawg_project::preset::write_preset_new(&path, &manifest, &[]) {
            Ok(()) => return SaveOutcome::Saved(SavedPreset { path, preset_id: manifest.preset_id, name: name.to_owned(), revision }),
            Err(rawdawg_project::preset::PresetError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return SaveOutcome::Failed(e.to_string()),
        }
    }
    SaveOutcome::Failed(format!("too many presets named like “{name}” in {}", dir.display()))
}

/// Why a link names no single preset.
#[derive(Debug, PartialEq)]
pub(crate) enum Unresolved {
    /// No readable synth preset carries the link's id.
    Gone,
    /// Several do and none has the link's file name: their file names.
    Ambiguous(Vec<String>),
}

/// The preset a link names among `candidates`, the readable synth presets carrying its id with
/// their file names (ADR 0016): the only one, wherever it now sits in the folder; among copies
/// that share the id, the one with the link's file name.
pub(crate) fn pick<T>(candidates: Vec<(String, T)>, link: &PresetRef) -> Result<T, Unresolved> {
    if candidates.len() > 1 {
        let mut files: Vec<String> = candidates.iter().map(|(f, _)| f.clone()).collect();
        return match candidates.into_iter().find(|(f, _)| *f == link.file) {
            Some((_, t)) => Ok(t),
            None => {
                files.sort();
                Err(Unresolved::Ambiguous(files))
            }
        };
    }
    candidates.into_iter().next().map(|(_, t)| t).ok_or(Unresolved::Gone)
}

/// The listed preset a link names (the browser's view; a save looks again under the lock).
pub(crate) fn resolve<'a>(list: &'a [UserPreset], link: &PresetRef) -> Result<&'a UserPreset, Unresolved> {
    pick(list.iter().filter(|p| p.preset_id == link.preset_id).map(|p| (file_name(&p.path), p)).collect(), link)
}

/// Save `patch` into the user preset `link` names (Save preset, ADR 0016), under the folder's
/// lock: the preset is found by its id ([`pick`]) and must still be the revision `expected` (the
/// one this window last loaded or saved, or that the user chose to replace); otherwise nothing is
/// written. Only the sound changes: the preset keeps its file, id, name, character, author,
/// description and embedded assets, and no file is ever created. The archive is staged and
/// renamed over the preset (`write_preset`), so the file is always whole. A `ticket` cancelled
/// before the writing starts writes nothing; `checked` runs right before it (tests interleave a
/// second save there).
pub(crate) fn save_into(dir: &Path, link: &PresetRef, expected: &str, patch: &Patch, ticket: &SaveTicket, checked: impl FnOnce()) -> SaveOutcome {
    use rawdawg_project::preset::{manifest_revision, read_preset, read_preset_manifest, write_preset};
    let _lock = match rawdawg_project::preset::lock_preset_dir(dir) {
        Ok(l) => l,
        Err(e) => return SaveOutcome::Failed(e.to_string()),
    };
    let files = match preset_files(dir) {
        Ok(f) => f,
        Err(e) => return SaveOutcome::Failed(e),
    };
    let mut candidates = Vec::new();
    let mut unreadable = None;
    for path in files {
        match read_preset_manifest(&path) {
            Ok(m) if m.type_id == rawdawg_synthesizer::TYPE_ID && m.preset_id == link.preset_id => candidates.push((file_name(&path), path)),
            Ok(_) => {}
            Err(e) => {
                unreadable.get_or_insert_with(|| format!("cannot read {}: {e}", path.display()));
            }
        }
    }
    let path = match pick(candidates, link) {
        Ok(p) => p,
        // a file that cannot be read could be the preset: that it is gone cannot be told
        Err(Unresolved::Gone) => return unreadable.map_or(SaveOutcome::Gone, |e| SaveOutcome::Failed(format!("could not find the preset: {e}"))),
        Err(Unresolved::Ambiguous(files)) => return SaveOutcome::Ambiguous(files),
    };
    // the whole archive (its assets are carried over), and its revision, from one read
    let old = match read_preset(&path) {
        Ok(f) => f,
        Err(e) => return SaveOutcome::Failed(format!("cannot read {}: {e}", path.display())),
    };
    if old.manifest.type_id != rawdawg_synthesizer::TYPE_ID || old.manifest.preset_id != link.preset_id {
        return SaveOutcome::Gone;
    }
    if old.revision != expected {
        return SaveOutcome::Changed { revision: old.revision };
    }
    checked();
    if !ticket.start_writing() {
        return SaveOutcome::Cancelled;
    }
    let mut sound = patch.clone();
    sound.name = old.manifest.name.clone();
    let manifest = old.manifest.with_synth_state(&sound);
    let revision = match manifest_revision(&manifest) {
        Ok(r) => r,
        Err(e) => return SaveOutcome::Failed(e.to_string()),
    };
    match write_preset(&path, &manifest, &old.assets) {
        Ok(()) => SaveOutcome::Saved(SavedPreset { path, preset_id: manifest.preset_id, name: manifest.name, revision }),
        Err(e) => SaveOutcome::Failed(e.to_string()),
    }
}

/// Whether two patches are the same sound: every field but the name (the preset's label). An
/// exhaustive destructuring, so a field added to `Patch` must be compared here before it builds.
pub(crate) fn same_sound(a: &Patch, b: &Patch) -> bool {
    let Patch {
        version,
        name: _,
        layers,
        amp_env,
        filter,
        filter_env,
        voice_mode,
        portamento_s,
        max_voices,
        tuning,
        master_db,
        velocity_sensitivity,
        cc74_brightness,
        lfos,
        mod_routes,
        mutation,
        graph,
    } = a;
    *version == b.version
        && *amp_env == b.amp_env
        && *filter == b.filter
        && *filter_env == b.filter_env
        && *voice_mode == b.voice_mode
        && *portamento_s == b.portamento_s
        && *max_voices == b.max_voices
        && *tuning == b.tuning
        && *master_db == b.master_db
        && *velocity_sensitivity == b.velocity_sensitivity
        && *cc74_brightness == b.cc74_brightness
        && *lfos == b.lfos
        && *mod_routes == b.mod_routes
        && *mutation == b.mutation
        && *graph == b.graph
        && *layers == b.layers
}

/// Every frame, whichever editor is shown: take a new list the library thread finished.
pub(crate) fn poll_library(app: &mut App, ctx: &egui::Context) {
    let st = &mut app.synth_panel.presets;
    if let Some(rx) = &st.scan_rx {
        match rx.try_recv() {
            Ok((list, error)) => {
                st.user = list;
                st.library_error = error;
                st.scan_rx = None;
                st.listed = true;
            }
            Err(TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(30)),
            Err(TryRecvError::Disconnected) => {
                st.scan_rx = None;
                st.library_error = Some("Could not read your presets (the reader stopped)".into());
                st.listed = true;
            }
        }
        if st.scan_rx.is_none() && std::mem::take(&mut st.rescan_after) {
            scan_user_presets(st);
        }
    }
}

/// Every frame, at its end (after the close guard): take the answer to a running save. Only
/// now, once this frame's input is handled: a **Don't close** click or an Escape in the frame
/// the save finishes has taken the close back before the answer decides whether to close.
pub(crate) fn take_save_answer(app: &mut App, ctx: &egui::Context) {
    link_saved_preset(app);
    let st = &mut app.synth_panel.presets;
    let (outcome, kind) = match &st.save {
        None => return,
        Some(pending) => match pending.rx.try_recv() {
            Ok(o) => (o, pending.kind.clone()),
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(30));
                return;
            }
            Err(TryRecvError::Disconnected) => (SaveOutcome::Failed("the save stopped unexpectedly".into()), pending.kind.clone()),
        },
    };
    st.save = None;
    let close = std::mem::take(&mut st.close_after_save);
    // the next frame shows the answer (the row, the error, the list)
    ctx.request_repaint();
    let not_closed = |why: &str| if close { format!("Not closed: the preset was not saved ({why})") } else { format!("Not saved: {why}") };
    match (outcome, kind) {
        (SaveOutcome::Saved(saved), kind) => {
            match kind {
                SaveKind::New { instance, linked_before } => {
                    app.status_line = format!("Saved preset to {}", saved.path.display());
                    st.show_save = false;
                    st.save_error = None;
                    st.known.insert((instance, saved.preset_id), saved.revision);
                    // the instrument now saves into the new preset (owner decision 4), unless the
                    // window closes for this save (accepted limitation 8)
                    if !close {
                        st.link_after_save = Some((instance, linked_before, PresetRef { preset_id: saved.preset_id, name: saved.name, file: file_name(&saved.path) }));
                    }
                }
                SaveKind::Into { instance, link } => {
                    app.status_line = format!("Saved your changes into 👤 {}", link.name);
                    st.confirm = None;
                    st.known.insert((instance, saved.preset_id), saved.revision);
                }
            }
            scan_user_presets(st);
            // with the unsaved-project question open, or the Save As it opened for the close,
            // that decides the close
            if close && !app.files.close_prompt && !app.files.close_after_save {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        (SaveOutcome::Taken, _) => {
            st.save_error = Some(DUPLICATE_NAME.to_owned());
            app.status_line = if close { format!("Not closed: the preset was not saved. {DUPLICATE_NAME}") } else { DUPLICATE_NAME.to_owned() };
            // the click took the keyboard from the name: give it back for the new name
            ctx.memory_mut(|m| m.request_focus(save_name_id()));
        }
        (SaveOutcome::Changed { revision }, SaveKind::Into { instance, link }) => {
            app.status_line = not_closed(&format!("👤 {} was changed elsewhere since you loaded it", link.name));
            st.confirm = Some(ConfirmRow::Changed { instance, link, found: revision });
        }
        (SaveOutcome::Gone, SaveKind::Into { instance, link }) => {
            app.status_line = not_closed(&format!("👤 {} is no longer in your preset folder", link.name));
            st.confirm =
                Some(ConfirmRow::Missing { instance, why: format!("👤 {} is no longer in your preset folder, so nothing was saved. Rescan if you put it back.", link.name) });
        }
        (SaveOutcome::Ambiguous(files), SaveKind::Into { instance, link }) => {
            app.status_line = not_closed(&format!("several files are copies of 👤 {}", link.name));
            st.confirm = Some(ConfirmRow::Missing {
                instance,
                why: format!("Several files in your preset folder are copies of 👤 {} ({}), so nothing was saved. Remove the copies you don't want.", link.name, files.join(", ")),
            });
        }
        (SaveOutcome::Cancelled, _) => {}
        (SaveOutcome::Failed(e), SaveKind::Into { instance, link }) => {
            app.status_line = not_closed(&e);
            st.confirm = Some(ConfirmRow::Replace { instance, link, error: Some(format!("Not saved: {e}")) });
        }
        (SaveOutcome::Failed(e), SaveKind::New { .. }) => {
            st.save_error = Some(format!("Not saved: {e}"));
            app.status_line = if close { format!("Not closed: the preset was not saved ({e})") } else { format!("Could not save preset: {e}") };
        }
        // a Save as never answers these
        (SaveOutcome::Changed { .. } | SaveOutcome::Gone | SaveOutcome::Ambiguous(_), SaveKind::New { .. }) => {}
    }
}

/// Link the instrument a Save as preset was for to the preset it wrote, at the first frame the
/// project takes edits (a slider gesture or a Save As holding the project refuses them). The
/// sound is not touched: an edit made while the save waited reads as a change to the preset.
fn link_saved_preset(app: &mut App) {
    if app.history.gesture_active() || app.history.is_held() {
        return;
    }
    let Some((instance_id, linked_before, link)) = app.synth_panel.presets.link_after_save.take() else { return };
    // an instrument deleted meanwhile has nothing to link, and one that loaded another preset (or
    // undid a load) while the save waited keeps the link it has now
    match app.project.instance(instance_id) {
        Some(i) if i.preset == linked_before => {}
        _ => return,
    }
    // the sound does not change, so nothing is recompiled
    if let Err(e) = app.history.apply(&mut app.project, Command::SetInstancePreset { instance_id, preset: Some(link) }) {
        log::warn!("could not link the saved preset: {e}");
    }
}

/// While a close waits for a preset save: say so, and offer to close without it (only while
/// nothing is being written) or not to close.
pub(crate) fn close_wait_window(app: &mut App, ctx: &egui::Context) {
    let st = &mut app.synth_panel.presets;
    let Some(pending) = &st.save else { return };
    // the unsaved-project question (or the Save As it opened) is answered first
    if !st.close_after_save || app.files.close_prompt || app.files.close_after_save {
        return;
    }
    let name = pending.name.clone();
    let ticket = pending.ticket.clone();
    let (mut close_now, mut stay) = (false, false);
    egui::Window::new("Saving preset").id(close_wait_id()).collapsible(false).resizable(false).pivot(egui::Align2::CENTER_CENTER).default_pos(ctx.content_rect().center()).show(
        ctx,
        |ui| {
            ui.label(format!("rawDAWg closes as soon as the preset “{name}” is saved."));
            ui.label(egui::RichText::new("It is waiting for another rawDAWg window that is saving presets.").small().color(theme::TEXT_SECONDARY));
            ui.horizontal(|ui| {
                close_now = ui.button("Close without saving the preset").clicked();
                stay = ui.button("Don't close").clicked();
            });
        },
    );
    if close_now {
        if ticket.cancel() {
            st.save = None;
            st.close_after_save = false;
            app.status_line = format!("Closed without saving the preset “{name}”");
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else {
            // already writing: it is done in a moment, and the window closes then
            app.status_line = format!("Finishing the preset “{name}”, then closing");
        }
    } else if stay {
        app.keep_open();
    }
}

/// The window shown while a close waits for a preset save.
pub(crate) fn close_wait_id() -> egui::Id {
    egui::Id::unique("preset-close-wait")
}

/// Play `patch` on `instance` without keeping it (Load keeps it); `from` is the 👤 preset it is,
/// if it is one.
pub(crate) fn preview(app: &mut App, instance: InstanceId, patch: &Patch, from: Option<Linked>) {
    // a different sound now plays: an Evolve card's level match no longer applies
    app.synth_panel.evolve.preview_trim_db = None;
    if app.synth_panel.presets.preview_backup.is_none() {
        app.synth_panel.presets.preview_backup = Some((instance, app.synth_mirrors[&instance].save_state()));
    }
    let value = serde_json::to_value(patch).unwrap_or(serde_json::Value::Null);
    if let Some(m) = app.synth_mirrors.get_mut(&instance) {
        let _ = m.set_patch(patch.clone());
    }
    if let Some(ch) = app.project.channels.iter_mut().find(|c| c.instrument.id == instance) {
        ch.instrument.state = value;
    }
    app.recompile();
    // the preview bar's Load links a 👤 preset (a factory one clears the link)
    app.synth_panel.presets.previewing = from.map(|f| (instance, f));
    app.status_line = format!("Previewing “{}” — play to hear it; Load keeps it (undoable)", patch.name);
}

/// Load `patch` onto `instance` as one undo step, with the 👤 preset it came from (`from`;
/// `None`: a factory preset or an imported file, which clears the instrument's link).
fn load(app: &mut App, instance: InstanceId, patch: &Patch, from: Option<Linked>) {
    if let Some((_, before)) = app.synth_panel.presets.preview_backup.take()
        && let Ok(p) = Patch::from_json(&before)
        && let Some(ch) = app.project.channels.iter_mut().find(|c| c.instrument.id == instance)
    {
        ch.instrument.state = serde_json::to_value(&p).unwrap_or(serde_json::Value::Null);
    }
    app.synth_panel.presets.previewing = None;
    let link = from.as_ref().map(|f| f.link.clone());
    if super::synth_panel::commit_preset(app, instance, patch.clone(), link) {
        // what this window loaded: a save into the preset expects to find it
        if let Some(f) = from {
            app.synth_panel.presets.known.insert((instance, f.link.preset_id), f.revision);
        }
        app.status_line = format!("Loaded “{}”", patch.name);
    }
}

fn cancel_preview(app: &mut App) {
    app.synth_panel.presets.previewing = None;
    if let Some((instance, before)) = app.synth_panel.presets.preview_backup.take()
        && let Ok(p) = Patch::from_json(&before)
    {
        if let Some(m) = app.synth_mirrors.get_mut(&instance) {
            let _ = m.set_patch(p.clone());
        }
        if let Some(ch) = app.project.channels.iter_mut().find(|c| c.instrument.id == instance) {
            ch.instrument.state = serde_json::to_value(&p).unwrap_or(serde_json::Value::Null);
        }
        app.recompile();
    }
}

/// The save row's Save button: save the current sound under the typed name on the library
/// thread; the row is held until it answers (`take_save_answer`).
fn save_user_preset(app: &mut App, instance: InstanceId) {
    let st = &mut app.synth_panel.presets;
    let name = st.save_name.trim().to_owned();
    let Some(dir) = st.dir.clone() else {
        app.status_line = "Could not save preset: this system has no user data folder".to_owned();
        return;
    };
    let patch = app.synth_mirrors[&instance].patch().clone();
    let character = Character::ALL[st.save_character].key().to_owned();
    let (tx, rx) = channel();
    let ticket = SaveTicket::default();
    let spawned = std::thread::Builder::new().name("preset-save".into()).spawn({
        let (name, ticket) = (name.clone(), ticket.clone());
        move || {
            let _ = tx.send(save_unique(&dir, &patch, &name, &character, &ticket, || {}));
        }
    });
    match spawned {
        Ok(_) => {
            let linked_before = app.project.instance(instance).and_then(|i| i.preset.clone());
            st.save = Some(PendingSave { name: name.clone(), rx, ticket, kind: SaveKind::New { instance, linked_before } });
            app.status_line = format!("Saving preset “{name}”…");
        }
        Err(e) => app.status_line = format!("Could not save preset: {e}"),
    }
}

/// The Save preset row's Replace (or Replace it anyway, with `expected` the revision found): save
/// the current sound into the linked preset on the library thread; the row is held until it
/// answers (`take_save_answer`).
fn start_save_into(app: &mut App, instance: InstanceId, link: PresetRef, expected: String) {
    let st = &mut app.synth_panel.presets;
    let Some(dir) = st.dir.clone() else {
        app.status_line = "Could not save preset: this system has no user data folder".to_owned();
        return;
    };
    let patch = app.synth_mirrors[&instance].patch().clone();
    let (tx, rx) = channel();
    let ticket = SaveTicket::default();
    let spawned = std::thread::Builder::new().name("preset-save".into()).spawn({
        let (link, ticket) = (link.clone(), ticket.clone());
        move || {
            let _ = tx.send(save_into(&dir, &link, &expected, &patch, &ticket, || {}));
        }
    });
    match spawned {
        Ok(_) => {
            app.status_line = format!("Saving your changes into 👤 {}…", link.name);
            st.save = Some(PendingSave { name: link.name.clone(), rx, ticket, kind: SaveKind::Into { instance, link } });
        }
        Err(e) => app.status_line = format!("Could not save preset: {e}"),
    }
}

/// Whether Save preset can save `instance`'s sound into its linked preset now: the link and the
/// revision it expects, or why not (shown on the disabled button).
pub(crate) fn save_into_target(app: &mut App, instance: InstanceId) -> Result<(PresetRef, String), String> {
    let Some(link) = app.project.instance(instance).and_then(|i| i.preset.clone()) else {
        return Err("Load one of your presets (👤) to save changes into it. Factory presets can't be changed: use Save as preset…".into());
    };
    let st = &mut app.synth_panel.presets;
    if st.dir.is_none() {
        return Err("This system has no user data folder for your presets".into());
    }
    if !st.listed {
        return Err("Reading your presets…".into());
    }
    let listed = match resolve(&st.user, &link) {
        Ok(p) => p,
        Err(Unresolved::Gone) => {
            return Err(format!("👤 {} is no longer in your preset folder, or its file can't be read. Use Save as preset…, or Rescan if you put it back.", link.name));
        }
        Err(Unresolved::Ambiguous(files)) => {
            return Err(format!(
                "Several files in your preset folder are copies of 👤 {} ({}): remove the copies you don't want, or use Save as preset…",
                link.name,
                files.join(", ")
            ));
        }
    };
    // a link this window has not loaded or saved (a reopened project, a duplicated channel)
    // takes the preset as first listed to be what was loaded (accepted limitation 2)
    let expected = st.known.entry((instance, link.preset_id)).or_insert_with(|| listed.revision.clone()).clone();
    // any preview, on any instrument: the window keeps one preview backup, so a preview started
    // on another instrument may have put a sound on this one that is not its own
    if st.preview_backup.is_some() || app.synth_panel.evolve.preview_backup.is_some() {
        return Err("Load or cancel the preview first".into());
    }
    if st.save.is_some() {
        return Err("A preset is being saved".into());
    }
    if app.synth_mirrors.get(&instance).is_none_or(|m| same_sound(m.patch(), &listed.patch)) {
        return Err(format!("No changes since 👤 {} was loaded or saved", link.name));
    }
    Ok((link, expected))
}

/// The Save preset row under the header, for the instrument it was opened for: the question
/// before replacing, or an answer that needs one. Held while a save runs.
fn confirm_row(app: &mut App, ui: &mut egui::Ui, instance: InstanceId, saving: bool) {
    enum Act {
        Replace,
        ReplaceAnyway,
        SaveAsNew,
        Cancel,
    }
    let Some(row) = app.synth_panel.presets.confirm.clone().filter(|r| r.instance() == instance) else { return };
    // a question about a preset the instrument no longer links to (a load or an undo since) is
    // gone: its answer would go to another preset (a row held by a running save waits for it)
    let current = app.project.instance(instance).and_then(|i| i.preset.clone());
    if let ConfirmRow::Replace { link, .. } | ConfirmRow::Changed { link, .. } = &row
        && current.as_ref() != Some(link)
        && !saving
    {
        app.synth_panel.presets.confirm = None;
        return;
    }
    let mut act = None;
    ui.horizontal_wrapped(|ui| {
        if saving {
            ui.disable();
        }
        match &row {
            ConfirmRow::Replace { link, .. } => {
                ui.label(format!("Replace the sound saved in 👤 {} with this one? This can't be undone.", link.name));
                if ui.button("Replace").clicked() {
                    act = Some(Act::Replace);
                }
            }
            ConfirmRow::Changed { link, .. } => {
                ui.colored_label(
                    theme::WARNING,
                    format!("👤 {} was changed elsewhere since you loaded it (another rawDAWg window may have saved into it). Nothing was saved.", link.name),
                );
                if ui.button("Save as new preset…").on_hover_text("Keep both: save this sound under a new name").clicked() {
                    act = Some(Act::SaveAsNew);
                }
                if ui.button("Replace it anyway").on_hover_text("Replace the other version with this sound (can't be undone)").clicked() {
                    act = Some(Act::ReplaceAnyway);
                }
            }
            ConfirmRow::Missing { why, .. } => {
                ui.colored_label(theme::WARNING, why.as_str());
                if ui.button("Save as preset…").clicked() {
                    act = Some(Act::SaveAsNew);
                }
            }
        }
        if ui.button("Cancel").clicked() {
            act = Some(Act::Cancel);
        }
    });
    if let ConfirmRow::Replace { error: Some(e), .. } = &row {
        ui.colored_label(theme::ERROR, e.as_str());
    }
    match act {
        None => {}
        Some(Act::Cancel) => app.synth_panel.presets.confirm = None,
        Some(Act::SaveAsNew) => {
            let st = &mut app.synth_panel.presets;
            st.confirm = None;
            st.show_save = true;
            st.save_name = app.synth_mirrors[&instance].patch().name.clone();
            st.save_error = None;
            ui.ctx().memory_mut(|m| m.request_focus(save_name_id()));
        }
        // what Save preset checks is checked again: an undo or a preview since the question may
        // have changed the link or the sound
        // (the row was dropped above if the instrument no longer links to the preset it names)
        Some(Act::Replace) => match save_into_target(app, instance) {
            Ok((link, expected)) => start_save_into(app, instance, link, expected),
            Err(why) => {
                app.synth_panel.presets.confirm = None;
                app.status_line = format!("Not saved: {why}");
            }
        },
        Some(Act::ReplaceAnyway) => {
            let ConfirmRow::Changed { link, found, .. } = row else { return };
            let still_linked = app.project.instance(instance).and_then(|i| i.preset.as_ref()).is_some_and(|l| l.preset_id == link.preset_id);
            let previewing = app.synth_panel.presets.preview_backup.is_some() || app.synth_panel.evolve.preview_backup.is_some();
            if !still_linked || previewing {
                app.synth_panel.presets.confirm = None;
                app.status_line =
                    if previewing { "Not saved: load or cancel the preview first".into() } else { format!("Not saved: this sound is no longer linked to 👤 {}", link.name) };
                return;
            }
            // the user chose this version to be replaced: a further change is asked about again
            app.synth_panel.presets.known.insert((instance, link.preset_id), found.clone());
            start_save_into(app, instance, link, found);
        }
    }
}

pub(crate) fn show(app: &mut App, ui: &mut egui::Ui, instance: InstanceId) {
    if !app.synth_panel.presets.scanned {
        scan_user_presets(&mut app.synth_panel.presets);
    }
    let saving = app.synth_panel.presets.save.is_some();
    let target = save_into_target(app, instance);
    let link = app.project.instance(instance).and_then(|i| i.preset.clone());
    let mut ask_replace = None;
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Presets").strong());
        if let Some(link) = &link {
            let st = &app.synth_panel.presets;
            let resolved = if st.listed { Some(resolve(&st.user, link)) } else { None };
            let text = if let Some(Err(Unresolved::Ambiguous(_))) = resolved {
                format!("Current: 👤 {} (several copies)", link.name)
            } else if let Some(Err(Unresolved::Gone)) = resolved {
                format!("Current: 👤 {} (not found)", link.name)
            } else if target.is_ok() {
                format!("Current: 👤 {} • changed", link.name)
            } else {
                format!("Current: 👤 {}", link.name)
            };
            // never wider than this, so the row fits a 1024-point window
            ui.scope(|ui| {
                ui.set_max_width(180.0);
                ui.add(egui::Label::new(egui::RichText::new(text).small().color(theme::TEXT_SECONDARY)).truncate())
                    .on_hover_text(format!("This sound was loaded from your preset 👤 {}: Save preset saves changes into it", link.name));
            });
        }
        ui.add(egui::TextEdit::singleline(&mut app.synth_panel.presets.search).hint_text("search").desired_width(120.0));
        let st = &mut app.synth_panel.presets;
        egui::ComboBox::from_id_salt("preset-char").selected_text(st.character.map(|c| c.label()).unwrap_or("All")).show_ui(ui, |ui| {
            ui.selectable_value(&mut st.character, None, "All");
            for c in Character::ALL {
                ui.selectable_value(&mut st.character, Some(c), c.label());
            }
        });
        ui.checkbox(&mut st.favorites_only, "★ only");
        let r = ui.add_enabled(target.is_ok(), egui::Button::new("Save preset"));
        let r = match &target {
            Ok((link, _)) => r.on_hover_text(format!("Save your changes into 👤 {} (asks first: it can't be undone)", link.name)),
            Err(why) => r.on_disabled_hover_text(why.as_str()),
        };
        if r.clicked()
            && let Ok((link, _)) = &target
        {
            ask_replace = Some(link.clone());
        }
        if ui.add_enabled(!saving, egui::Button::new("Save as preset…")).clicked() {
            st.show_save = !st.show_save;
            st.save_name = app.synth_mirrors[&instance].patch().name.clone();
            st.save_error = None;
        }
        if ui.button("Rescan").clicked() {
            scan_user_presets(st);
        }
    });
    if let Some(link) = ask_replace {
        app.synth_panel.presets.confirm = Some(ConfirmRow::Replace { instance, link, error: None });
    }
    confirm_row(app, ui, instance, saving);
    if app.synth_panel.presets.show_save {
        let mut save = false;
        ui.horizontal(|ui| {
            // held while the save runs: the answer is about the name as it was sent
            if saving {
                ui.disable();
            }
            let st = &mut app.synth_panel.presets;
            ui.label("Name");
            if ui.add(egui::TextEdit::singleline(&mut st.save_name).id(save_name_id())).changed() {
                st.save_error = None;
            }
            egui::ComboBox::from_id_salt("preset-save-char").selected_text(Character::ALL[st.save_character].label()).show_ui(ui, |ui| {
                for (i, c) in Character::ALL.iter().enumerate() {
                    ui.selectable_value(&mut st.save_character, i, c.label());
                }
            });
            save = ui.add_enabled(!st.save_name.trim().is_empty(), egui::Button::new("Save")).clicked();
        });
        if save {
            save_user_preset(app, instance);
        }
        if let Some(e) = &app.synth_panel.presets.save_error {
            ui.colored_label(theme::ERROR, e);
        }
        ui.horizontal(|ui| {
            let st = &mut app.synth_panel.presets;
            ui.label("Export to");
            ui.add(egui::TextEdit::singleline(&mut st.export_path).hint_text("/path/My Sound.rawdawgpreset").desired_width(260.0));
            if ui.button("Export").clicked() && !st.export_path.trim().is_empty() {
                let path = PathBuf::from(st.export_path.trim());
                let library = st.dir.clone();
                let patch = app.synth_mirrors[&instance].patch().clone();
                let manifest = rawdawg_project::preset::PresetManifest::new_synth(&patch.name, &patch, &[]);
                app.status_line = match write_preset_file(library.as_deref(), &path, &manifest) {
                    Ok(()) => format!("Exported {}", path.display()),
                    Err(rawdawg_project::preset::PresetError::InLibrary) => "Not exported: that is the preset library folder. To add this sound there, use Save as preset…".into(),
                    Err(e) => format!("Not exported: {e}"),
                };
            }
            ui.label("Import");
            ui.add(egui::TextEdit::singleline(&mut st.import_path).hint_text("/path/Sound.rawdawgpreset").desired_width(260.0));
            if ui.button("Import").clicked() && !st.import_path.trim().is_empty() {
                let path = PathBuf::from(st.import_path.trim());
                match rawdawg_project::preset::read_preset(&path)
                    .map_err(|e| e.to_string())
                    .and_then(|p| Patch::from_json(&serde_json::to_vec(&p.manifest.state).unwrap_or_default()))
                {
                    Ok(patch) => {
                        // an imported file is not one of your presets: it clears the link
                        load(app, instance, &patch, None);
                    }
                    Err(e) => app.status_line = format!("Import failed: {e}"),
                }
            }
        });
    }
    let search = app.synth_panel.presets.search.to_lowercase();
    let character = app.synth_panel.presets.character;
    let favorites_only = app.synth_panel.presets.favorites_only;
    let fav_names: Vec<String> = app.synth_panel.evolve.favorites.iter().map(|p| p.name.clone()).collect();
    // a sound to preview or load, with the 👤 preset it is (`None`: a factory preset)
    let mut to_preview: Option<(Patch, Option<Linked>)> = None;
    let mut to_load: Option<(Patch, Option<Linked>)> = None;
    let mut to_fav: Option<Patch> = None;
    egui::ScrollArea::horizontal().id_salt("preset-list").max_height(96.0).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            for fp in factory_presets() {
                if character.is_some_and(|c| c != fp.character)
                    || (!search.is_empty() && !fp.name.to_lowercase().contains(&search) && !fp.description.to_lowercase().contains(&search))
                {
                    continue;
                }
                let fav = fav_names.iter().any(|n| n == fp.name);
                if favorites_only && !fav {
                    continue;
                }
                let label = format!("{}{}", if fav { "★ " } else { "" }, fp.name);
                let r = ui.button(label).on_hover_text(format!("{} — {}\nClick: preview · Double-click: load · Right-click: favorite", fp.character.label(), fp.description));
                if r.double_clicked() {
                    to_load = Some((fp.patch.clone(), None));
                } else if r.clicked() {
                    to_preview = Some((fp.patch.clone(), None));
                }
                if r.secondary_clicked() {
                    to_fav = Some(fp.patch.clone());
                }
            }
            for up in &app.synth_panel.presets.user {
                if !search.is_empty() && !up.name.to_lowercase().contains(&search) {
                    continue;
                }
                if character.is_some_and(|c| c.key() != up.character) {
                    continue;
                }
                let r = ui
                    .horizontal(|ui| {
                        let r = ui.button(format!("👤 {}", up.name)).on_hover_text(format!("User preset {}\nClick: preview · Double-click: load", up.path.display()));
                        if let Some(file) = &up.file_badge {
                            ui.label(egui::RichText::new(file).small().color(theme::TEXT_SECONDARY)).on_hover_text("Another preset has the same name: this is its file");
                        }
                        r
                    })
                    .inner;
                if r.double_clicked() {
                    to_load = Some((up.patch.clone(), Some(up.linked())));
                } else if r.clicked() {
                    to_preview = Some((up.patch.clone(), Some(up.linked())));
                }
            }
        });
    });
    if let Some(p) = to_fav {
        let favs = &mut app.synth_panel.evolve.favorites;
        if let Some(i) = favs.iter().position(|f| f.name == p.name) {
            favs.remove(i);
        } else {
            favs.push(p);
        }
    }
    if let Some((p, from)) = to_load {
        load(app, instance, &p, from);
    } else if let Some((p, from)) = to_preview {
        preview(app, instance, &p, from);
    }
    if let Some(e) = &app.synth_panel.presets.library_error {
        ui.label(egui::RichText::new(format!("{e} (Rescan to try again)")).small().color(theme::WARNING));
    }
    if app.synth_panel.presets.preview_backup.is_some() {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Previewing a preset").color(theme::WARNING));
            if ui.button("Load").clicked() {
                let patch = app.synth_mirrors[&instance].patch().clone();
                // a preview started on another instrument links nothing here
                let from = app.synth_panel.presets.previewing.clone().filter(|(i, _)| *i == instance).map(|(_, f)| f);
                load(app, instance, &patch, from);
            }
            if ui.button("Cancel").clicked() {
                cancel_preview(app);
            }
        });
    }
}

impl App {
    /// Import a `.rawdawgpreset` file (`rawdawg --open Sound.rawdawgpreset`, file association):
    /// synth patches load onto the selected synth channel (or the first one), effect presets
    /// become an insert on the selected mixer channel (or the master), rack presets add their
    /// whole chain there. Every change is one undoable step.
    pub(crate) fn import_preset_file(&mut self, path: &std::path::Path) {
        let file = match rawdawg_project::preset::read_preset(path) {
            Ok(f) => f,
            Err(e) => {
                self.status_line = format!("Could not open preset {}: {e}", path.display());
                return;
            }
        };
        let m = &file.manifest;
        let asset_note = if file.assets.is_empty() { String::new() } else { format!(" ({} embedded asset(s) not imported; relink them in the panel)", file.assets.len()) };
        let target_mixer = self.mixer.selected.unwrap_or(self.project.mixer.master_id);
        match m.kind.as_str() {
            "synth" => {
                let patch = match Patch::from_json(&serde_json::to_vec(&m.state).unwrap_or_default()) {
                    Ok(p) => p,
                    Err(e) => {
                        self.status_line = format!("Preset {} is not a valid synth patch: {e}", path.display());
                        return;
                    }
                };
                let synth = rawdawg_types::ids::native_types::SYNTH;
                let selected = self.selected_channel.and_then(|id| self.project.channels.iter().find(|c| c.id == id && c.instrument.type_id.as_str() == synth));
                let Some(instance) = selected.or_else(|| self.project.channels.iter().find(|c| c.instrument.type_id.as_str() == synth)).map(|c| c.instrument.id) else {
                    self.status_line = "No rawDAWg Synth channel to load the preset onto".to_owned();
                    return;
                };
                if !self.synth_mirrors.contains_key(&instance) {
                    self.rebuild_mirrors();
                }
                // a file opened from outside is not one of your presets: it clears the link
                load(self, instance, &patch, None);
                self.editor_view = EditorView::Synth;
                self.status_line = format!("Loaded synth preset “{}”{asset_note}", m.name);
            }
            "effect" => {
                let Some(info) = rawdawg_effects::info(&m.type_id).filter(|i| i.listed) else {
                    self.status_line = format!("Preset {} is for an unknown effect ({})", path.display(), m.type_id);
                    return;
                };
                let mut inst = rawdawg_project::Instance::native(info.type_id, m.state.clone());
                inst.display_name = info.name.to_owned();
                let iid = inst.id;
                self.apply(Command::AddInsert { mixer_id: target_mixer, instance: inst, index: None });
                self.effect_editor = Some(iid);
                self.editor_view = EditorView::Effect;
                self.status_line = format!("Added effect preset “{}”{asset_note}", m.name);
            }
            "rack" => {
                let inserts = m.rack_inserts();
                if inserts.is_empty() {
                    self.status_line = format!("Rack preset {} has no effects", path.display());
                    return;
                }
                let n = inserts.len();
                self.apply(Command::Batch { commands: inserts.into_iter().map(|instance| Command::AddInsert { mixer_id: target_mixer, instance, index: None }).collect() });
                self.editor_view = EditorView::Mixer;
                self.status_line = format!("Added rack preset “{}” ({n} effects){asset_note}", m.name);
            }
            other => self.status_line = format!("Presets of kind “{other}” cannot be opened here"),
        }
    }
}
