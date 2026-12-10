//! File › Open in a window of its own (DATA-01, CORE-06; ADR 0013): the folder browser of the
//! Save As window, a field for a name or a path, and the recent projects. The window only
//! chooses what to open: `App::request_open` and `App::open_project_checked` open it (the lock,
//! the load, recovery, the notices), and they alone decide whether it can be opened.

use super::App;
use super::file_browser::{self, EntryKind, OpenTarget};
use super::file_window::{self, Answered, Browser, ListEvent, StartAt, WaitAnswer};
use super::project_files::{FileDialog, OpenChoice, OpenRequest};
use crate::theme;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

pub(crate) const TITLE: &str = "Open project";

/// The Open window's viewport.
pub(crate) fn viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("rawdawg-open")
}

/// The layer egui draws the window on when it is embedded in the main window.
pub(crate) fn embedded_layer_id() -> egui::LayerId {
    egui::LayerId::new(egui::Order::Middle, egui::Id::unique(viewport_id()))
}

pub(crate) fn field_id() -> egui::Id {
    egui::Id::unique("open-project-field")
}

/// What tells a folder to go into from something to open (`file_browser::resolve_open`; tests
/// hold it on a gate).
pub(crate) type Resolve = std::sync::Arc<dyn Fn(&Path, &str) -> OpenTarget + Send + Sync>;

/// What the window itself put in the field: a listed project (its row's name) or a recent one
/// (its path), with the project's own path and what it was when chosen. The field opens that
/// path, not what its text would be read as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chosen {
    pub text: String,
    pub path: PathBuf,
    pub identity: Identity,
}

/// Which project a choice is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Identity {
    /// A recent project: whatever project is at its path when it is opened.
    AtPath,
    /// A listed project, by the id its manifest had when the folder was read: only that project
    /// is opened (another one at the path is refused).
    Listed(rawdawg_types::ProjectId),
    /// A listed project whose id could not be read when the folder was read: not opened from
    /// that listing (Refresh reads it again).
    Unknown(String),
}

impl Chosen {
    fn listed(e: &file_browser::Entry) -> Self {
        let identity = match &e.project_id {
            Some(Ok(id)) => Identity::Listed(*id),
            Some(Err(why)) => Identity::Unknown(why.clone()),
            None => Identity::Unknown("its project file was not read when the folder was".into()),
        };
        Self { text: e.name.clone(), path: e.path.clone(), identity }
    }

    fn recent(p: &Path) -> Self {
        Self { text: p.display().to_string(), path: p.to_path_buf(), identity: Identity::AtPath }
    }

    /// Open it, or say why a listed project cannot be opened from this listing.
    fn open(&self, error: &mut Option<String>) -> Option<Action> {
        match &self.identity {
            Identity::AtPath => Some(Action::Open(self.path.clone(), None)),
            Identity::Listed(id) => Some(Action::Open(self.path.clone(), Some(*id))),
            Identity::Unknown(why) => {
                *error = Some(format!("“{}” is not opened from this list: when the folder was read, {why}. Press Refresh to read it again, then choose it.", self.text));
                None
            }
        }
    }
}

pub(crate) struct OpenState {
    /// The folder browser (the folder shown, its contents, the places, the selection).
    pub browser: Browser,
    /// What is typed: a project's name in the shown folder, or a path.
    pub text: String,
    /// What the window put in the field, while the field still holds it (an edit, or a move to
    /// another folder than the chosen project's, lets go of it).
    pub chosen: Option<Chosen>,
    /// What the typed text means is being looked up (on a worker thread: it reads the disk),
    /// for this folder and text.
    resolve_job: Option<((PathBuf, String), mpsc::Receiver<OpenTarget>)>,
    pub resolve: Resolve,
}

impl Default for OpenState {
    fn default() -> Self {
        Self {
            // (its list reads each project's id: what is opened from it is the project listed)
            browser: Browser::listing_with(std::sync::Arc::new(file_browser::list_dir_with_ids)),
            text: String::new(),
            chosen: None,
            resolve_job: None,
            resolve: std::sync::Arc::new(file_browser::resolve_open),
        }
    }
}

impl OpenState {
    /// Still reading the folder or the sidebar, or looking up what was typed.
    pub fn busy(&self) -> bool {
        self.browser.busy() || self.resolve_job.is_some()
    }

    /// Which of the window's worker threads are still out (tests name it when one never answers).
    #[cfg(test)]
    pub fn busy_with(&self) -> String {
        format!("{}, lookup {}", self.browser.busy_with(), self.resolve_job.is_some())
    }

    /// What the window put in the field, if the field still holds it.
    fn chosen_now(&self) -> Option<&Chosen> {
        self.chosen.as_ref().filter(|c| c.text == self.text)
    }

    /// The window closed: a lookup still running is not wanted any more (its thread ends alone).
    pub fn forget_checks(&mut self) {
        self.resolve_job = None;
    }

    /// Open what is typed: look up (on a worker thread) whether it is a folder to go into or
    /// something to open. Why it could not be started, if it could not.
    fn activate(&mut self) -> Result<(), String> {
        // (no folder yet while the one to start in is looked up: a name would mean nothing)
        if self.text.trim().is_empty() || self.resolve_job.is_some() || self.browser.starting() {
            return Ok(());
        }
        let key = (self.browser.dir.clone(), self.text.clone());
        let (dir, text) = key.clone();
        let (tx, rx) = mpsc::channel();
        let resolve = self.resolve.clone();
        let started = std::thread::Builder::new().name("rawdawg-open-lookup".into()).spawn(move || {
            let _ = tx.send(resolve(&dir, &text));
        });
        match started {
            Ok(_) => {
                self.resolve_job = Some((key, rx));
                Ok(())
            }
            Err(e) => Err(format!("Could not look that up: {e}")),
        }
    }

    /// The lookup's answer, once there, if the folder and the text are still the ones it was
    /// asked for (an answer for anything else is dropped).
    fn poll_lookup(&mut self) -> Option<Result<OpenTarget, String>> {
        let (key, rx) = self.resolve_job.as_ref()?;
        let answer = match rx.try_recv() {
            Ok(a) => Ok(a),
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err("The lookup stopped unexpectedly".to_owned()),
        };
        let current = *key == (self.browser.dir.clone(), self.text.clone());
        self.resolve_job = None;
        current.then_some(answer)
    }
}

impl App {
    /// Open File › Open…: in the open project's folder (never the hidden one of a project that
    /// was never saved), nothing chosen yet.
    pub(crate) fn show_open_window(&mut self) {
        // (a save being written holds the project: nothing else is opened meanwhile; nor while a
        // quantize preview waits for Apply or Cancel)
        if self.saving_blocks() || self.quantize_preview_blocks() {
            return;
        }
        // (never in the middle of a drag or an edit: the main window waits at rest)
        if self.file_window_waits_for_a_gesture("the Open window") {
            return;
        }
        let start = self.open_start_folder();
        let recent = self.prefs.recent_projects.clone();
        let parent = self.project_path.as_ref().filter(|_| !self.is_never_saved()).and_then(|p| p.parent()).map(Path::to_path_buf);
        let st = &mut self.files.open;
        st.text.clear();
        st.chosen = None;
        st.resolve_job = None;
        st.browser.start(start, recent, parent);
        st.browser.take_moved();
        self.files.error = None;
        // a question about another project asked before belongs to that choice, not to this window
        self.files.open_prompt = None;
        self.files.prompt_note = None;
        self.files.dialog = Some(FileDialog::Open);
        self.files.focus_field = true;
    }

    /// Where Open starts: the open project's folder; for a project never saved the folder of
    /// the most recent project, else the folder of the last Save As (the user's documents
    /// folder if one of those cannot be read), else documents (looked up by the browser, off
    /// the UI thread: on Ubuntu that reads the desktop's folder settings from disk).
    fn open_start_folder(&self) -> StartAt {
        if let Some(parent) = self.project_path.as_ref().filter(|_| !self.is_never_saved()).and_then(|p| p.parent()) {
            return StartAt::Folder { dir: parent.to_path_buf(), then_documents: false };
        }
        let recent = self.prefs.recent_projects.first().and_then(|p| p.parent()).map(Path::to_path_buf);
        // not checked here (a stat of a gone network folder can take seconds): the listing finds out
        match recent.or_else(|| self.prefs.last_save_folder.clone()) {
            Some(last) => StartAt::Folder { dir: last, then_documents: true },
            None => StartAt::Documents,
        }
    }
}

/// What the window asks the app to do (done in the main window's pass, after drawing, and only
/// once the main window's own answer of that frame is known: **Cancel Open** wins).
pub(crate) enum Action {
    Cancel,
    /// Open this (a project folder, or whatever the user named: the open says if it cannot be),
    /// with the id the project had when it was listed, when it was.
    Open(PathBuf, Option<rawdawg_types::ProjectId>),
    /// The answers to the unsaved-changes question about opening this (the request as asked:
    /// with the id it had when listed).
    SaveAndOpen(OpenChoice),
    DiscardAndOpen(OpenChoice),
}

/// Draw the Open window for this frame. What it asks is done by `apply`, after the main window
/// had its say in the same frame (`main_window_waits`).
pub(crate) fn show(app: &mut App, ctx: &egui::Context, just_opened: bool) -> Option<Action> {
    let builder = file_window::viewport_builder(ctx, TITLE, &mut app.files.open.browser, just_opened);
    ctx.show_viewport_immediate(viewport_id(), builder, |ui, class| contents(app, ui, class, just_opened))
}

/// Do what the Open window asked this frame (its window still open).
pub(crate) fn apply(app: &mut App, action: Action) {
    if app.files.dialog != Some(FileDialog::Open) {
        return;
    }
    match action {
        Action::Cancel => app.cancel_file_dialog(),
        Action::Open(path, expected) => choose(app, path, expected),
        Action::SaveAndOpen(next) => {
            let known = known_leftovers(app);
            let outcome = app.save_and_open(next);
            after_request(app, outcome, &known);
        }
        Action::DiscardAndOpen(next) => {
            let known = known_leftovers(app);
            app.files.open_prompt = None;
            app.files.prompt_note = None;
            // the current work goes only once the other project opened (`open_project_checked`)
            let outcome = if app.open_choice_checked(next) { OpenRequest::Opened } else { OpenRequest::Failed };
            after_request(app, outcome, &known);
        }
    }
}

/// A choice made in the window: open it (asking about unsaved changes first), or keep the
/// window and say why it does not open. `expected`: the project id it had when it was listed
/// (another project at that path now is refused, also after the question).
pub(crate) fn choose(app: &mut App, path: PathBuf, expected: Option<rawdawg_types::ProjectId>) {
    app.files.error = None;
    let known = known_leftovers(app);
    let outcome = app.request_open_expecting(path, expected);
    after_request(app, outcome, &known);
}

/// The folders the leftover notice lists now (before an open is tried).
fn known_leftovers(app: &App) -> Vec<PathBuf> {
    app.files.leftovers.iter().map(|l| l.path.clone()).collect()
}

/// `known`: what the leftover notice listed before the open was tried.
fn after_request(app: &mut App, outcome: OpenRequest, known: &[PathBuf]) {
    match outcome {
        // (opened: `open_project_checked` closed the window)
        OpenRequest::Opened | OpenRequest::Waiting => {}
        // the window stays and says why (the status line is in the main window, behind it),
        // the field ready for another name
        OpenRequest::Refused | OpenRequest::Failed => {
            app.files.error = Some(app.status_line.clone());
            app.files.focus_field = true;
            // folders an interrupted Save As left beside it, found by this open: their notice
            // is a window of the main window, out of reach while this one is open (a notice
            // that was there before is no reason to close: this failure is another one)
            if app.files.leftovers.iter().any(|l| !known.contains(&l.path)) {
                app.close_file_dialog();
            }
        }
    }
}

/// The main window while Open is open in its own: dimmed, its controls out of reach, a click on
/// it (or **Show it**) brings the Open window to the front. Whether **Cancel Open** (or Escape
/// there) gave the window up this frame: then nothing it asked in the same frame is done.
pub(crate) fn main_window_waits(app: &mut App, ctx: &egui::Context) -> bool {
    match file_window::main_window_waits(ctx, egui::Id::unique("open-window-open"), "Choose a project in the Open window.", "Cancel Open", true) {
        WaitAnswer::Show => {
            ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Focus);
            false
        }
        WaitAnswer::Cancel => {
            app.cancel_file_dialog();
            true
        }
        WaitAnswer::None => false,
    }
}

fn contents(app: &mut App, ui: &mut egui::Ui, class: egui::ViewportClass, just_opened: bool) -> Option<Action> {
    let st = &mut app.files.open;
    st.browser.poll();
    st.browser.take_moved();
    // (asked before anything is drawn: Enter in the field is the field's, not the list's)
    let keyboard_taken = file_window::keyboard_taken(ui);
    let mut action = None;
    match st.poll_lookup() {
        None => {}
        // a folder: a place to go
        Some(Ok(OpenTarget::Folder(dir))) => {
            st.browser.go(dir);
            st.browser.take_moved();
            st.text.clear();
            // the field again, for a name in that folder (it lost the keyboard while it waited)
            app.files.focus_field = true;
        }
        // (typed: no listed project to compare it with)
        Some(Ok(OpenTarget::Candidate(path))) => action = Some(Action::Open(path, None)),
        // what is there could not be told: nothing opens, the window says why (the field
        // ready for another name)
        Some(Ok(OpenTarget::Unknown(why))) => {
            app.files.error = Some(why);
            app.files.focus_field = true;
        }
        Some(Err(e)) => app.files.error = Some(e),
    }
    let own_window = class != egui::ViewportClass::EmbeddedWindow;
    st.browser.has_focus = own_window && ui.input(|i| i.focused);
    // the window's close button and Escape cancel (embedded, the main window routes Escape)
    if own_window && ui.input(|i| i.viewport().close_requested()) {
        return Some(Action::Cancel);
    }
    if own_window && file_window::fresh_escape(ui) {
        // Escape answers the unsaved-changes question (no) before it closes the window
        if app.files.open_prompt.take().is_some() {
            app.files.prompt_note = None;
            app.files.focus_field = true;
            return None;
        }
        // and gives up a lookup
        if st.resolve_job.take().is_some() {
            app.files.focus_field = true;
            return None;
        }
        return Some(Action::Cancel);
    }
    if st.busy() {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
    }
    let asking = app.files.open_prompt.is_some();
    // while the question is open or a lookup runs, the folder and the text stay as they are
    let browsing = !asking && st.resolve_job.is_none();
    // (no folder yet while the one to start in is looked up: nothing to go up from)
    let starting = st.browser.starting();
    egui::Panel::top("open-path").show(ui, |ui| {
        ui.add_enabled_ui(browsing && !starting, |ui| file_window::path_bar(&mut app.files.open.browser, ui, "open", 120.0, |_, _| {}));
    });
    egui::Panel::bottom("open-project").show(ui, |ui| {
        if let Some(a) = if asking { question_row(app, ui) } else { project_row(app, ui, just_opened, browsing) } {
            action = Some(a);
        }
    });
    egui::Panel::left("open-places").resizable(true).default_size(180.0).show(ui, |ui| {
        if let Some(chosen) = ui.add_enabled_ui(browsing, |ui| sidebar(app, ui)).inner {
            action = chosen.open(&mut app.files.error);
        }
    });
    egui::CentralPanel::default().show(ui, |ui| {
        if ui.add_enabled_ui(browsing, |ui| list(app, ui, !just_opened && browsing && !keyboard_taken)).inner {
            action = activate(app);
        }
    });
    // a move to another folder leaves the error of what was tried in the one before
    let st = &mut app.files.open;
    if st.browser.take_moved() {
        app.files.error = None;
    }
    // and a project chosen in another folder: the field's name is now one in the folder shown
    if st.chosen.as_ref().is_some_and(|c| c.path.parent() != Some(st.browser.dir.as_path())) {
        st.chosen = None;
    }
    action
}

/// Open what the field names. A listed project or a recent one the window put there is opened
/// by its own path (`Chosen`): what its row shows, whatever its name looks like, and also when
/// it stopped being a project since it was listed (the open says so). Anything else was typed
/// and is looked up first (the error line says if that could not start).
fn activate(app: &mut App) -> Option<Action> {
    if let Some(c) = app.files.open.chosen_now().cloned() {
        return c.open(&mut app.files.error);
    }
    app.files.error = app.files.open.activate().err();
    None
}

/// The sidebar: the recent projects (a click shows one in its folder, a double click opens it),
/// then the places. The recent project double-clicked, if one was.
fn sidebar(app: &mut App, ui: &mut egui::Ui) -> Option<Chosen> {
    let recent = app.prefs.recent_projects.clone();
    let st = &mut app.files.open;
    let mut open = None;
    egui::ScrollArea::vertical().id_salt("open-places-scroll").auto_shrink([false, false]).show(ui, |ui| {
        ui.add_space(4.0);
        if !recent.is_empty() {
            ui.label(egui::RichText::new("Recent projects").color(theme::TEXT_SECONDARY));
            for p in &recent {
                let shown = p.display().to_string();
                let label = file_window::project_stem(&file_browser::folder_label(p)).to_owned();
                let r = ui.add(egui::Button::selectable(st.chosen_now().is_some_and(|c| c.path == *p), egui::RichText::new(label)).truncate()).on_hover_text(&shown);
                if r.clicked() {
                    // its folder, the project selected in it, its path in the field (a project
                    // that is gone is still named there, and opening it says what happened)
                    if let Some(parent) = p.parent().filter(|d| *d != st.browser.dir) {
                        st.browser.go(parent.to_path_buf());
                    }
                    st.browser.selected = Some(p.clone());
                    st.browser.scroll_to_selected = true;
                    st.text = shown;
                    st.chosen = Some(Chosen::recent(p));
                }
                // (this row's own path, whatever another row's name looks like)
                if r.double_clicked() {
                    open = Some(Chosen::recent(p));
                }
            }
            ui.add_space(6.0);
            ui.label(egui::RichText::new("Places").color(theme::TEXT_SECONDARY));
        }
        file_window::places(&mut st.browser, ui);
    });
    open
}

/// The list: a click on a project puts its name in the field. Whether to open what is in the
/// field now (a project double-clicked, or Enter in the list).
fn list(app: &mut App, ui: &mut egui::Ui, keys: bool) -> bool {
    let st = &mut app.files.open;
    let mut open = false;
    for event in file_window::list(&mut st.browser, ui, "open", keys) {
        match event {
            ListEvent::Picked(e) => {
                if e.kind == EntryKind::Project {
                    st.text = e.name.clone();
                    st.chosen = Some(Chosen::listed(&e));
                    app.files.error = None;
                }
            }
            ListEvent::Activated(e) => {
                st.text = e.name.clone();
                st.chosen = (e.kind == EntryKind::Project).then(|| Chosen::listed(&e));
                open = true;
            }
            ListEvent::Confirm => open = true,
        }
    }
    open
}

/// The field, what it means, and Open / Cancel.
fn project_row(app: &mut App, ui: &mut egui::Ui, just_opened: bool, browsing: bool) -> Option<Action> {
    let mut action = None;
    let mut open = false;
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label("Project:");
        let field = ui.add_enabled(
            browsing,
            egui::TextEdit::singleline(&mut app.files.open.text).id(field_id()).hint_text("A project's name here, or a path").desired_width(ui.available_width() - 8.0),
        );
        if std::mem::take(&mut app.files.focus_field) {
            field.request_focus();
        }
        if field.changed() {
            app.files.error = None;
            // typed: no longer the project the window put there
            app.files.open.chosen = None;
        }
        // Enter in the field opens (not on the frame the window opened, nor the repeats of a
        // held Enter: held on, it would ask, cancel and ask again)
        if !just_opened && browsing && file_window::fresh_key(ui, egui::Key::Enter) && (field.lost_focus() || field.has_focus()) {
            open = true;
        }
    });
    let st = &app.files.open;
    let line = match (&st.resolve_job, st.chosen_now()) {
        (Some(((_, text), _)), _) => format!("Looking for “{}”…", text.trim()),
        (None, Some(c)) => format!("Opens {}", c.path.display()),
        _ => "Double-click a project, or type its name or its path.".to_owned(),
    };
    ui.add(egui::Label::new(egui::RichText::new(line).color(theme::TEXT_SECONDARY)).truncate());
    if let Some(e) = &app.files.error {
        ui.colored_label(theme::ERROR, e);
    }
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.add_enabled(browsing && !app.files.open.browser.starting() && !app.files.open.text.trim().is_empty(), egui::Button::new("Open")).clicked() {
                open = true;
            }
            if ui.button("Cancel").clicked() {
                action = Some(Action::Cancel);
            }
        });
    });
    ui.add_space(4.0);
    if open && action.is_none() {
        action = activate(app);
    }
    action
}

/// The unsaved-changes question, in place of the field: Cancel has the keyboard, Enter and
/// Escape answer no, and the two answers that leave the project take only a deliberate act a
/// moment after the question appeared (it is drawn where Open was).
fn question_row(app: &mut App, ui: &mut egui::Ui) -> Option<Action> {
    let next = app.files.open_prompt.as_ref()?.choice.clone();
    let mut action = None;
    let mut cancel = false;
    ui.add_space(6.0);
    ui.label(egui::RichText::new(format!("Save “{}” before opening {}?", app.project.name, file_browser::folder_label(&next))).strong().color(theme::WARNING));
    ui.label("It has changes that are not saved. Discarding them cannot be undone.");
    if let Some(n) = &app.files.prompt_note {
        ui.colored_label(theme::WARNING, n);
    }
    // (this question's own arming: one that replaced another on screen waits again)
    let (ready, focus) = app.files.open_prompt.as_mut().map_or((false, false), |p| p.arming(ui));
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let save = ui.add_enabled(ready, egui::Button::new("Save and open"));
            match file_window::answered(ui, &save, ready) {
                Answered::Declined => cancel = true,
                Answered::Chosen => action = Some(Action::SaveAndOpen(next.clone())),
                Answered::No => {}
            }
            let discard = ui.add_enabled(ready, egui::Button::new("Discard and open"));
            match file_window::answered(ui, &discard, ready) {
                Answered::Declined => cancel = true,
                Answered::Chosen => action = Some(Action::DiscardAndOpen(next.clone())),
                Answered::No => {}
            }
            let no = ui.button("Cancel");
            if focus {
                no.request_focus();
            }
            cancel |= no.clicked();
        });
    });
    ui.add_space(4.0);
    if cancel {
        app.files.open_prompt = None;
        app.files.prompt_note = None;
        // back to choosing, the field ready
        app.files.focus_field = true;
        return None;
    }
    action
}
