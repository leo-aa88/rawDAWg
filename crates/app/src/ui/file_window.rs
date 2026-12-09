//! What the Save As and Open windows share (DATA-01, CORE-06; ADR 0009, ADR 0013): the folder
//! browser's state and drawing (path bar, places, list, list keys), how each window is built as
//! an OS window of its own, the main window's wait for it, and the rule for a question's
//! answers (a deliberate act, a moment after the question appeared).

use super::file_browser::{self, Entry, EntryKind, Lister, Listing, Place};
use crate::theme;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// Both windows' size when they open.
pub(crate) const SIZE: egui::Vec2 = egui::vec2(760.0, 480.0);

/// Where a file window starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StartAt {
    /// This folder; with `then_documents`, the user's documents folder if it cannot be read (a
    /// remembered folder that is gone).
    Folder { dir: PathBuf, then_documents: bool },
    /// The user's documents folder.
    Documents,
}

/// What finds the user's documents folder (`file_browser::documents_folder`; tests hold it on a
/// gate). On Ubuntu it reads the desktop's folder settings from disk: never on the UI thread.
pub(crate) type DocumentsFn = std::sync::Arc<dyn Fn() -> PathBuf + Send + Sync>;

/// The folder browser of a file window: the folder shown, what it holds, the sidebar's places
/// and the selection.
pub(crate) struct Browser {
    /// The folder shown.
    pub dir: PathBuf,
    /// The shown folder's contents, once read.
    pub listing: Option<Listing>,
    pub lister: Lister,
    pub places: Vec<Place>,
    places_rx: Option<mpsc::Receiver<Vec<Place>>>,
    pub selected: Option<PathBuf>,
    pub show_hidden: bool,
    /// Go to the documents folder when the folder the window started in cannot be read (a
    /// remembered folder that is gone).
    documents_fallback: bool,
    /// The documents folder being looked up (on a worker thread) as the folder to show; while it
    /// is, no folder is shown (`starting`). A move by the user before it answers drops it.
    documents_rx: Option<mpsc::Receiver<PathBuf>>,
    pub documents: DocumentsFn,
    /// Bring the selected row into view (after moving the selection with the keys).
    pub scroll_to_selected: bool,
    /// The list's scroll position and visible height last frame.
    list_offset: f32,
    list_height: f32,
    /// Where the window opens (centered on the main window; none where the system places it).
    pub position: Option<egui::Pos2>,
    /// The window had the keyboard last frame.
    pub has_focus: bool,
    /// The browser went to a folder (or read this one again) since `take_moved`: what its
    /// window worked out for the folder it left is not wanted any more.
    moved: bool,
}

impl Default for Browser {
    fn default() -> Self {
        Self {
            dir: PathBuf::new(),
            listing: None,
            lister: Lister::new(std::sync::Arc::new(file_browser::list_dir)),
            places: Vec::new(),
            places_rx: None,
            selected: None,
            show_hidden: false,
            documents_fallback: false,
            documents_rx: None,
            documents: std::sync::Arc::new(file_browser::documents_folder),
            scroll_to_selected: false,
            list_offset: 0.0,
            list_height: 0.0,
            position: None,
            has_focus: false,
            moved: false,
        }
    }
}

impl Browser {
    /// A browser whose folders are read by `list` (the Open window's reads each project's id).
    pub fn listing_with(list: file_browser::ListFn) -> Self {
        Self { lister: Lister::new(list), ..Self::default() }
    }

    /// Show `dir` (its contents arrive from a worker thread).
    pub fn go(&mut self, dir: PathBuf) {
        // (the user went somewhere: the documents folder looked up to start in is not wanted)
        self.documents_rx = None;
        self.moved = true;
        self.dir = dir.clone();
        self.selected = None;
        self.list_offset = 0.0;
        self.listing = None;
        self.lister.request(dir);
    }

    /// Read the shown folder again.
    pub fn refresh(&mut self) {
        if self.starting() {
            return;
        }
        let dir = self.dir.clone();
        let selected = self.selected.take();
        self.go(dir);
        self.selected = selected;
    }

    /// Whether the browser went to a folder (or read its folder again) since the last call.
    pub fn take_moved(&mut self) -> bool {
        std::mem::take(&mut self.moved)
    }

    /// A window opens on `dir`: nothing selected, hidden entries not shown, the sidebar's places
    /// looked for on a thread (`recent` projects' folders and the open project's among them).
    pub fn start(&mut self, at: StartAt, recent: Vec<PathBuf>, project_parent: Option<PathBuf>) {
        self.show_hidden = false;
        self.position = None;
        self.has_focus = false;
        match at {
            StartAt::Folder { dir, then_documents } => {
                self.go(dir);
                self.documents_fallback = then_documents;
            }
            StartAt::Documents => {
                self.documents_fallback = false;
                self.go_to_documents();
            }
        }
        let (tx, rx) = mpsc::channel();
        let started = std::thread::Builder::new().name("rawdawg-places".into()).spawn(move || {
            let _ = tx.send(file_browser::places(&recent, project_parent.as_deref()));
        });
        // (a thread that cannot be started: the sidebar keeps the places it has, and nothing waits)
        self.places_rx = started.is_ok().then_some(rx);
    }

    /// Show the documents folder once it is found (on a worker thread); no folder meanwhile.
    fn go_to_documents(&mut self) {
        self.moved = true;
        self.dir = PathBuf::new();
        self.selected = None;
        self.list_offset = 0.0;
        self.listing = None;
        self.lister.forget();
        let (tx, rx) = mpsc::channel();
        let documents = self.documents.clone();
        let started = std::thread::Builder::new().name("rawdawg-documents".into()).spawn(move || {
            let _ = tx.send(documents());
        });
        match started {
            Ok(_) => self.documents_rx = Some(rx),
            // (no thread: the folder rawDAWg was started from, which needs no disk read)
            Err(_) => self.go(std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
        }
    }

    /// The folder to show is still being looked up (the documents folder): nothing is shown,
    /// and nothing may be done in "this folder" yet.
    pub fn starting(&self) -> bool {
        self.documents_rx.is_some()
    }

    /// Take what the worker threads answered. Whether the shown folder's contents arrived.
    pub fn poll(&mut self) -> bool {
        let mut arrived = false;
        if let Some(l) = self.lister.poll() {
            let unreadable = l.error.is_some();
            self.listing = Some(l);
            arrived = true;
            if std::mem::take(&mut self.documents_fallback) && unreadable {
                self.go_to_documents();
            }
        }
        match self.documents_rx.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(dir)) => self.go(dir),
            // its thread ended without answering: the folder rawDAWg was started from
            Some(Err(mpsc::TryRecvError::Disconnected)) => self.go(std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
            Some(Err(mpsc::TryRecvError::Empty)) | None => {}
        }
        match self.places_rx.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(p)) => {
                self.places = p;
                self.places_rx = None;
            }
            // its thread ended without answering: nothing more comes, and nothing waits for it
            Some(Err(mpsc::TryRecvError::Disconnected)) => self.places_rx = None,
            Some(Err(mpsc::TryRecvError::Empty)) | None => {}
        }
        arrived
    }

    /// Still reading the folder or the sidebar.
    pub fn busy(&self) -> bool {
        self.lister.pending || self.places_rx.is_some() || self.documents_rx.is_some()
    }

    /// Which of the browser's worker threads are still out (tests name it when one never answers).
    #[cfg(test)]
    pub fn busy_with(&self) -> String {
        format!("listing {}, places {}, documents {}", self.lister.pending, self.places_rx.is_some(), self.documents_rx.is_some())
    }

    /// The entries the list shows.
    pub fn visible(&self) -> Vec<Entry> {
        self.listing.iter().flat_map(|l| l.entries.iter()).filter(|e| self.show_hidden || !e.hidden).cloned().collect()
    }

    /// The selected entry, if the list shows it.
    pub fn selected_entry(&self) -> Option<Entry> {
        let selected = self.selected.as_ref()?;
        self.visible().into_iter().find(|e| &e.path == selected)
    }

    /// Move the selection by `step` rows (folders and projects; files are not picked). The entry
    /// now selected.
    fn move_selection(&mut self, step: i32) -> Option<Entry> {
        let rows: Vec<Entry> = self.visible().into_iter().filter(|e| e.kind != EntryKind::File).collect();
        if rows.is_empty() {
            return None;
        }
        let at = self.selected.as_ref().and_then(|s| rows.iter().position(|e| &e.path == s));
        let next = match at {
            None if step > 0 => 0,
            None => rows.len() - 1,
            Some(i) => (i as i32 + step).clamp(0, rows.len() as i32 - 1) as usize,
        };
        self.selected = Some(rows[next].path.clone());
        self.scroll_to_selected = true;
        Some(rows[next].clone())
    }
}

/// What the user did in the list (the window decides what a pick or a confirmation means).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ListEvent {
    /// An entry was selected: a click on it, or the selection moved onto it with the keys.
    Picked(Entry),
    /// A project was double-clicked.
    Activated(Entry),
    /// Enter in the list, not on a folder (Enter on a folder goes into it).
    Confirm,
}

/// A project folder's name without its suffix (`Song.rawdawg` → `Song`).
pub(crate) fn project_stem(name: &str) -> &str {
    name.strip_suffix(".rawdawg").unwrap_or(name)
}

/// The window's builder: an OS window of its own, a dialog centred on the main window. egui
/// cannot make the main window its owner, and window managers may stack the main window over it
/// (and refuse the app's request to raise it): while rawDAWg is the active app the window stays
/// above its windows; while another app is used, it is an ordinary window.
pub(crate) fn viewport_builder(ctx: &egui::Context, title: &str, browser: &mut Browser, just_opened: bool) -> egui::ViewportBuilder {
    if just_opened && browser.position.is_none() {
        // centered on the main window where the system lets us place windows
        browser.position = ctx.input(|i| i.viewport().outer_rect).map(|r| (r.center() - SIZE / 2.0).max(r.min));
    }
    let mut builder = egui::ViewportBuilder::default()
        .with_title(title)
        .with_app_id("rawdawg")
        .with_inner_size(SIZE)
        .with_min_inner_size([520.0, 340.0])
        .with_resizable(true)
        .with_taskbar(false)
        .with_window_type(egui::X11WindowType::Dialog);
    if let Some(p) = browser.position {
        builder = builder.with_position(p);
    }
    let active = ctx.input(|i| i.focused) || browser.has_focus;
    builder.with_window_level(if active { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal })
}

/// What the user asked of the main window's wait layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitAnswer {
    None,
    /// Bring the file window to the front (the button, or a click on the dimmed main window).
    Show,
    Cancel,
}

/// The main window while a file window is open in its own: dimmed, its controls out of reach;
/// **Show it** or a click on it asks for the window, the other button gives the window up.
pub(crate) fn main_window_waits(ctx: &egui::Context, id: egui::Id, line: &str, cancel_label: &str, can_cancel: bool) -> WaitAnswer {
    let mut show = false;
    let mut cancel = false;
    let mut buttons = Vec::new();
    // near the top: the file window opens centred, in front of the middle of the main window
    let area = egui::Modal::default_area(id).anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 72.0));
    let modal = egui::Modal::new(id).area(area).show(ctx, |ui| {
        ui.label(line);
        ui.horizontal(|ui| {
            let s = ui.button("Show it");
            let c = ui.add_enabled(can_cancel, egui::Button::new(cancel_label));
            (show, cancel) = (s.clicked(), c.clicked());
            buttons = vec![s.id, c.id];
        });
    });
    // (the only widgets of the main window an accessibility tool may act on meanwhile)
    ctx.data_mut(|d| d.insert_temp(wait_box_buttons_id(), buttons));
    if cancel {
        WaitAnswer::Cancel
    } else if show || modal.backdrop_response.clicked() {
        WaitAnswer::Show
    } else {
        WaitAnswer::None
    }
}

fn wait_box_buttons_id() -> egui::Id {
    egui::Id::unique("rawdawg-wait-box-buttons")
}

/// Drop from this frame's main-window input every accessibility action (an AccessKit click,
/// focus, value change: a screen reader's or a switch control's) but those for the wait box's
/// own buttons (as last drawn). egui keeps the pointer and the keyboard focus from the widgets
/// behind a modal layer, but delivers these actions to any enabled widget: while a file window
/// holds the main window, the widgets behind the wait box would still act (the playlist's
/// Delete removing the selected clips). Call with the main window's context, while it waits.
pub(crate) fn drop_background_accesskit_actions(ctx: &egui::Context) {
    // (read before the input lock: egui's memory and input share the context lock)
    let keep = wait_box_nodes(ctx);
    ctx.input_mut(|i| keep_only(&keep, &mut i.events));
}

/// While a file window holds the main window, its keys reach nothing behind the wait box: egui
/// gives no widget there the focus anew, but one that had it when the window opened (a rename
/// field, when Ctrl+S in it opened Save As; it keeps it until the wait box is first drawn,
/// `wait_box_takes_the_keyboard`, as the next frame begins), or that an AccessKit Focus reached as the frame began (egui
/// applies those before the frame's logic), would still read them. So every key,
/// typed text and clipboard event is dropped from the main window's input but Escape (the
/// window's Cancel); while one of the wait box's own buttons has the keyboard, its keys are
/// left alone. (Tab still moves the keyboard into the wait box: egui takes it as the frame
/// begins, before this runs.) Call with the main window's context, before anything
/// reads this frame's keys.
pub(crate) fn keep_keys_for_the_wait_box(ctx: &egui::Context) {
    let keep = wait_box_ids(ctx);
    if ctx.memory(|m| m.focused().is_some_and(|f| keep.contains(&f))) {
        return;
    }
    ctx.input_mut(|i| {
        i.events.retain(|e| match e {
            egui::Event::Key { key: egui::Key::Escape, .. } => true,
            egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Copy | egui::Event::Cut | egui::Event::Ime(_) => false,
            _ => true,
        })
    });
}

/// While a file window holds the main window, its wait box owns the main window's keyboard: at
/// the start of every held frame, before anything is drawn, any other widget there that has it
/// gives it up (one that had it when the window opened, one an AccessKit Focus reached as the
/// frame began). egui moves the keyboard with Tab only from a widget that can take input, and
/// none behind the modal layer can: with nothing holding it, Tab gives it to the box's first
/// button. (Taken later in the frame it would come too late: Tab has then already passed the
/// keyboard on.) No widget behind the box asks for the keyboard by itself while it is up (the
/// playlist's track rename and the graph's node search ask once, or only while the main window
/// takes keys). A draft in a field that gives it up waits (`App::suspended_fields`). Call with
/// the main window's context.
pub(crate) fn wait_box_takes_the_keyboard(ctx: &egui::Context) {
    // (read before the memory lock: egui's memory and data share the context lock)
    let keep = wait_box_ids(ctx);
    ctx.memory_mut(|m| {
        if let Some(focused) = m.focused()
            && !keep.contains(&focused)
        {
            m.surrender_focus(focused);
        }
    });
}

fn wait_box_ids(ctx: &egui::Context) -> Vec<egui::Id> {
    ctx.data(|d| d.get_temp::<Vec<egui::Id>>(wait_box_buttons_id())).unwrap_or_default()
}

fn wait_box_nodes(ctx: &egui::Context) -> Vec<egui::accesskit::NodeId> {
    wait_box_ids(ctx).iter().map(|id| id.accesskit_id()).collect()
}

fn keep_only(keep: &[egui::accesskit::NodeId], events: &mut Vec<egui::Event>) {
    events.retain(|e| !matches!(e, egui::Event::AccessKitActionRequest(r) if !keep.contains(&r.target_node)));
}

/// Escape pressed anew this frame (not the repeats of a held key).
pub(crate) fn fresh_escape(ui: &egui::Ui) -> bool {
    fresh_key(ui, egui::Key::Escape)
}

/// `key` pressed anew this frame (not the repeats of a held key).
pub(crate) fn fresh_key(ui: &egui::Ui, key: egui::Key) -> bool {
    ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: k, pressed: true, repeat: false, .. } if *k == key)))
}

/// Whether a widget has the keyboard as the window's frame begins (ask before drawing): this
/// frame's keys are that widget's. A text field gives the keyboard up on Enter, so by the time
/// the list is drawn nothing has it, and the list would take the same Enter for itself.
pub(crate) fn keyboard_taken(ui: &egui::Ui) -> bool {
    ui.memory(|m| m.focused().is_some())
}

/// How long a question is shown before its answers (other than Cancel) take a click. A question
/// is drawn where the button that asked it was, so the second click of a double click on that
/// button (a habit, a bouncing button) would otherwise answer a question nobody has read.
/// Longer than a double click.
pub(crate) const QUESTION_READY_AFTER: f64 = 0.7;

/// Whether a question first drawn at `shown_at` (set here, on the window's clock, the first time)
/// has been there long enough for its answers to count. Asks for the frame that makes it so.
pub(crate) fn question_ready(ui: &egui::Ui, shown_at: &mut Option<f64>) -> bool {
    let now = ui.input(|i| i.time);
    let waited = now - *shown_at.get_or_insert(now);
    let ready = waited >= QUESTION_READY_AFTER;
    if !ready {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(QUESTION_READY_AFTER - waited));
    }
    ready
}

/// What was done to a question's answer button this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answered {
    No,
    /// A deliberate act on the button, once the question has been there to read: a pointer
    /// click, Space pressed anew with the keyboard on it, or an accessibility tool's click.
    Chosen,
    /// Enter with the keyboard on the button: never a yes (it answers no, as on Cancel).
    Declined,
}

/// Tell how `button` (drawn with `add_enabled(ready, …)`) was answered. `Response::clicked()`
/// would count Enter on it as a click, so the three ways of choosing are told apart here.
pub(crate) fn answered(ui: &egui::Ui, button: &egui::Response, ready: bool) -> Answered {
    let (enter, space, by_tool) = ui.input(|i| {
        let space = i.events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::Space, pressed: true, repeat: false, .. }));
        (i.key_pressed(egui::Key::Enter), space, i.has_accesskit_action_request(button.id, egui::accesskit::Action::Click))
    });
    let on_it = ready && button.has_focus();
    if on_it && enter {
        Answered::Declined
    } else if button.clicked_by(egui::PointerButton::Primary) || (on_it && space) || (ready && by_tool) {
        Answered::Chosen
    } else {
        Answered::No
    }
}

/// The bar above the list: Up, Refresh, the path as crumbs, and at the right **Show hidden**
/// followed by what `extras` adds. `right_room` is the width kept for the right side.
pub(crate) fn path_bar(browser: &mut Browser, ui: &mut egui::Ui, salt: &str, right_room: f32, extras: impl FnOnce(&mut egui::Ui, &Browser)) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let parent = browser.dir.parent().map(Path::to_path_buf);
        if ui.add_enabled(parent.is_some(), egui::Button::new("Up")).on_hover_text("The folder this one is in").clicked()
            && let Some(p) = parent
        {
            browser.go(p);
        }
        if ui.button("Refresh").clicked() {
            browser.refresh();
        }
        ui.separator();
        let mut go = None;
        egui::ScrollArea::horizontal().id_salt(format!("{salt}-crumbs")).max_width(ui.available_width() - right_room).stick_to_right(true).show(ui, |ui| {
            ui.horizontal(|ui| {
                let crumbs: Vec<PathBuf> = browser.dir.ancestors().map(Path::to_path_buf).collect();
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
            browser.go(p);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.checkbox(&mut browser.show_hidden, "Show hidden");
            extras(ui, browser);
        });
    });
    ui.add_space(2.0);
}

/// The sidebar's places (the caller draws what it adds above them inside the same scroll area).
pub(crate) fn places(browser: &mut Browser, ui: &mut egui::Ui) {
    if browser.places.is_empty() && browser.places_rx.is_some() {
        ui.label(egui::RichText::new("Looking for folders…").color(theme::TEXT_SECONDARY));
    }
    let mut go = None;
    for p in &browser.places {
        let here = p.path == browser.dir;
        if ui.add(egui::Button::selectable(here, egui::RichText::new(&p.label)).truncate()).on_hover_text(p.path.display().to_string()).clicked() {
            go = Some(p.path.clone());
        }
    }
    if let Some(p) = go {
        browser.go(p);
    }
}

pub(crate) fn modified_label(t: Option<std::time::SystemTime>) -> String {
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

/// Up and Down move through the list, Enter opens a folder (or confirms), Backspace goes up a
/// folder: while no text field has the keyboard. Enter counts when pressed anew, not while it
/// is held: its repeats would walk into folder after folder, or ask a question, take its "no"
/// and ask it again.
fn list_keys(browser: &mut Browser, ui: &egui::Ui, events: &mut Vec<ListEvent>) {
    if ui.memory(|m| m.focused().is_some()) || browser.listing.is_none() {
        return;
    }
    let (down, up, back) = ui.input(|i| (i.key_pressed(egui::Key::ArrowDown), i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::Backspace)));
    let enter = fresh_key(ui, egui::Key::Enter);
    if down && let Some(e) = browser.move_selection(1) {
        events.push(ListEvent::Picked(e));
    }
    if up && let Some(e) = browser.move_selection(-1) {
        events.push(ListEvent::Picked(e));
    }
    if back && let Some(p) = browser.dir.parent().map(Path::to_path_buf) {
        browser.go(p);
        return;
    }
    if enter {
        match browser.selected_entry() {
            Some(e) if e.kind == EntryKind::Folder => browser.go(e.path),
            _ => events.push(ListEvent::Confirm),
        }
    }
}

/// The shown folder's list: folders and projects take clicks, files are listed greyed. `keys`:
/// the list's keys work this frame (not on the frame the window opened, nor behind a question
/// or a row above the list that takes the keyboard, nor when a widget had the keyboard as the
/// frame began: `keyboard_taken`).
pub(crate) fn list(browser: &mut Browser, ui: &mut egui::Ui, salt: &str, keys: bool) -> Vec<ListEvent> {
    let entries = browser.visible();
    let mut events = Vec::new();
    if keys {
        list_keys(browser, ui, &mut events);
    }
    if let Some(err) = browser.listing.as_ref().and_then(|l| l.error.clone()) {
        ui.colored_label(theme::WARNING, err);
        return events;
    }
    if browser.listing.is_none() {
        ui.label(egui::RichText::new("Reading folder…").color(theme::TEXT_SECONDARY));
        return events;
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
    let mut area = egui::ScrollArea::vertical().id_salt(format!("{salt}-list")).auto_shrink([false, false]);
    if std::mem::take(&mut browser.scroll_to_selected)
        && let Some(i) = browser.selected.as_ref().and_then(|s| entries.iter().position(|e| &e.path == s))
    {
        // keep the selected row in view
        let pitch = row_h + ui.spacing().item_spacing.y;
        let (top, bottom) = (i as f32 * pitch, (i + 1) as f32 * pitch);
        if top < browser.list_offset {
            area = area.vertical_scroll_offset(top);
        } else if bottom > browser.list_offset + browser.list_height {
            area = area.vertical_scroll_offset(bottom - browser.list_height);
        }
    }
    let out = area.show_rows(ui, row_h, entries.len(), |ui, rows| {
        for e in &entries[rows] {
            ui.horizontal(|ui| {
                let selected = browser.selected.as_ref() == Some(&e.path);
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
                    browser.selected = Some(e.path.clone());
                    events.push(ListEvent::Picked(e.clone()));
                }
                if r.double_clicked() {
                    match e.kind {
                        EntryKind::Folder => go = Some(e.path.clone()),
                        EntryKind::Project => events.push(ListEvent::Activated(e.clone())),
                        EntryKind::File => {}
                    }
                }
            });
        }
    });
    browser.list_offset = out.state.clamped_offset().y;
    browser.list_height = out.inner_rect.height();
    if let Some(p) = go {
        browser.go(p);
    }
    events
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

    #[test]
    fn a_sidebar_lookup_that_ends_without_answering_is_not_waited_for() {
        let mut b = super::Browser::default();
        let (tx, rx) = std::sync::mpsc::channel();
        b.places_rx = Some(rx);
        assert!(b.busy());
        b.poll();
        assert!(b.busy(), "still looking");
        drop(tx);
        b.poll();
        assert!(!b.busy(), "its thread is gone: nothing more comes");
    }
}
