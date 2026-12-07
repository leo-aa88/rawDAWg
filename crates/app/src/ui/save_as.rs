//! File › Save As in a window of its own (DATA-01, CORE-06; ADR 0009): an OS window (an egui
//! immediate viewport, drawn with the main window's frame) holding a folder browser, the
//! project name and what Save will do there. Where the backend cannot open windows, egui draws
//! the same contents in an embedded window instead.

use super::App;
use super::file_browser::{self, Entry, EntryKind, Lister, Listing, Place, TargetInfo, TargetState};
use crate::theme;
use rawdawg_project::replace::{ReplaceCheck, check_replace};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

pub(crate) const TITLE: &str = "Save project as";

/// The Save As window's viewport.
pub(crate) fn viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("rawdawg-save-as")
}

/// The layer egui draws the window on when it is embedded in the main window.
pub(crate) fn embedded_layer_id() -> egui::LayerId {
    egui::LayerId::new(egui::Order::Middle, egui::Id::unique(viewport_id()))
}

pub(crate) fn name_field_id() -> egui::Id {
    egui::Id::unique("save-as-name")
}

pub(crate) const SIZE: egui::Vec2 = egui::vec2(760.0, 480.0);

pub(crate) struct SaveAsState {
    /// The folder shown.
    pub dir: PathBuf,
    /// The name being typed (also a path: `mixes/Song`, `/home/me/Song`).
    pub name: String,
    /// The shown folder's contents, once read.
    pub listing: Option<Listing>,
    pub lister: Lister,
    pub places: Vec<Place>,
    places_rx: Option<mpsc::Receiver<Vec<Place>>>,
    pub selected: Option<PathBuf>,
    pub show_hidden: bool,
    /// What Save does with the typed name in the shown folder (kept until either changes), and
    /// the check of a newer name or folder running on a worker thread.
    target: Option<((PathBuf, String), TargetInfo)>,
    target_job: Option<((PathBuf, String), mpsc::Receiver<TargetInfo>)>,
    /// Save was asked for while the name was still being checked: done once it is, if the name
    /// and folder are still these.
    save_when_checked: bool,
    /// What checks a name (`file_browser::target_info`; tests hold it on a gate).
    pub check_name: CheckName,
    /// Checking whether a project may be replaced (it is read: on a worker thread).
    replace_job: Option<(PathBuf, bool, mpsc::Receiver<ReplaceAnswer>)>,
    /// Where the window opens (centered on the main window; none where the system places it).
    pub position: Option<egui::Pos2>,
    /// The open project's folder (it is saved with Save, never replaced by Save As).
    pub open_project: Option<PathBuf>,
    /// Why the project at a target cannot be replaced (as long as the target stays).
    pub refusal: Option<(PathBuf, String)>,
    /// Replacing a project: the question, holding that project's lock while it is asked.
    pub confirm: Option<Confirm>,
    /// A new folder being named in the shown folder, and why the last name was refused.
    pub new_folder: Option<String>,
    pub new_folder_error: Option<String>,
    focus_new_folder: bool,
    /// Where to go instead when the folder Save As started in cannot be read (a remembered
    /// folder that is gone).
    fallback: Option<PathBuf>,
    /// Bring the selected row into view (after moving the selection with the keys).
    scroll_to_selected: bool,
    /// The list's scroll position and visible height last frame.
    list_offset: f32,
    list_height: f32,
    /// The Save As window had the keyboard last frame.
    pub has_focus: bool,
}

pub(crate) type CheckName = std::sync::Arc<dyn Fn(&Path, &str, Option<&Path>) -> TargetInfo + Send + Sync>;

/// The replace check's answer: the question's facts and a free name, or why it cannot be.
type ReplaceAnswer = Result<(ReplaceCheck, file_browser::Alternative), String>;

pub(crate) struct Confirm {
    pub check: ReplaceCheck,
    /// A free name to offer instead.
    pub free: file_browser::Alternative,
    /// The project changed on disk while the question was open (asked again).
    pub changed: bool,
    /// Give Cancel the keyboard once, when the question appears.
    focus: bool,
    /// When the question was first drawn (the window's clock): Replace takes a click only
    /// `REPLACE_READY_AFTER` later.
    shown_at: Option<f64>,
}

/// How long the replace question is shown before its Replace button takes a click. Replace is
/// drawn where Save was, so the second click of a double click on Save (a habit, a bouncing
/// button) would otherwise answer a question nobody has read. Longer than a double click.
const REPLACE_READY_AFTER: f64 = 0.7;

impl Default for SaveAsState {
    fn default() -> Self {
        Self {
            dir: PathBuf::new(),
            name: String::new(),
            listing: None,
            lister: Lister::new(std::sync::Arc::new(file_browser::list_dir)),
            places: Vec::new(),
            places_rx: None,
            selected: None,
            show_hidden: false,
            target: None,
            target_job: None,
            save_when_checked: false,
            check_name: std::sync::Arc::new(file_browser::target_info),
            replace_job: None,
            position: None,
            open_project: None,
            refusal: None,
            confirm: None,
            new_folder: None,
            new_folder_error: None,
            focus_new_folder: false,
            fallback: None,
            scroll_to_selected: false,
            list_offset: 0.0,
            list_height: 0.0,
            has_focus: false,
        }
    }
}

impl SaveAsState {
    /// Show `dir` (its contents arrive from a worker thread).
    pub fn go(&mut self, dir: PathBuf) {
        // a Save waiting for its name check was for the folder being left
        self.save_when_checked = false;
        self.dir = dir.clone();
        self.selected = None;
        self.new_folder = None;
        self.new_folder_error = None;
        self.list_offset = 0.0;
        self.listing = None;
        self.target = None;
        self.target_job = None;
        self.lister.request(dir);
    }

    /// Read the shown folder again.
    pub fn refresh(&mut self) {
        let dir = self.dir.clone();
        let selected = self.selected.take();
        self.go(dir);
        self.selected = selected;
    }

    fn poll(&mut self) {
        if let Some(l) = self.lister.poll() {
            let unreadable = l.error.is_some();
            self.listing = Some(l);
            // the folder's contents may have changed: check the name again
            self.target = None;
            self.target_job = None;
            match self.fallback.take() {
                Some(f) if unreadable => self.go(f),
                _ => {}
            }
        }
        if let Some(rx) = &self.places_rx
            && let Ok(p) = rx.try_recv()
        {
            self.places = p;
            self.places_rx = None;
        }
        if let Some((key, rx)) = &self.target_job
            && let Ok(info) = rx.try_recv()
        {
            self.target = Some((key.clone(), info));
            self.target_job = None;
        }
    }

    fn key(&self) -> (PathBuf, String) {
        (self.dir.clone(), self.name.clone())
    }

    /// What Save does with the typed name in the shown folder; `None` while that is being
    /// checked (on a worker thread: a network folder can take seconds to answer).
    pub fn target(&mut self) -> Option<TargetInfo> {
        let key = self.key();
        if let Some((k, info)) = &self.target
            && *k == key
        {
            return Some(info.clone());
        }
        if self.target_job.as_ref().is_none_or(|(k, _)| *k != key) {
            let (tx, rx) = mpsc::channel();
            let open = self.open_project.clone();
            let (dir, name) = key.clone();
            let check = self.check_name.clone();
            let started = std::thread::Builder::new().name("rawdawg-save-target".into()).spawn(move || {
                let _ = tx.send(check(&dir, &name, open.as_deref()));
            });
            match started {
                Ok(_) => self.target_job = Some((key, rx)),
                Err(e) => return Some(TargetInfo { state: TargetState::Problem(format!("Could not check the name: {e}")), free: None }),
            }
        }
        None
    }

    /// Why the target project cannot be replaced, if that was found out.
    fn refusal_for(&self, target: &Path) -> Option<&str> {
        self.refusal.as_ref().filter(|(t, _)| t == target).map(|(_, r)| r.as_str())
    }

    /// The window closed: its pending checks are not wanted any more (their threads end alone).
    pub fn forget_checks(&mut self) {
        self.confirm = None;
        self.target_job = None;
        self.replace_job = None;
        self.save_when_checked = false;
    }

    /// Still reading the folder or the sidebar, or checking the name or a project to replace.
    pub fn busy(&self) -> bool {
        self.lister.pending || self.places_rx.is_some() || self.target_job.is_some() || self.replace_job.is_some()
    }

    /// Which of the window's worker threads are still out (tests name it when one never answers).
    #[cfg(test)]
    pub fn busy_with(&self) -> String {
        format!("listing {}, places {}, name check {}, replace check {}", self.lister.pending, self.places_rx.is_some(), self.target_job.is_some(), self.replace_job.is_some())
    }

    /// Create the folder being named, select it, and read the folder again.
    pub fn create_folder(&mut self) {
        let Some(name) = self.new_folder.clone() else { return };
        let name = name.trim().to_owned();
        let problem = if name.is_empty() { Some("Type a name for the folder".to_owned()) } else { file_browser::name_problem(&name) };
        if let Some(p) = problem {
            self.new_folder_error = Some(p);
            return;
        }
        let path = self.dir.join(&name);
        match std::fs::create_dir(&path) {
            Ok(()) => {
                self.refresh();
                self.selected = Some(path);
                self.scroll_to_selected = true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => self.new_folder_error = Some(format!("“{name}” is already here")),
            Err(e) => self.new_folder_error = Some(format!("Could not create “{name}”: {e}")),
        }
    }

    /// Move the selection by `step` rows (folders and projects; files are not picked).
    fn move_selection(&mut self, step: i32) {
        let rows: Vec<Entry> = self.visible().into_iter().filter(|e| e.kind != EntryKind::File).collect();
        if rows.is_empty() {
            return;
        }
        let at = self.selected.as_ref().and_then(|s| rows.iter().position(|e| &e.path == s));
        let next = match at {
            None if step > 0 => 0,
            None => rows.len() - 1,
            Some(i) => (i as i32 + step).clamp(0, rows.len() as i32 - 1) as usize,
        };
        self.pick(&rows[next]);
        self.scroll_to_selected = true;
    }

    /// Select an entry (a project gives its name).
    fn pick(&mut self, e: &Entry) {
        self.save_when_checked = false;
        self.selected = Some(e.path.clone());
        if e.kind == EntryKind::Project {
            self.name = e.name.strip_suffix(".rawdawg").unwrap_or(&e.name).to_owned();
        }
    }

    /// The entries the list shows.
    pub fn visible(&self) -> Vec<Entry> {
        self.listing.iter().flat_map(|l| l.entries.iter()).filter(|e| self.show_hidden || !e.hidden).cloned().collect()
    }
}

impl App {
    /// Open File › Save As: in the open project's folder (never the hidden one of a project that
    /// was never saved), named after the project.
    pub(crate) fn open_save_as(&mut self) {
        let (dir, fallback) = self.save_as_start_folder();
        let name = super::export::safe_file_name(&self.project.name);
        let recent = self.prefs.recent_projects.clone();
        let parent = self.project_path.as_ref().filter(|_| !self.is_never_saved()).and_then(|p| p.parent()).map(Path::to_path_buf);
        let st = &mut self.files.save_as;
        st.name = name;
        st.show_hidden = false;
        st.fallback = fallback;
        st.position = None;
        st.has_focus = false;
        st.refusal = None;
        st.confirm = None;
        st.replace_job = None;
        st.save_when_checked = false;
        st.open_project = parent.as_ref().and(self.project_path.clone());
        st.go(dir);
        let (tx, rx) = mpsc::channel();
        st.places_rx = Some(rx);
        let _ = std::thread::Builder::new().name("rawdawg-places".into()).spawn(move || {
            let _ = tx.send(file_browser::places(&recent, parent.as_deref()));
        });
        self.files.error = None;
        self.files.dialog = Some(super::project_files::FileDialog::SaveAs);
        self.files.focus_field = true;
    }

    /// Where Save As starts: the open project's folder; for a new project the folder of the
    /// last Save As (the user's documents folder if that one cannot be read), else documents.
    fn save_as_start_folder(&self) -> (PathBuf, Option<PathBuf>) {
        if let Some(parent) = self.project_path.as_ref().filter(|_| !self.is_never_saved()).and_then(|p| p.parent()) {
            return (parent.to_path_buf(), None);
        }
        let documents = directories::UserDirs::new()
            .and_then(|u| u.document_dir().map(Path::to_path_buf).or_else(|| Some(u.home_dir().to_path_buf())))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        match &self.prefs.last_save_folder {
            // not checked here (a stat of a gone network folder can take seconds): the listing finds out
            Some(last) => (last.clone(), Some(documents)),
            None => (documents, None),
        }
    }
}

/// What the window asks the app to do (done in the main window's pass, after drawing).
pub(crate) enum Action {
    Cancel,
    Save(PathBuf),
    /// Save onto an existing project: ask first.
    AskReplace(PathBuf),
    /// The user confirmed replacing the project asked about.
    Replace,
}

/// Draw the Save As window for this frame and do what it asks.
pub(crate) fn show(app: &mut App, ctx: &egui::Context, just_opened: bool) {
    if just_opened && app.files.save_as.position.is_none() {
        // centered on the main window where the system lets us place windows
        app.files.save_as.position = ctx.input(|i| i.viewport().outer_rect).map(|r| (r.center() - SIZE / 2.0).max(r.min));
    }
    let mut builder = egui::ViewportBuilder::default()
        .with_title(TITLE)
        .with_app_id("rawdawg")
        .with_inner_size(SIZE)
        .with_min_inner_size([520.0, 340.0])
        .with_resizable(true)
        .with_taskbar(false)
        .with_window_type(egui::X11WindowType::Dialog);
    if let Some(p) = app.files.save_as.position {
        builder = builder.with_position(p);
    }
    // egui cannot make the main window its owner, and window managers may stack the main window
    // over it (and refuse the app's request to raise it): while rawDAWg is the active app, Save
    // As stays above its windows; while another app is used, it is an ordinary window
    let active = ctx.input(|i| i.focused) || app.files.save_as.has_focus;
    builder = builder.with_window_level(if active { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal });
    let action = ctx.show_viewport_immediate(viewport_id(), builder, |ui, class| contents(app, ui, class, just_opened));
    // while the replace question is open it is the only thing that can save, and while a save
    // runs nothing else happens here
    let action = match action {
        _ if app.files.save_job.is_some() => None,
        Some(Action::Save(_) | Action::AskReplace(_)) if app.files.save_as.confirm.is_some() || app.files.save_as.replace_job.is_some() => None,
        a => a,
    };
    // (the save runs on a worker thread; `App::poll_save` finishes it, and "Save and close" /
    // "Save and open" go on from there)
    match action {
        None => {}
        Some(Action::Cancel) => app.cancel_file_dialog(),
        Some(Action::AskReplace(target)) => ask_replace(app, target, false),
        Some(Action::Replace) => match app.files.save_as.confirm.take() {
            // the project changed on disk while the question was open: ask again
            Some(c) if !c.check.still_current() => {
                let target = c.check.target.clone();
                drop(c);
                ask_replace(app, target, true);
            }
            Some(c) => app.start_save(c.check.target.clone(), Some(c.check)),
            None => {}
        },
        Some(Action::Save(target)) => app.start_save(target, None),
    }
}

/// Check (on a worker thread: the project is read) whether the project at `target` may be
/// replaced; `poll_replace_check` asks once the answer is there.
pub(crate) fn ask_replace(app: &mut App, target: PathBuf, changed: bool) {
    let src = app.project_path.clone();
    let stem = app.files.save_as.name.clone();
    let (tx, rx) = mpsc::channel();
    let t = target.clone();
    let started = std::thread::Builder::new().name("rawdawg-replace-check".into()).spawn(move || {
        let answer = check_replace(src.as_deref(), &t)
            .map(|check| {
                let free = file_browser::alternative(&stem, &t);
                (check, free)
            })
            .map_err(|r| format!("It cannot be replaced: {r}"));
        let _ = tx.send(answer);
    });
    match started {
        Ok(_) => app.files.save_as.replace_job = Some((target, changed, rx)),
        Err(e) => app.files.save_as.refusal = Some((target, format!("Could not check it: {e}"))),
    }
}

/// The replace check's answer, once there: the question, or why it cannot be replaced.
fn poll_replace_check(st: &mut SaveAsState) {
    let Some((target, changed, rx)) = &st.replace_job else { return };
    let answer = match rx.try_recv() {
        Ok(a) => a,
        Err(mpsc::TryRecvError::Empty) => return,
        Err(mpsc::TryRecvError::Disconnected) => Err("The check stopped unexpectedly".into()),
    };
    let (target, changed) = (target.clone(), *changed);
    st.replace_job = None;
    match answer {
        Ok((check, free)) => {
            st.refusal = None;
            st.confirm = Some(Confirm { check, free, changed, focus: true, shown_at: None });
        }
        Err(r) => st.refusal = Some((target, r)),
    }
}

/// The main window while Save As is open in its own: dimmed, its controls out of reach, a
/// click on it (or **Show it**) brings Save As to the front.
pub(crate) fn main_window_waits(app: &mut App, ctx: &egui::Context) {
    let mut show = false;
    let mut cancel = false;
    // near the top: Save As opens centred, in front of the middle of the main window
    let id = egui::Id::unique("save-as-open");
    let area = egui::Modal::default_area(id).anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 72.0));
    let modal = egui::Modal::new(id).area(area).show(ctx, |ui| {
        ui.label("Save As is open in its own window.");
        ui.horizontal(|ui| {
            show = ui.button("Show it").clicked();
            // (not while it is writing: it finishes first)
            cancel = ui.add_enabled(app.files.save_job.is_none(), egui::Button::new("Cancel Save As")).clicked();
        });
    });
    if show || modal.backdrop_response.clicked() {
        ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Focus);
    }
    if cancel {
        app.cancel_file_dialog();
    }
}

fn fresh_escape(ui: &egui::Ui) -> bool {
    ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::Escape, pressed: true, repeat: false, .. })))
}

fn contents(app: &mut App, ui: &mut egui::Ui, class: egui::ViewportClass, just_opened: bool) -> Option<Action> {
    app.files.save_as.poll();
    poll_replace_check(&mut app.files.save_as);
    app.files.save_as.has_focus = class != egui::ViewportClass::EmbeddedWindow && ui.input(|i| i.focused);
    let own_window = class != egui::ViewportClass::EmbeddedWindow;
    // the window's close button and Escape cancel (embedded, the main window routes Escape)
    // (while a save runs, `show` drops whatever is asked here)
    let saving = app.files.save_job.is_some();
    if own_window && ui.input(|i| i.viewport().close_requested()) {
        return Some(Action::Cancel);
    }
    if own_window && fresh_escape(ui) {
        // Escape answers the replace question (no) before it closes the window
        if app.files.save_as.confirm.take().is_some() {
            return None;
        }
        // and the folder being named
        if app.files.save_as.new_folder.take().is_some() {
            return None;
        }
        return Some(Action::Cancel);
    }
    if app.files.save_as.busy() {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
    }
    let st = &mut app.files.save_as;
    let mut action = None;
    // while the replace question is open (or being prepared), the folder and name stay as they
    // are, and only the question takes input
    let browsing = !saving && st.confirm.is_none() && st.replace_job.is_none();
    egui::Panel::top("save-as-path").show(ui, |ui| ui.add_enabled_ui(browsing, |ui| path_bar(app, ui)));
    egui::Panel::bottom("save-as-name").show(ui, |ui| {
        if saving {
            ui.add_space(6.0);
            ui.label(egui::RichText::new(format!("Saving to {}…", app.files.save_job.as_ref().map(|j| j.target().display().to_string()).unwrap_or_default())).strong());
            ui.label(egui::RichText::new("Copying the project and checking it. This window closes when it is done.").color(theme::TEXT_SECONDARY));
            ui.add_space(6.0);
        } else if let Some(a) = if browsing { name_row(app, ui, just_opened) } else { confirm_row(app, ui) } {
            action = Some(a);
        }
    });
    egui::Panel::left("save-as-places").resizable(true).default_size(180.0).show(ui, |ui| ui.add_enabled_ui(browsing, |ui| places(app, ui)));
    egui::CentralPanel::default().show(ui, |ui| {
        if let Some(a) = ui.add_enabled_ui(browsing, |ui| list(app, ui, just_opened, browsing)).inner {
            action = Some(a);
        }
    });
    // a Save asked for while the name was being checked, now that it is: after this frame's input,
    // and only for the name and folder it was asked for (every edit of either drops it where it
    // happens: the name field, a pick in the list, "Use …", a move to another folder)
    let st = &mut app.files.save_as;
    if !browsing {
        st.save_when_checked = false;
    }
    if action.is_none() && st.save_when_checked && st.target().is_some() {
        st.save_when_checked = false;
        action = save_action(st);
    }
    action
}

fn path_bar(app: &mut App, ui: &mut egui::Ui) {
    let st = &mut app.files.save_as;
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let parent = st.dir.parent().map(Path::to_path_buf);
        if ui.add_enabled(parent.is_some(), egui::Button::new("Up")).on_hover_text("The folder this one is in").clicked()
            && let Some(p) = parent
        {
            st.go(p);
        }
        if ui.button("Refresh").clicked() {
            st.refresh();
        }
        ui.separator();
        let mut go = None;
        egui::ScrollArea::horizontal().id_salt("save-as-crumbs").max_width(ui.available_width() - 210.0).stick_to_right(true).show(ui, |ui| {
            ui.horizontal(|ui| {
                let crumbs: Vec<PathBuf> = st.dir.ancestors().map(Path::to_path_buf).collect();
                for (i, c) in crumbs.iter().rev().enumerate() {
                    if i > 0 {
                        ui.label(egui::RichText::new("›").color(theme::TEXT_SECONDARY));
                    }
                    if ui.add(egui::Button::new(file_browser::folder_label(c)).frame(false)).on_hover_text(c.display().to_string()).clicked() {
                        go = Some(c.clone());
                    }
                }
            });
        });
        if let Some(p) = go {
            st.go(p);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.checkbox(&mut st.show_hidden, "Show hidden");
            if ui.add_enabled(st.listing.as_ref().is_some_and(|l| l.error.is_none()), egui::Button::new("New folder")).on_hover_text("A folder in this one").clicked() {
                st.new_folder = Some("New folder".into());
                st.new_folder_error = None;
                st.focus_new_folder = true;
            }
        });
    });
    ui.add_space(2.0);
}

fn places(app: &mut App, ui: &mut egui::Ui) {
    let st = &mut app.files.save_as;
    egui::ScrollArea::vertical().id_salt("save-as-places-scroll").auto_shrink([false, false]).show(ui, |ui| {
        ui.add_space(4.0);
        if st.places.is_empty() && st.places_rx.is_some() {
            ui.label(egui::RichText::new("Looking for folders…").color(theme::TEXT_SECONDARY));
        }
        let mut go = None;
        for p in &st.places {
            let here = p.path == st.dir;
            if ui.add(egui::Button::selectable(here, egui::RichText::new(&p.label)).truncate()).on_hover_text(p.path.display().to_string()).clicked() {
                go = Some(p.path.clone());
            }
        }
        if let Some(p) = go {
            st.go(p);
        }
    });
}

fn modified_label(t: Option<std::time::SystemTime>) -> String {
    let Some(ms) = t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64) else { return String::new() };
    // UTC, day and minute: enough to tell versions apart (no time zone database here)
    let days = ms.div_euclid(86_400);
    let secs = ms.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", secs / 3600, secs % 3600 / 60)
}

/// Days since 1970-01-01 → (year, month, day) (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

pub(crate) fn new_folder_field_id() -> egui::Id {
    egui::Id::unique("save-as-new-folder")
}

/// Naming a new folder, above the list.
fn new_folder_row(st: &mut SaveAsState, ui: &mut egui::Ui) {
    let Some(mut name) = st.new_folder.clone() else { return };
    let mut create = false;
    ui.horizontal(|ui| {
        ui.label("New folder:");
        let field = ui.add(egui::TextEdit::singleline(&mut name).id(new_folder_field_id()).desired_width(260.0));
        if std::mem::take(&mut st.focus_new_folder) {
            field.request_focus();
            // the proposed name selected, so typing replaces it
            if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), field.id) {
                let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(name.chars().count()));
                state.cursor.set_char_range(Some(all));
                state.store(ui.ctx(), field.id);
            }
        }
        if field.changed() {
            st.new_folder_error = None;
        }
        create = ui.input(|i| i.key_pressed(egui::Key::Enter)) && (field.lost_focus() || field.has_focus());
        if ui.button("Create").clicked() {
            create = true;
        }
        if ui.button("Cancel").clicked() {
            st.new_folder = None;
        }
    });
    if st.new_folder.is_some() {
        st.new_folder = Some(name);
    }
    if create {
        st.create_folder();
    }
    if let Some(e) = &st.new_folder_error {
        ui.colored_label(theme::WARNING, e);
    }
    ui.separator();
}

/// Up and Down move through the list, Enter opens a folder (or saves onto a project),
/// Backspace goes up a folder: while no text field has the keyboard.
fn list_keys(st: &mut SaveAsState, ui: &egui::Ui) -> Option<Action> {
    if ui.memory(|m| m.focused().is_some()) || st.new_folder.is_some() || st.listing.is_none() {
        return None;
    }
    let (down, up, enter, back) =
        ui.input(|i| (i.key_pressed(egui::Key::ArrowDown), i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Backspace)));
    if down {
        st.move_selection(1);
    }
    if up {
        st.move_selection(-1);
    }
    if back && let Some(p) = st.dir.parent().map(Path::to_path_buf) {
        st.go(p);
        return None;
    }
    if enter {
        let selected = st.selected.clone().and_then(|s| st.visible().into_iter().find(|e| e.path == s));
        return match selected {
            Some(e) if e.kind == EntryKind::Folder => {
                st.go(e.path);
                None
            }
            _ => save_action(st),
        };
    }
    None
}

fn list(app: &mut App, ui: &mut egui::Ui, just_opened: bool, browsing: bool) -> Option<Action> {
    let entries = app.files.save_as.visible();
    let st = &mut app.files.save_as;
    new_folder_row(st, ui);
    // the list's keys only while browsing (not behind the replace question)
    let mut action = if just_opened || !browsing { None } else { list_keys(st, ui) };
    if let Some(err) = st.listing.as_ref().and_then(|l| l.error.clone()) {
        ui.colored_label(theme::WARNING, err);
        return action;
    }
    if st.listing.is_none() {
        ui.label(egui::RichText::new("Reading folder…").color(theme::TEXT_SECONDARY));
        return action;
    }
    if entries.is_empty() {
        ui.label(egui::RichText::new("This folder is empty").color(theme::TEXT_SECONDARY));
    }
    let mut go = None;
    let row_h = ui.spacing().interact_size.y;
    let width = ui.available_width();
    let kind_w = 70.0;
    let date_w = 130.0;
    let name_w = (width - kind_w - date_w - 16.0).max(120.0);
    let mut area = egui::ScrollArea::vertical().id_salt("save-as-list").auto_shrink([false, false]);
    if std::mem::take(&mut st.scroll_to_selected)
        && let Some(i) = st.selected.as_ref().and_then(|s| entries.iter().position(|e| &e.path == s))
    {
        // keep the selected row in view
        let pitch = row_h + ui.spacing().item_spacing.y;
        let (top, bottom) = (i as f32 * pitch, (i + 1) as f32 * pitch);
        if top < st.list_offset {
            area = area.vertical_scroll_offset(top);
        } else if bottom > st.list_offset + st.list_height {
            area = area.vertical_scroll_offset(bottom - st.list_height);
        }
    }
    let out = area.show_rows(ui, row_h, entries.len(), |ui, rows| {
        for e in &entries[rows] {
            ui.horizontal(|ui| {
                let selected = st.selected.as_ref() == Some(&e.path);
                let (kind, enabled) = match e.kind {
                    EntryKind::Folder => ("folder", true),
                    EntryKind::Project => ("project", true),
                    EntryKind::File => ("file", false),
                };
                let text = egui::RichText::new(&e.name).color(if enabled { theme::TEXT } else { theme::TEXT_SECONDARY });
                // the name at the left of its row (a grow atom takes the rest)
                let r = ui.add_enabled(enabled, egui::Button::selectable(selected, (text, egui::Atom::grow())).truncate().min_size(egui::vec2(name_w, row_h)));
                ui.add_sized([kind_w, row_h], egui::Label::new(egui::RichText::new(kind).color(theme::TEXT_SECONDARY)));
                ui.add_sized([date_w, row_h], egui::Label::new(egui::RichText::new(modified_label(e.modified)).color(theme::TEXT_SECONDARY))).on_hover_text("Last changed (UTC)");
                if r.clicked() {
                    st.pick(e);
                }
                if r.double_clicked() {
                    match e.kind {
                        EntryKind::Folder => go = Some(e.path.clone()),
                        EntryKind::Project => {
                            st.name = e.name.strip_suffix(".rawdawg").unwrap_or(&e.name).to_owned();
                            action = save_action(st);
                        }
                        EntryKind::File => {}
                    }
                }
            });
        }
    });
    st.list_offset = out.state.clamped_offset().y;
    st.list_height = out.inner_rect.height();
    if let Some(p) = go {
        st.go(p);
    }
    action
}

/// What Save does now: a new folder, or the question before replacing a project.
fn save_action(st: &mut SaveAsState) -> Option<Action> {
    match st.target().map(|i| i.state) {
        // still being checked: save once it is
        None => {
            st.save_when_checked = true;
            None
        }
        Some(TargetState::New(t)) => Some(Action::Save(t)),
        Some(TargetState::Project(t)) if st.refusal_for(&t).is_none() => Some(Action::AskReplace(t)),
        Some(_) => None,
    }
}

fn name_row(app: &mut App, ui: &mut egui::Ui, just_opened: bool) -> Option<Action> {
    let mut action = None;
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label("Name:");
        let field_id = name_field_id();
        let field = ui.add(egui::TextEdit::singleline(&mut app.files.save_as.name).id(field_id).hint_text("Song").desired_width(ui.available_width() - 90.0));
        ui.label(egui::RichText::new(".rawdawg").color(theme::TEXT_SECONDARY));
        if std::mem::take(&mut app.files.focus_field) {
            field.request_focus();
        }
        // an edit drops a Save still waiting for the old name's check (Enter below may ask again)
        if field.changed() {
            app.files.save_as.save_when_checked = false;
        }
        // Enter in the field saves (not on the frame the window opened)
        if !just_opened && ui.input(|i| i.key_pressed(egui::Key::Enter)) && (field.lost_focus() || field.has_focus()) {
            action = save_action(&mut app.files.save_as);
        }
    });
    let target = app.files.save_as.target();
    let checking_replace = app.files.save_as.replace_job.as_ref().map(|(t, ..)| file_browser::folder_label(t));
    match (&target, checking_replace) {
        (_, Some(name)) => {
            ui.label(egui::RichText::new(format!("Checking “{name}”…")).color(theme::TEXT_SECONDARY));
        }
        (None, None) => {
            ui.label(egui::RichText::new("Checking the name…").color(theme::TEXT_SECONDARY));
        }
        (Some(TargetInfo { state: TargetState::New(t), .. }), None) => {
            ui.label(egui::RichText::new(format!("Creates {}", t.display())).color(theme::TEXT_SECONDARY));
        }
        (Some(TargetInfo { state: TargetState::Project(t), free }), None) => {
            let why = app.files.save_as.refusal_for(t).map(str::to_owned);
            let line = match &why {
                Some(r) => format!("A project named “{}” is already here. {r}", file_browser::folder_label(t)),
                None => format!("A project named “{}” is already here: Save replaces it (you are asked first).", file_browser::folder_label(t)),
            };
            // its own line (wrapped), so the button below always fits
            ui.colored_label(theme::WARNING, line);
            if let Some(free) = free
                && ui.button(format!("Use “{}”", free.label)).clicked()
            {
                // the folder that was typed stays
                app.files.save_as.name = free.typed.clone();
                app.files.save_as.save_when_checked = false;
            }
        }
        (Some(TargetInfo { state: TargetState::Problem(p), .. }), None) => {
            ui.colored_label(theme::WARNING, p);
        }
    }
    if let Some(e) = &app.files.error {
        ui.colored_label(theme::ERROR, e);
    }
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Assets are copied; the current folder is left as is.").color(theme::TEXT_SECONDARY));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // while the name is checked, Save is taken and done once it is
            let can = match target.as_ref().map(|i| &i.state) {
                None => true,
                Some(TargetState::New(_)) => true,
                Some(TargetState::Project(t)) => app.files.save_as.refusal_for(t).is_none(),
                Some(TargetState::Problem(_)) => false,
            };
            if ui.add_enabled(can, egui::Button::new("Save")).clicked() {
                action = save_action(&mut app.files.save_as);
            }
            if ui.button("Cancel").clicked() {
                action = Some(Action::Cancel);
            }
        });
    });
    ui.add_space(4.0);
    action
}

/// The replace question, in place of the name row.
fn confirm_row(app: &mut App, ui: &mut egui::Ui) -> Option<Action> {
    let mut action = None;
    let st = &mut app.files.save_as;
    let c = st.confirm.as_mut()?;
    let target = c.check.target.clone();
    ui.add_space(6.0);
    ui.label(egui::RichText::new(format!("Replace “{}”?", file_browser::folder_label(&target))).strong().color(theme::WARNING));
    let plural = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    let mut facts = vec![format!("The project “{}”", c.check.name)];
    if let Some(ms) = c.check.saved_unix_ms {
        facts.push(format!("last saved {} (UTC)", modified_label(Some(std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms)))));
    }
    facts.push(plural(c.check.samples, "sample"));
    ui.label(facts.join(" · "));
    if c.check.unsaved_autosaves > 0 {
        ui.colored_label(theme::WARNING, format!("{} with work never saved into it go with it.", plural(c.check.unsaved_autosaves, "autosave")));
    }
    ui.label(format!("It goes to the {}; your project is saved in its place.", super::project_files::TRASH_NAME));
    if c.changed {
        ui.colored_label(theme::WARNING, "It changed while you were deciding: check again.");
    }
    let focus = std::mem::take(&mut c.focus);
    let free = c.free.clone();
    // Replace is ready a moment after the question appeared (see `REPLACE_READY_AFTER`)
    let now = ui.input(|i| i.time);
    let waited = now - *c.shown_at.get_or_insert(now);
    let ready = waited >= REPLACE_READY_AFTER;
    if !ready {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(REPLACE_READY_AFTER - waited));
    }
    ui.horizontal(|ui| {
        if ui.button(format!("Use “{}”", free.label)).clicked() {
            st.confirm = None;
            st.name = free.typed;
            st.save_when_checked = false;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // Replace is a deliberate act, once the question has been there to read: a pointer
            // click, Space pressed anew with the keyboard on Replace, or an accessibility
            // tool's click. Never Enter: it answers no, on Cancel (which has the keyboard when
            // the question appears) and on Replace alike (`clicked()` would count it as a click)
            let replace = ui.add_enabled(ready, egui::Button::new("Replace"));
            let (enter, space, by_tool) = ui.input(|i| {
                let space = i.events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::Space, pressed: true, repeat: false, .. }));
                (i.key_pressed(egui::Key::Enter), space, i.has_accesskit_action_request(replace.id, egui::accesskit::Action::Click))
            });
            let on_replace = ready && replace.has_focus();
            if on_replace && enter {
                st.confirm = None;
            } else if replace.clicked_by(egui::PointerButton::Primary) || (on_replace && space) || (ready && by_tool) {
                action = Some(Action::Replace);
            }
            let cancel = ui.button("Cancel");
            if focus {
                cancel.request_focus();
            }
            if cancel.clicked() {
                st.confirm = None;
            }
        });
    });
    ui.add_space(4.0);
    action
}

#[cfg(test)]
mod tests {
    #[test]
    fn modified_dates_read_as_calendar_days() {
        let t = |s: u64| Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(s));
        assert_eq!(super::modified_label(t(0)), "1970-01-01 00:00");
        assert_eq!(super::modified_label(t(951_782_400 + 3_600 + 120)), "2000-02-29 01:02");
        assert_eq!(super::modified_label(t(1_795_000_000)), "2026-11-18 11:06");
        assert_eq!(super::modified_label(None), "");
    }
}
