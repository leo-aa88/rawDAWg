//! Preset browser (SYN-08): factory presets by character, user presets in the
//! per-user data dir, audition on click (live preview), save / rename /
//! favorite, import/export as `.rawdawgpreset`.

use super::{App, EditorView};
use crate::theme;
use rawdawg_dsp::processor::Processor;
use rawdawg_project::Command;
use rawdawg_synthesizer::Patch;
use rawdawg_synthesizer::presets::{Character, factory_presets};
use rawdawg_types::InstanceId;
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
}

/// What a save on the library thread came to.
#[derive(Debug, PartialEq)]
pub(crate) enum SaveOutcome {
    Saved(PathBuf),
    /// A factory preset or a preset in the folder already has the name; nothing was written.
    Taken,
    /// Cancelled (closing the app) before anything was written.
    Cancelled,
    Failed(String),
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
        match rawdawg_project::preset::read_preset(&path).map(|p| p.manifest) {
            Ok(m) if m.type_id == rawdawg_synthesizer::TYPE_ID => match Patch::from_json(&serde_json::to_vec(&m.state).unwrap_or_default()) {
                Ok(patch) => user.push(UserPreset { path, name: m.name, file_badge: None, character: m.tags.first().cloned().unwrap_or_default(), patch }),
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
        Err(e) => log::warn!("could not start the preset library reader: {e}"),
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
    let safe: String = name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' { c } else { '_' }).collect();
    let stem = safe.trim();
    for n in 1..=1000 {
        let path = if n == 1 { dir.join(format!("{stem}.rawdawgpreset")) } else { dir.join(format!("{stem} {n}.rawdawgpreset")) };
        match rawdawg_project::preset::write_preset_new(&path, &manifest, &[]) {
            Ok(()) => return SaveOutcome::Saved(path),
            Err(rawdawg_project::preset::PresetError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return SaveOutcome::Failed(e.to_string()),
        }
    }
    SaveOutcome::Failed(format!("too many presets named like “{name}” in {}", dir.display()))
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
            }
            Err(TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(30)),
            Err(TryRecvError::Disconnected) => st.scan_rx = None,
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
    let st = &mut app.synth_panel.presets;
    let outcome = match &st.save {
        None => return,
        Some(pending) => match pending.rx.try_recv() {
            Ok(o) => o,
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(30));
                return;
            }
            Err(TryRecvError::Disconnected) => SaveOutcome::Failed("the save stopped unexpectedly".into()),
        },
    };
    st.save = None;
    let close = std::mem::take(&mut st.close_after_save);
    // the next frame shows the answer (the row, the error, the list)
    ctx.request_repaint();
    match outcome {
        SaveOutcome::Saved(path) => {
            app.status_line = format!("Saved preset to {}", path.display());
            st.show_save = false;
            st.save_error = None;
            scan_user_presets(st);
            // with the unsaved-project question open, or the Save As it opened for the close,
            // that decides the close
            if close && !app.files.close_prompt && !app.files.close_after_save {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        SaveOutcome::Taken => {
            st.save_error = Some(DUPLICATE_NAME.to_owned());
            app.status_line = if close { format!("Not closed: the preset was not saved. {DUPLICATE_NAME}") } else { DUPLICATE_NAME.to_owned() };
            // the click took the keyboard from the name: give it back for the new name
            ctx.memory_mut(|m| m.request_focus(save_name_id()));
        }
        SaveOutcome::Cancelled => {}
        SaveOutcome::Failed(e) => {
            st.save_error = Some(format!("Not saved: {e}"));
            app.status_line = if close { format!("Not closed: the preset was not saved ({e})") } else { format!("Could not save preset: {e}") };
        }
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

pub(crate) fn preview(app: &mut App, instance: InstanceId, patch: &Patch) {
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
    app.status_line = format!("Previewing “{}” — play to hear it; Load keeps it (undoable)", patch.name);
}

fn load(app: &mut App, instance: InstanceId, patch: &Patch) {
    if let Some((_, before)) = app.synth_panel.presets.preview_backup.take()
        && let Ok(p) = Patch::from_json(&before)
        && let Some(ch) = app.project.channels.iter_mut().find(|c| c.instrument.id == instance)
    {
        ch.instrument.state = serde_json::to_value(&p).unwrap_or(serde_json::Value::Null);
    }
    super::synth_panel::commit_patch(app, instance, patch.clone());
    app.status_line = format!("Loaded “{}”", patch.name);
}

fn cancel_preview(app: &mut App) {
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
            st.save = Some(PendingSave { name: name.clone(), rx, ticket });
            app.status_line = format!("Saving preset “{name}”…");
        }
        Err(e) => app.status_line = format!("Could not save preset: {e}"),
    }
}

pub(crate) fn show(app: &mut App, ui: &mut egui::Ui, instance: InstanceId) {
    if !app.synth_panel.presets.scanned {
        scan_user_presets(&mut app.synth_panel.presets);
    }
    let saving = app.synth_panel.presets.save.is_some();
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Presets").strong());
        ui.add(egui::TextEdit::singleline(&mut app.synth_panel.presets.search).hint_text("search").desired_width(120.0));
        let st = &mut app.synth_panel.presets;
        egui::ComboBox::from_id_salt("preset-char").selected_text(st.character.map(|c| c.label()).unwrap_or("All")).show_ui(ui, |ui| {
            ui.selectable_value(&mut st.character, None, "All");
            for c in Character::ALL {
                ui.selectable_value(&mut st.character, Some(c), c.label());
            }
        });
        ui.checkbox(&mut st.favorites_only, "★ only");
        if ui.add_enabled(!saving, egui::Button::new("Save as preset…")).clicked() {
            st.show_save = !st.show_save;
            st.save_name = app.synth_mirrors[&instance].patch().name.clone();
            st.save_error = None;
        }
        if ui.button("Rescan").clicked() {
            scan_user_presets(st);
        }
    });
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
                        load(app, instance, &patch);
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
    let mut to_preview: Option<Patch> = None;
    let mut to_load: Option<Patch> = None;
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
                    to_load = Some(fp.patch.clone());
                } else if r.clicked() {
                    to_preview = Some(fp.patch.clone());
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
                    to_load = Some(up.patch.clone());
                } else if r.clicked() {
                    to_preview = Some(up.patch.clone());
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
    if let Some(p) = to_load {
        load(app, instance, &p);
    } else if let Some(p) = to_preview {
        preview(app, instance, &p);
    }
    if let Some(e) = &app.synth_panel.presets.library_error {
        ui.label(egui::RichText::new(format!("{e} (Rescan to try again)")).small().color(theme::WARNING));
    }
    if app.synth_panel.presets.preview_backup.is_some() {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Previewing a preset").color(theme::WARNING));
            if ui.button("Load").clicked() {
                let patch = app.synth_mirrors[&instance].patch().clone();
                load(app, instance, &patch);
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
                load(self, instance, &patch);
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
