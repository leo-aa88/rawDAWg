//! The channel arpeggiator's settings (CORE-09, ADR 0018): what a project stores for it
//! (`Channel.arpeggiator`, instance type [`TYPE_ID`]) and its parameters. The stage that plays
//! them is `rawdawg_audio_engine::arp`.

use crate::params::{ParamCategory, ParamDescriptor, ParamMapping, ParamUnit};
use serde::{Deserialize, Serialize};

/// Instance type of the arpeggiator (`Channel.arpeggiator`).
pub const TYPE_ID: &str = crate::ids::native_types::ARP;
/// Version of the stored settings (`Instance.state_version`).
pub const STATE_VERSION: u32 = 1;
/// Highest octave range.
pub const MAX_OCTAVES: u8 = 4;
/// Shortest gate, as a fraction of the step.
pub const MIN_GATE: f32 = 0.05;

pub const P_ON: u32 = 0;
pub const P_MODE: u32 = 1;
pub const P_RATE: u32 = 2;
pub const P_OCTAVES: u32 = 3;
pub const P_GATE: u32 = 4;
pub const P_LATCH: u32 = 5;

/// In what order the held keys play.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Up,
    Down,
    UpDown,
    DownUp,
    AsPlayed,
    Random,
    Chord,
}

impl Mode {
    pub const ALL: [Mode; 7] = [Mode::Up, Mode::Down, Mode::UpDown, Mode::DownUp, Mode::AsPlayed, Mode::Random, Mode::Chord];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }

    pub fn label(self) -> &'static str {
        MODE_LABELS[self.index()]
    }

    /// Down and Down-up start at the top.
    pub fn starts_descending(self) -> bool {
        matches!(self, Mode::Down | Mode::DownUp)
    }
}

/// How long each step lasts, as a note value (D dotted, T triplet). Every rate is a whole
/// number of ticks at PPQ 960.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rate {
    #[serde(rename = "1/1")]
    Whole,
    #[serde(rename = "1/2")]
    Half,
    #[serde(rename = "1/4D")]
    QuarterDotted,
    #[serde(rename = "1/2T")]
    HalfTriplet,
    #[serde(rename = "1/4")]
    Quarter,
    #[serde(rename = "1/8D")]
    EighthDotted,
    #[serde(rename = "1/4T")]
    QuarterTriplet,
    #[serde(rename = "1/8")]
    Eighth,
    #[serde(rename = "1/16D")]
    SixteenthDotted,
    #[serde(rename = "1/8T")]
    EighthTriplet,
    #[serde(rename = "1/16")]
    Sixteenth,
    #[serde(rename = "1/16T")]
    SixteenthTriplet,
    #[serde(rename = "1/32")]
    ThirtySecond,
    #[serde(rename = "1/32T")]
    ThirtySecondTriplet,
}

impl Rate {
    /// Longest first, as the Rate list shows them.
    pub const ALL: [Rate; 14] = [
        Rate::Whole,
        Rate::Half,
        Rate::QuarterDotted,
        Rate::HalfTriplet,
        Rate::Quarter,
        Rate::EighthDotted,
        Rate::QuarterTriplet,
        Rate::Eighth,
        Rate::SixteenthDotted,
        Rate::EighthTriplet,
        Rate::Sixteenth,
        Rate::SixteenthTriplet,
        Rate::ThirtySecond,
        Rate::ThirtySecondTriplet,
    ];
    const TICKS: [i64; 14] = [3840, 1920, 1440, 1280, 960, 720, 640, 480, 360, 320, 240, 160, 120, 80];
    /// The shortest step, in ticks (1/32T).
    pub const MIN_TICKS: i64 = 80;

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|r| *r == self).unwrap_or(0)
    }

    /// Length of one step in ticks (PPQ 960).
    pub fn ticks(self) -> i64 {
        Self::TICKS[self.index()]
    }

    pub fn label(self) -> &'static str {
        RATE_LABELS[self.index()]
    }
}

pub static MODE_LABELS: [&str; 7] = ["Up", "Down", "Up-down", "Down-up", "As played", "Random", "Chord"];
pub static RATE_LABELS: [&str; 14] = ["1/1", "1/2", "1/4D", "1/2T", "1/4", "1/8D", "1/4T", "1/8", "1/16D", "1/8T", "1/16", "1/16T", "1/32", "1/32T"];

/// The arpeggiator's parameters. IDs are permanent once released.
pub static DESCRIPTORS: [ParamDescriptor; 6] = [
    ParamDescriptor::continuous(P_ON, "arp.on", "On", ParamUnit::None, ParamMapping::Toggle, 0.0, ParamCategory::Topology).stepped(),
    ParamDescriptor::continuous(P_MODE, "arp.mode", "Mode", ParamUnit::None, ParamMapping::Discrete { steps: 7 }, 0.0, ParamCategory::Topology).stepped().with_labels(&MODE_LABELS),
    ParamDescriptor::continuous(P_RATE, "arp.rate", "Rate", ParamUnit::None, ParamMapping::Discrete { steps: 14 }, 10.0 / 13.0, ParamCategory::Topology)
        .stepped()
        .with_labels(&RATE_LABELS),
    ParamDescriptor::continuous(P_OCTAVES, "arp.octaves", "Octaves", ParamUnit::None, ParamMapping::Discrete { steps: 4 }, 0.0, ParamCategory::Topology)
        .stepped()
        .with_display_offset(1),
    ParamDescriptor::continuous(P_GATE, "arp.gate", "Gate", ParamUnit::Percent, ParamMapping::Linear { min: 0.05, max: 1.0 }, 0.45 / 0.95, ParamCategory::Topology)
        .with_smoothing(0.0),
    ParamDescriptor::continuous(P_LATCH, "arp.latch", "Latch", ParamUnit::None, ParamMapping::Toggle, 0.0, ParamCategory::Topology).stepped(),
];

/// What the arpeggiator does: the state stored in the project (`Instance.state`, version
/// [`STATE_VERSION`]), with enums as stable strings.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArpSettings {
    pub on: bool,
    pub mode: Mode,
    pub rate: Rate,
    /// 1–4.
    pub octaves: u8,
    /// Fraction of the step a note lasts, [`MIN_GATE`]–1.
    pub gate: f32,
    pub latch: bool,
}

impl Default for ArpSettings {
    fn default() -> Self {
        Self { on: false, mode: Mode::Up, rate: Rate::Sixteenth, octaves: 1, gate: 0.5, latch: false }
    }
}

impl ArpSettings {
    /// Refuse values a stored state may not hold (never clamped silently).
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=MAX_OCTAVES).contains(&self.octaves) {
            return Err(format!("arpeggiator octaves {} is outside 1–{MAX_OCTAVES}", self.octaves));
        }
        if !self.gate.is_finite() || !(MIN_GATE..=1.0).contains(&self.gate) {
            return Err(format!("arpeggiator gate {} is outside {MIN_GATE}–1", self.gate));
        }
        Ok(())
    }

    /// The normalized value of a parameter.
    pub fn normalized(&self, id: u32) -> Option<f32> {
        let d = DESCRIPTORS.get(id as usize)?;
        let phys = match id {
            P_ON => f64::from(u8::from(self.on)),
            P_MODE => self.mode.index() as f64,
            P_RATE => self.rate.index() as f64,
            P_OCTAVES => f64::from(self.octaves.clamp(1, MAX_OCTAVES) - 1),
            P_GATE => f64::from(self.gate),
            P_LATCH => f64::from(u8::from(self.latch)),
            _ => return None,
        };
        Some(d.to_normalized(phys))
    }

    /// Set a parameter from its normalized value (clamped by the descriptor's mapping).
    pub fn set_normalized(&mut self, id: u32, normalized: f32) -> bool {
        let Some(d) = DESCRIPTORS.get(id as usize) else { return false };
        let phys = d.to_physical(normalized);
        match id {
            P_ON => self.on = phys >= 0.5,
            P_MODE => self.mode = Mode::ALL[(phys as usize).min(Mode::ALL.len() - 1)],
            P_RATE => self.rate = Rate::ALL[(phys as usize).min(Rate::ALL.len() - 1)],
            P_OCTAVES => self.octaves = (phys as u8).min(MAX_OCTAVES - 1) + 1,
            // to 0.1 % steps, so the default reads back exactly as 50 %
            P_GATE => self.gate = (((phys * 1000.0).round() / 1000.0) as f32).clamp(MIN_GATE, 1.0),
            P_LATCH => self.latch = phys >= 0.5,
            _ => return false,
        }
        true
    }
}
