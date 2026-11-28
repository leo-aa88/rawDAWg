//! File › Save As in a window of its own (DATA-01, CORE-06; ADR 0009): an OS window (an egui
//! immediate viewport, drawn with the main window's frame) holding a folder browser, the
//! project name and what Save will do there. Where the backend cannot open windows, egui draws
//! the same contents in an embedded window instead.

use super::App;
use super::file_browser::{self, Entry, EntryKind, Lister, Listing, Place, TargetState};
use crate::theme;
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
    /// What Save does with the typed name in the shown folder (kept until either changes).
    target: Option<(PathBuf, String, TargetState)>,
    /// Where the window opens (centered on the main window; none where the system places it).
    pub position: Option<egui::Pos2>,
}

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
            position: None,
        }
    }
}

impl SaveAsState {
    /// Show `dir` (its contents arrive from a worker thread).
    pub fn go(&mut self, dir: PathBuf) {
        self.dir = dir.clone();
        self.selected = None;
        self.listing = None;
        self.target = None;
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
            self.listing = Some(l);
            self.target = None;
        }
        if let Some(rx) = &self.places_rx
            && let Ok(p) = rx.try_recv()
        {
            self.places = p;
            self.places_rx = None;
        }
    }

    /// What Save does with the typed name (a few file-system reads when name or folder change).
    pub fn target(&mut self) -> TargetState {
        match &self.target {
            Some((dir, name, t)) if *dir == self.dir && *name == self.name => t.clone(),
            _ => {
                let t = file_browser::target_state(&self.dir, &self.name);
                self.target = Some((self.dir.clone(), self.name.clone(), t.clone()));
                t
            }
        }
    }

    /// Still reading the folder or the sidebar.
    pub fn busy(&self) -> bool {
        self.lister.pending || self.places_rx.is_some()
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
        let dir = self.save_as_start_folder();
        let name = super::export::safe_file_name(&self.project.name);
        let recent = self.prefs.recent_projects.clone();
        let parent = self.project_path.as_ref().filter(|_| !self.is_never_saved()).and_then(|p| p.parent()).map(Path::to_path_buf);
        let st = &mut self.files.save_as;
        st.name = name;
        st.show_hidden = false;
        st.position = None;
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

    fn save_as_start_folder(&self) -> PathBuf {
        if let Some(parent) = self.project_path.as_ref().filter(|_| !self.is_never_saved()).and_then(|p| p.parent()) {
            return parent.to_path_buf();
        }
        directories::UserDirs::new()
            .and_then(|u| u.document_dir().map(Path::to_path_buf).or_else(|| Some(u.home_dir().to_path_buf())))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

/// What the window asks the app to do (done in the main window's pass, after drawing).
pub(crate) enum Action {
    Cancel,
    Save(PathBuf),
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
    let action = ctx.show_viewport_immediate(viewport_id(), builder, |ui, class| contents(app, ui, class, just_opened));
    match action {
        None => {}
        Some(Action::Cancel) => app.cancel_save_as(),
        Some(Action::Save(target)) => {
            app.save_project_as(target);
            if app.files.close_after_save && !app.history.is_dirty() {
                app.files.close_after_save = false;
                app.files.closing = true;
                ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
            } else if !app.history.is_dirty()
                && let Some(next) = app.files.open_after_save.take()
            {
                app.open_project_checked(next);
            }
        }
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
            cancel = ui.button("Cancel Save As").clicked();
        });
    });
    if show || modal.backdrop_response.clicked() {
        ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Focus);
    }
    if cancel {
        app.cancel_save_as();
    }
}

fn fresh_escape(ui: &egui::Ui) -> bool {
    ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::Escape, pressed: true, repeat: false, .. })))
}

fn contents(app: &mut App, ui: &mut egui::Ui, class: egui::ViewportClass, just_opened: bool) -> Option<Action> {
    app.files.save_as.poll();
    let own_window = class != egui::ViewportClass::EmbeddedWindow;
    // the window's close button and Escape cancel (embedded, the main window routes Escape)
    if own_window && (ui.input(|i| i.viewport().close_requested()) || fresh_escape(ui)) {
        return Some(Action::Cancel);
    }
    if app.files.save_as.busy() {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
    }
    let mut action = None;
    egui::Panel::top("save-as-path").show(ui, |ui| path_bar(app, ui));
    egui::Panel::bottom("save-as-name").show(ui, |ui| action = name_row(app, ui, just_opened));
    egui::Panel::left("save-as-places").resizable(true).default_size(180.0).show(ui, |ui| places(app, ui));
    egui::CentralPanel::default().show(ui, |ui| {
        if let Some(a) = list(app, ui) {
            action = Some(a);
        }
    });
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
        egui::ScrollArea::horizontal().id_salt("save-as-crumbs").max_width(ui.available_width() - 110.0).stick_to_right(true).show(ui, |ui| {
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

fn list(app: &mut App, ui: &mut egui::Ui) -> Option<Action> {
    let entries = app.files.save_as.visible();
    let st = &mut app.files.save_as;
    if let Some(err) = st.listing.as_ref().and_then(|l| l.error.clone()) {
        ui.colored_label(theme::WARNING, err);
        return None;
    }
    if st.listing.is_none() {
        ui.label(egui::RichText::new("Reading folder…").color(theme::TEXT_SECONDARY));
        return None;
    }
    if entries.is_empty() {
        ui.label(egui::RichText::new("This folder is empty").color(theme::TEXT_SECONDARY));
    }
    let mut action = None;
    let mut go = None;
    let row_h = ui.spacing().interact_size.y;
    let width = ui.available_width();
    let kind_w = 70.0;
    let date_w = 130.0;
    let name_w = (width - kind_w - date_w - 16.0).max(120.0);
    egui::ScrollArea::vertical().id_salt("save-as-list").auto_shrink([false, false]).show_rows(ui, row_h, entries.len(), |ui, rows| {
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
                    st.selected = Some(e.path.clone());
                    if e.kind == EntryKind::Project {
                        st.name = e.name.strip_suffix(".rawdawg").unwrap_or(&e.name).to_owned();
                    }
                }
                if r.double_clicked() {
                    match e.kind {
                        EntryKind::Folder => go = Some(e.path.clone()),
                        EntryKind::Project => {
                            st.name = e.name.strip_suffix(".rawdawg").unwrap_or(&e.name).to_owned();
                            if let TargetState::New(t) = st.target() {
                                action = Some(Action::Save(t));
                            }
                        }
                        EntryKind::File => {}
                    }
                }
            });
        }
    });
    if let Some(p) = go {
        st.go(p);
    }
    action
}

fn name_row(app: &mut App, ui: &mut egui::Ui, just_opened: bool) -> Option<Action> {
    let mut action = None;
    ui.add_space(6.0);
    let target = app.files.save_as.target();
    ui.horizontal(|ui| {
        ui.label("Name:");
        let field_id = name_field_id();
        let field = ui.add(egui::TextEdit::singleline(&mut app.files.save_as.name).id(field_id).hint_text("Song").desired_width(ui.available_width() - 90.0));
        ui.label(egui::RichText::new(".rawdawg").color(theme::TEXT_SECONDARY));
        if std::mem::take(&mut app.files.focus_field) {
            field.request_focus();
        }
        // Enter in the field saves (not on the frame the window opened)
        if !just_opened
            && ui.input(|i| i.key_pressed(egui::Key::Enter))
            && (field.lost_focus() || field.has_focus())
            && let TargetState::New(t) = &target
        {
            action = Some(Action::Save(t.clone()));
        }
    });
    let target = app.files.save_as.target();
    match &target {
        TargetState::New(t) => {
            ui.label(egui::RichText::new(format!("Creates {}", t.display())).color(theme::TEXT_SECONDARY));
        }
        TargetState::Project(t) => {
            ui.horizontal(|ui| {
                ui.colored_label(theme::WARNING, format!("A project named “{}” is already here.", file_browser::folder_label(t)));
                let stem = app.files.save_as.name.clone();
                let free = file_browser::free_name(t.parent().unwrap_or(&app.files.save_as.dir), &stem);
                if ui.button(format!("Use “{free}”")).clicked() {
                    app.files.save_as.name = free;
                }
            });
        }
        TargetState::Problem(p) => {
            ui.colored_label(theme::WARNING, p);
        }
    }
    if let Some(e) = &app.files.error {
        ui.colored_label(theme::ERROR, e);
    }
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Assets are copied; the current folder is left as is.").color(theme::TEXT_SECONDARY));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let save = matches!(target, TargetState::New(_));
            if ui.add_enabled(save, egui::Button::new("Save")).clicked()
                && let TargetState::New(t) = &target
            {
                action = Some(Action::Save(t.clone()));
            }
            if ui.button("Cancel").clicked() {
                action = Some(Action::Cancel);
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
