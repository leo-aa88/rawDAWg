//! The Arp strip (CORE-09, ADR 0018): the channel arpeggiator's six controls on one row at the
//! top of every instrument view. Each is a parameter control like the synth's: live while it
//! moves, one undo step per gesture, and a right-click menu with reset, MIDI learn and
//! automation. A channel has no arpeggiator until the strip's first change, which creates it in
//! that change's undo step; until then the strip shows the defaults, off.

use super::{App, EngineCommand};
use crate::theme;
use rawdawg_audio_engine::arp::Arp;
use rawdawg_dsp::processor::Processor;
use rawdawg_project::{Command, Instance};
use rawdawg_types::arp::{self, ArpSettings, DESCRIPTORS};
use rawdawg_types::{ChannelId, InstanceId, ParamDescriptor, ParamId};

#[derive(Default)]
pub(crate) struct ArpStripState {
    /// A gesture under way on an arpeggiator: its instance and its settings before the gesture.
    gesture: Option<(InstanceId, ArpSettings)>,
    /// A gesture on a channel that has no arpeggiator yet: the settings it moves (shown on the
    /// strip), created with them when the gesture ends, in one undo step.
    pending: Option<(ChannelId, ArpSettings)>,
}

/// The controls' tooltips, in the descriptors' order.
const TIPS: [&str; 6] = [
    "Switch the arpeggiator on: the keys you hold play one after another, in time with the song",
    "In what order the held keys play. Up-down and Down-up turn at the ends; As played follows the order you pressed them; Random picks; Chord repeats them all together",
    "How long each step lasts: 1/16 is four steps a beat. T = triplet, D = dotted",
    "How many octaves the pattern climbs before it starts over",
    "How long each note lasts, as a share of its step",
    "Keep playing after you let go of the keys, until you play a new chord (Escape stops it)",
];

/// The channel's arpeggiator instance, if it has one.
pub(crate) fn instance(app: &App, channel: ChannelId) -> Option<InstanceId> {
    app.project.channel(channel)?.arpeggiator.as_ref().map(|a| a.id)
}

/// The settings stored in the project for an arpeggiator (its defaults where it holds none).
fn stored(app: &App, instance: InstanceId) -> Option<ArpSettings> {
    let a = app.project.arpeggiator_channel(instance)?.arpeggiator.as_deref()?;
    Some(if a.state.is_null() { ArpSettings::default() } else { serde_json::from_value(a.state.clone()).unwrap_or_default() })
}

/// Make the arpeggiator's controls from the project when there are none, as an instrument's
/// panel makes its mirror (MIDI learn and automation read them). Returns whether they exist.
pub(crate) fn ensure_mirror(app: &mut App, instance: InstanceId) -> bool {
    if app.other_mirrors.contains_key(&instance) {
        return true;
    }
    let Some(settings) = stored(app, instance) else { return false };
    app.other_mirrors.insert(instance, Box::new(Arp::new(settings)));
    true
}

fn read(m: &dyn Processor) -> ArpSettings {
    let mut s = ArpSettings::default();
    for d in &DESCRIPTORS {
        if let Some(v) = m.param(d.id) {
            s.set_normalized(d.id.0, v);
        }
    }
    s
}

/// What the strip shows for `channel`: the settings a gesture moves, the controls' live
/// settings, the project's, or (no arpeggiator) the defaults.
pub(crate) fn settings(app: &App, channel: ChannelId) -> ArpSettings {
    if let Some((c, s)) = app.arp_strip.pending
        && c == channel
    {
        return s;
    }
    let Some(id) = instance(app, channel) else { return ArpSettings::default() };
    match app.other_mirrors.get(&id) {
        Some(m) => read(m.as_ref()),
        None => stored(app, id).unwrap_or_default(),
    }
}

/// Whether the channel's arpeggiator is on (the rack's ARP badge).
pub(crate) fn is_on(app: &App, channel: ChannelId) -> bool {
    instance(app, channel).is_some() && settings(app, channel).on
}

/// One of the strip's controls; returns its response and the (possibly changed) normalized value.
fn control(ui: &mut egui::Ui, channel: ChannelId, d: &ParamDescriptor, n: f32, name: &str) -> (egui::Response, f32) {
    match d.id.0 {
        arp::P_ON | arp::P_LATCH => {
            let mut b = n >= 0.5;
            let r = ui.toggle_value(&mut b, d.name);
            r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, b, name));
            (r, if b { 1.0 } else { 0.0 })
        }
        arp::P_MODE | arp::P_RATE => {
            ui.label(egui::RichText::new(d.name).color(theme::TEXT_SECONDARY));
            let labels: Vec<String> = d.labels.unwrap_or_default().iter().map(|l| (*l).to_owned()).collect();
            let (r, v) = rawdawg_ui::params::step_combo(ui, ("arp", d.id.0, channel), d, &labels, n);
            let shown = labels.get(d.to_physical(v).max(0.0) as usize).cloned().unwrap_or_default();
            r.widget_info(|| {
                let mut info = egui::WidgetInfo::labeled(egui::Role::ComboBox, true, name);
                info.current_text_value = Some(shown.clone());
                info
            });
            (r, v)
        }
        arp::P_OCTAVES => {
            ui.label(egui::RichText::new(d.name).color(theme::TEXT_SECONDARY));
            let (r, v) = rawdawg_ui::params::step_slider(ui, d, n);
            r.widget_info(|| egui::WidgetInfo::slider(true, d.to_physical(v) + f64::from(d.display_offset), name));
            (r, v)
        }
        _ => {
            ui.label(egui::RichText::new(d.name).color(theme::TEXT_SECONDARY));
            let mut v = n;
            let r = ui.add(rawdawg_ui::params::slider(ui, &mut v, 0.0..=1.0).show_value(false));
            r.widget_info(|| egui::WidgetInfo::slider(true, f64::from(v), name));
            ui.label(egui::RichText::new(d.format(v)).monospace().color(theme::TEXT_SECONDARY));
            (r, v)
        }
    }
}

/// What a control's right-click menu asked for.
enum MenuChoice {
    Reset(u32),
    Learn(u32),
    Unmap(u32),
    Clip(u32),
    PatternCurve(u32),
}

/// The strip for `channel_id`, on one row.
pub(crate) fn show(app: &mut App, ui: &mut egui::Ui, channel_id: ChannelId) {
    let existing = instance(app, channel_id);
    if let Some(id) = existing {
        ensure_mirror(app, id);
    }
    let current = settings(app, channel_id);
    let idle = app.arp_strip.gesture.is_none() && app.arp_strip.pending.is_none();
    let mut edits: Vec<(u32, f32, bool, bool)> = Vec::new();
    let mut choice: Option<MenuChoice> = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("Arp").strong())
            .on_hover_text("The channel's arpeggiator: it plays the keys you hold one after another, for every instrument. Right-click a control for MIDI learn and automation");
        for (i, d) in DESCRIPTORS.iter().enumerate() {
            let n = current.normalized(d.id.0).unwrap_or(d.default_normalized);
            let name = format!("Arp {}", d.name);
            let (resp, v) = control(ui, channel_id, d, n, &name);
            let resp = resp.on_hover_text(TIPS[i]);
            let mapped = existing.and_then(|id| app.midi_mapping_for(id, d.id.0)).map(|m| m.cc);
            let learning = existing.is_some_and(|id| app.midi_learn.as_ref().is_some_and(|t| t.instance_id == id && t.param_id == d.id.0));
            let resp = rawdawg_ui::params::context_menu(&resp, |ui| {
                if ui.button("Reset to default").clicked() {
                    choice = Some(MenuChoice::Reset(d.id.0));
                    ui.close();
                }
                ui.separator();
                if ui.button("MIDI learn (then move a controller)").clicked() {
                    choice = Some(MenuChoice::Learn(d.id.0));
                    ui.close();
                }
                if mapped.is_some() && ui.button("Remove MIDI mapping").clicked() {
                    choice = Some(MenuChoice::Unmap(d.id.0));
                    ui.close();
                }
                if ui.button("Create automation clip").on_hover_text("A curve for this control on the Automation track (plays in Song mode)").clicked() {
                    choice = Some(MenuChoice::Clip(d.id.0));
                    ui.close();
                }
                if ui
                    .button("Automate in this pattern")
                    .on_hover_text("A curve inside the selected pattern: it plays whenever the pattern plays, in Pattern mode and in Song mode")
                    .clicked()
                {
                    choice = Some(MenuChoice::PatternCurve(d.id.0));
                    ui.close();
                }
            })
            .map(|r| r.response)
            .unwrap_or(resp);
            if learning {
                ui.label(egui::RichText::new("learn…").color(theme::WARNING));
            } else if let Some(cc) = mapped {
                ui.label(egui::RichText::new(format!("CC{cc}")).small().color(theme::TEXT_SECONDARY));
            }
            if resp.changed() && (v - n).abs() > 1e-7 {
                edits.push((d.id.0, v, resp.drag_started() || idle, !resp.dragged()));
            } else if resp.drag_stopped() {
                edits.push((d.id.0, v, false, true));
            }
        }
    });
    for (id, v, started, stopped) in edits {
        edit(app, channel_id, id, v, started, stopped);
    }
    match choice {
        Some(MenuChoice::Reset(id)) => {
            let d = DESCRIPTORS[id as usize];
            edit(app, channel_id, id, d.default_normalized, true, true);
        }
        Some(MenuChoice::Learn(id)) => {
            let inst = created(app, channel_id);
            app.arm_midi_learn(inst, id);
        }
        Some(MenuChoice::Unmap(id)) => {
            if let Some(inst) = existing {
                app.remove_midi_mapping(inst, id);
            }
        }
        Some(MenuChoice::Clip(id)) => {
            let inst = created(app, channel_id);
            super::automation::create_clip_for(app, inst, id);
        }
        Some(MenuChoice::PatternCurve(id)) => {
            let inst = created(app, channel_id);
            super::automation::create_pattern_curve_for(app, inst, id);
        }
        None => {}
    }
}

/// The channel's arpeggiator, created (off, with the defaults) when it has none: MIDI learn and
/// automation need an instance to point at.
fn created(app: &mut App, channel: ChannelId) -> InstanceId {
    match instance(app, channel) {
        Some(id) => id,
        None => create(app, channel, ArpSettings::default()),
    }
}

fn create(app: &mut App, channel: ChannelId, settings: ArpSettings) -> InstanceId {
    let inst = Instance::native(arp::TYPE_ID, serde_json::to_value(settings).unwrap_or_default());
    let id = inst.id;
    app.other_mirrors.insert(id, Box::new(Arp::new(settings)));
    app.apply(Command::SetChannelArpeggiator { channel_id: channel, arpeggiator: Some(inst) });
    id
}

/// One change of a control: live in the controls and the engine, committed as one undo step
/// when its gesture ends. On a channel without an arpeggiator, the change creates it when the
/// gesture ends (it plays nothing before that: it would be off).
fn edit(app: &mut App, channel: ChannelId, id: u32, value: f32, started: bool, stopped: bool) {
    let Some(inst) = instance(app, channel) else {
        let mut s = app.arp_strip.pending.filter(|(c, _)| *c == channel).map_or_else(ArpSettings::default, |(_, s)| s);
        s.set_normalized(id, value);
        app.arp_strip.pending = if stopped { None } else { Some((channel, s)) };
        if stopped {
            create(app, channel, s);
        }
        return;
    };
    ensure_mirror(app, inst);
    super::automation::capture_edit(app, inst, id, value, started, stopped);
    if app.arp_strip.gesture.is_none_or(|(g, _)| g != inst) {
        // a gesture still open on another arpeggiator (its release was never seen) is committed
        // first, and this change is a gesture of its own, whether or not its start was seen
        finish(app);
        app.arp_strip.gesture = Some((inst, settings(app, channel)));
    }
    if let Some(m) = app.other_mirrors.get_mut(&inst) {
        m.set_param(ParamId(id), value);
    }
    app.send(EngineCommand::Param { instance: inst, id: ParamId(id), value });
    if stopped {
        finish(app);
    }
}

/// A gesture whose release the strip never saw (it was hidden mid-drag: F6–F9, another channel)
/// ends once the pointer is up, as its release would have ended it: a change is committed, and a
/// first change creates the arpeggiator.
pub(crate) fn finish_abandoned(app: &mut App) {
    finish(app);
    if let Some((channel, settings)) = app.arp_strip.pending.take()
        && app.project.channel(channel).is_some()
        && instance(app, channel).is_none()
    {
        create(app, channel, settings);
    }
}

/// End the gesture under way: its change becomes one undo step.
fn finish(app: &mut App) {
    let Some((inst, before)) = app.arp_strip.gesture.take() else { return };
    let Some(after) = app.other_mirrors.get(&inst).map(|m| read(m.as_ref())) else { return };
    if after == before {
        return;
    }
    let state = serde_json::to_value(after).unwrap_or_default();
    app.mark_live_state(inst, arp::TYPE_ID, &state);
    if let Err(e) = app.history.apply(&mut app.project, Command::SetInstanceState { instance_id: inst, state_version: arp::STATE_VERSION, state }) {
        app.status_line = format!("Edit rejected: {e}");
    }
}
