//! Shared scenario for hosting rawDAWg's own exported plugin editors on a real X display
//! (used by `clap_editor.rs` and `vst3_editor.rs`).

#![allow(dead_code)]

use rawdawg_plugin_host::HostedInstance;
use rawdawg_types::{ParamDescriptor, ParamId};
use rawdawg_ui::plugin_editor::{DEFAULT_SIZE, ParamPort, PluginEditorUi};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ButtonPressEvent, ConnectionExt as _, EventMask, ImageFormat, KeyButMask, MOTION_NOTIFY_EVENT, MapState, Motion, MotionNotifyEvent,
};

/// The same parameters and values, to find where the plugin's editor draws its first slider
/// (layout is deterministic: same widgets, fonts, size and scale).
struct MirrorPort(Vec<ParamDescriptor>, Vec<f32>);

impl ParamPort for MirrorPort {
    fn descriptors(&self) -> Vec<ParamDescriptor> {
        self.0.clone()
    }
    fn value(&self, id: ParamId) -> Option<f32> {
        self.0.iter().position(|d| d.id == id).map(|i| self.1[i])
    }
    fn begin_edit(&self, _: ParamId) {}
    fn edit(&self, _: ParamId, _: f32) {}
    fn end_edit(&self, _: ParamId) {}
}

fn first_slider(name: &str, descs: Vec<ParamDescriptor>, values: Vec<f32>) -> (egui::Rect, ParamId) {
    let first_continuous = descs
        .iter()
        .find(|d| matches!(d.mapping, rawdawg_types::ParamMapping::Linear { .. } | rawdawg_types::ParamMapping::Log { .. } | rawdawg_types::ParamMapping::LogWithZero { .. }))
        .unwrap()
        .id;
    let mut ui = PluginEditorUi::new(name, MirrorPort(descs, values));
    let ctx = egui::Context::default();
    rawdawg_ui::theme::apply(&ctx);
    ctx.enable_accesskit();
    let mut slider = None;
    for _ in 0..2 {
        let input =
            egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(DEFAULT_SIZE.0 as f32, DEFAULT_SIZE.1 as f32))), ..Default::default() };
        let mut out = ctx.run_ui(input, |root| rawdawg_ui::EditorUi::ui(&mut ui, root));
        out.textures_delta.clear();
        slider = out.platform_output.accesskit_update.and_then(|u| {
            u.nodes
                .iter()
                .filter(|(_, n)| n.role() == egui::accesskit::Role::Slider)
                .filter_map(|(_, n)| n.bounds())
                .min_by(|a, b| a.y0.total_cmp(&b.y0))
                .map(|b| egui::Rect::from_min_max(egui::pos2(b.x0 as f32, b.y0 as f32), egui::pos2(b.x1 as f32, b.y1 as f32)))
        });
    }
    (slider.expect("a slider is drawn"), first_continuous)
}

/// How long one step may take to show its effect. The X server can deliver events late (on
/// WSLg it runs in another VM), so steps wait for what they cause, never for a fixed time.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// Run the host's editor idle (which drives the plugin's timers and window events) until
/// `done` holds, failing after [`STEP_TIMEOUT`] with `what`. Edits the host sees meanwhile
/// are added to `edited`.
fn idle_until(inst: &mut dyn HostedInstance, edited: &mut bool, what: &str, mut done: impl FnMut(&dyn HostedInstance, bool) -> bool) {
    let t0 = Instant::now();
    loop {
        let r = inst.editor_idle();
        assert!(r.open, "editor closed unexpectedly");
        *edited |= r.edited;
        if done(&*inst, *edited) {
            return;
        }
        assert!(t0.elapsed() < STEP_TIMEOUT, "{what} (waited {STEP_TIMEOUT:?})");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn idle_for(inst: &mut dyn HostedInstance, ms: u64) -> bool {
    let mut edited = false;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(ms) {
        let r = inst.editor_idle();
        assert!(r.open, "editor closed unexpectedly");
        edited |= r.edited;
        std::thread::sleep(Duration::from_millis(5));
    }
    edited
}

/// Open the editor of the exported plugin `clap_id` through `inst`, check it paints, drag its
/// first slider with real X input, check the host sees the edit, close and reopen.
pub fn editor_scenario(inst: &mut dyn HostedInstance, clap_id: &str, title: &str) {
    assert!(inst.has_editor(), "embedded X11 editor offered to this host");
    // the plugin lays out its own (native) descriptors, which carry step labels the hosted
    // descriptors do not: lay out the same ones here
    let exported = rawdawg_plugin_api::exported_plugins().into_iter().find(|p| p.clap_id == clap_id).unwrap();
    let wrapper = rawdawg_plugin_api::wrap::wrapper_descriptors(exported.is_synth(), exported.has_mix);
    let descs: Vec<ParamDescriptor> = exported.make().unwrap().descriptors().iter().filter(|d| !d.flags.hidden).chain(wrapper.iter()).copied().collect();
    let values: Vec<f32> = descs.iter().map(|d| inst.param(d.id).unwrap()).collect();
    let (slider, param) = first_slider(&exported.name, descs, values);
    let before = inst.param(param).unwrap();

    inst.open_editor(title).expect("open editor");
    let top = inst.editor_window_id().unwrap() as u32;
    let (conn, _) = x11rb::connect(None).expect("display");
    let t0 = Instant::now();
    let child = loop {
        inst.editor_idle();
        let tree = conn.query_tree(top).unwrap().reply().unwrap();
        let viewable = conn.get_window_attributes(top).unwrap().reply().unwrap().map_state == MapState::VIEWABLE;
        if viewable && let Some(&c) = tree.children.first() {
            break c;
        }
        assert!(t0.elapsed() < Duration::from_secs(10), "the plugin's editor window never appeared");
        std::thread::sleep(Duration::from_millis(10));
    };
    // the host window shows the plugin's editor (painted by the plugin from host timers)
    let panel = rawdawg_ui::theme::PANEL;
    let capture = || conn.get_image(ImageFormat::Z_PIXMAP, top, 0, 0, DEFAULT_SIZE.0 as u16, DEFAULT_SIZE.1 as u16, !0).unwrap().reply().unwrap();
    let panel_px =
        |img: &x11rb::protocol::xproto::GetImageReply| img.data.as_chunks::<4>().0.iter().filter(|p| p[2] == panel.r() && p[1] == panel.g() && p[0] == panel.b()).count();
    let filled = (DEFAULT_SIZE.0 * DEFAULT_SIZE.1 / 3) as usize;
    let mut unused = false;
    idle_until(inst, &mut unused, "the editor's panel fills the window", |_, _| panel_px(&capture()) > filled);
    let img = capture();
    // evidence: RAWDAWG_EDITOR_SNAPSHOT=<file.ppm> saves what the X server shows
    if let Some(path) = std::env::var_os("RAWDAWG_EDITOR_SNAPSHOT") {
        let mut ppm = format!("P6 {} {} 255\n", DEFAULT_SIZE.0, DEFAULT_SIZE.1).into_bytes();
        for p in img.data.as_chunks::<4>().0 {
            ppm.extend_from_slice(&[p[2], p[1], p[0]]);
        }
        std::fs::write(path, ppm).unwrap();
    }

    // drag the slider with real X input events sent to the plugin's window; each event is on
    // the server before the test waits for its effect
    let send = |ev: [u8; 32], mask: EventMask| {
        conn.send_event(false, child, mask, ev).unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
    };
    let root = conn.setup().roots[0].root;
    let y = slider.center().y as i16;
    let event = |kind: u8, x: i16, state: KeyButMask| ButtonPressEvent {
        response_type: kind,
        detail: 1,
        sequence: 0,
        time: 0,
        root,
        event: child,
        child: x11rb::NONE,
        root_x: x,
        root_y: y,
        event_x: x,
        event_y: y,
        state,
        same_screen: true,
    };
    let motion = |x: i16| MotionNotifyEvent {
        response_type: MOTION_NOTIFY_EVENT,
        detail: Motion::NORMAL,
        sequence: 0,
        time: 0,
        root,
        event: child,
        child: x11rb::NONE,
        root_x: x,
        root_y: y,
        event_x: x,
        event_y: y,
        state: KeyButMask::BUTTON1,
        same_screen: true,
    };
    let mut edited = false;
    // 1. press near the left end: a slider jumps to where it is pressed, so the value drops
    //    (the press is handled in a frame of its own before the drag moves)
    assert!(before > 0.05, "the first slider starts away from its left end ({before})");
    let (start, end) = (slider.left() as i16 + 2, slider.right() as i16 + 24);
    send(event(BUTTON_PRESS_EVENT, start, KeyButMask::default()).into(), EventMask::BUTTON_PRESS);
    idle_until(inst, &mut edited, "the press moved the slider to its left end", |i, _| i.param(param).unwrap() < before - 0.01);
    // 2. drag right past the right end: the value rises above where it started
    for k in 1..=6 {
        send(motion(start + (end - start) * k / 6).into(), EventMask::POINTER_MOTION);
    }
    idle_until(inst, &mut edited, "dragging right raised the parameter", |i, _| i.param(param).unwrap() > before + 0.01);
    // 3. release: the host has seen the editor's edit
    send(event(BUTTON_RELEASE_EVENT, end, KeyButMask::BUTTON1).into(), EventMask::BUTTON_RELEASE);
    idle_until(inst, &mut edited, "the host saw the editor's edit", |_, edited| edited);
    let after = inst.param(param).unwrap();
    assert!(after > before + 0.01, "dragging right raised the parameter: {before} -> {after}");
    assert!(!inst.save_state().is_empty(), "the edit is part of the plugin state the host saves");

    // close and reopen
    inst.close_editor();
    assert!(!inst.editor_is_open());
    conn.flush().unwrap();
    assert!(conn.get_window_attributes(top).unwrap().reply().is_err(), "the host window is gone");
    inst.open_editor(title).expect("reopen");
    idle_for(inst, 200);
    assert!(inst.editor_is_open());
    inst.close_editor();
}
