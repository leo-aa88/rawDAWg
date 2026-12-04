//! Buffer size negotiation as plain data (testable without a device).
//!
//! Three different numbers describe a running stream, and they are kept apart everywhere:
//!
//! - the **requested** size: what the user chose (or `None` for the device's own default);
//! - the **negotiated** size: what the backend says the stream was opened with;
//! - the **observed** callback size: what the device actually hands to each callback
//!   ([`crate::StreamStatus`]), which may differ from both and may vary from call to call.
//!
//! A request the device cannot honour is never dropped silently: [`plan_buffer`] moves it to
//! the nearest size the device offers and says so in [`BufferPlan::note`].

use serde::{Deserialize, Serialize};

/// The buffer sizes a device offers for one configuration, as the backend reports them.
///
/// CPAL exposes a minimum and a maximum only. A backend's finer rules (an ASIO driver's step
/// between sizes, power-of-two sizes) are not visible here: such a driver refuses the size when
/// the stream is opened, and that refusal is reported with its reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BufferRange {
    /// The backend does not say (the size can only be tried).
    #[default]
    Unknown,
    Range {
        min: u32,
        max: u32,
    },
}

impl BufferRange {
    /// From optional bounds; anything unusable (missing, zero, reversed) is `Unknown`.
    pub fn from_bounds(min: Option<u32>, max: Option<u32>) -> Self {
        match (min, max) {
            (Some(min), Some(max)) if min >= 1 && max >= min => BufferRange::Range { min, max },
            _ => BufferRange::Unknown,
        }
    }

    /// The only size the device runs at, when it offers exactly one (WASAPI shared mode, an
    /// ASIO driver whose size is set in its own control panel).
    pub fn only(&self) -> Option<u32> {
        match *self {
            BufferRange::Range { min, max } if min == max => Some(min),
            _ => None,
        }
    }

    /// Whether a fixed size can be asked for (always true when the range is unknown).
    pub fn contains(&self, frames: u32) -> bool {
        match *self {
            BufferRange::Range { min, max } => (min..=max).contains(&frames),
            BufferRange::Unknown => frames >= 1,
        }
    }
}

/// What to ask the backend for, and why it differs from the request (when it does).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferPlan {
    /// Fixed size to ask for; `None` leaves the size to the backend.
    pub ask: Option<u32>,
    /// Set when `ask` is not what was requested: the reason and the size used instead.
    pub note: Option<String>,
}

/// Decide what to ask a device for. A size inside the device's range (or any size when the
/// range is unknown) is asked for as it is; one outside it moves to the nearest size the
/// device offers, with the reason in the note. `None` (the device's default) stays `None`.
pub fn plan_buffer(requested: Option<u32>, range: BufferRange) -> BufferPlan {
    let Some(want) = requested else { return BufferPlan { ask: None, note: None } };
    if want == 0 {
        return BufferPlan { ask: None, note: Some("A buffer of 0 frames is not a size; using the device's default buffer".into()) };
    }
    match range {
        BufferRange::Unknown => BufferPlan { ask: Some(want), note: None },
        BufferRange::Range { min, max } if (min..=max).contains(&want) => BufferPlan { ask: Some(want), note: None },
        BufferRange::Range { min, max } if min == max => {
            BufferPlan { ask: Some(min), note: Some(format!("This device runs at {min} frames only, so the requested {want} frames is not available; using {min} frames")) }
        }
        BufferRange::Range { min, max } => {
            let (nearest, side) = if want < min { (min, "smallest") } else { (max, "largest") };
            BufferPlan {
                ask: Some(nearest),
                note: Some(format!("The requested {want} frames is outside what this device offers ({min}–{max} frames); using its {side} buffer, {nearest} frames")),
            }
        }
    }
}

/// The sizes worth offering for a device: the preferred sizes it supports, or, when none of
/// them fits (a device with one odd size, such as 480), the size nearest to each end of its
/// range. Ascending, without duplicates. An unknown range offers every preferred size.
pub fn buffer_choices(range: BufferRange, preferred: &[u32]) -> Vec<u32> {
    let mut out: Vec<u32> = match range {
        BufferRange::Unknown => preferred.to_vec(),
        BufferRange::Range { min, max } => {
            let inside: Vec<u32> = preferred.iter().copied().filter(|b| (min..=max).contains(b)).collect();
            if inside.is_empty() { vec![min, max] } else { inside }
        }
    };
    out.sort_unstable();
    out.dedup();
    out
}

/// Duration of `frames` at `sample_rate`, in milliseconds.
pub fn frames_to_ms(frames: u32, sample_rate: u32) -> f64 {
    if sample_rate == 0 { 0.0 } else { f64::from(frames) / f64::from(sample_rate) * 1000.0 }
}

/// The buffer story of an opened stream: what was requested, what the backend was asked for,
/// and what it says it opened. The observed callback size lives in [`crate::StreamStatus`].
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BufferReport {
    /// What the user asked for (`None`: the device's default).
    pub requested_frames: Option<u32>,
    /// The fixed size the backend was asked for (`None`: left to the backend).
    pub asked_frames: Option<u32>,
    /// The size the backend reports for the opened stream (`None`: it does not say).
    pub negotiated_frames: Option<u32>,
    /// Why the stream does not run at the requested size, when it does not.
    pub note: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFERRED: [u32; 7] = [32, 64, 128, 256, 512, 1024, 2048];

    #[test]
    fn a_supported_request_is_asked_for_unchanged() {
        let range = BufferRange::Range { min: 16, max: 4096 };
        assert_eq!(plan_buffer(Some(128), range), BufferPlan { ask: Some(128), note: None });
        assert_eq!(plan_buffer(Some(16), range), BufferPlan { ask: Some(16), note: None }, "the bounds themselves are supported");
        assert_eq!(plan_buffer(Some(4096), range), BufferPlan { ask: Some(4096), note: None });
        // an unknown range cannot refuse anything up front: the backend decides when it opens
        assert_eq!(plan_buffer(Some(32), BufferRange::Unknown), BufferPlan { ask: Some(32), note: None });
        // the device default is never turned into a fixed size
        assert_eq!(plan_buffer(None, range), BufferPlan { ask: None, note: None });
        assert_eq!(plan_buffer(None, BufferRange::Unknown), BufferPlan { ask: None, note: None });
    }

    #[test]
    fn an_unsupported_request_moves_to_the_nearest_size_and_says_why() {
        // the case that started this: 32 frames asked of a WASAPI shared-mode device (10 ms period)
        let wasapi = BufferRange::Range { min: 480, max: 480 };
        let p = plan_buffer(Some(32), wasapi);
        assert_eq!(p.ask, Some(480), "never dropped to an unnamed default");
        let note = p.note.expect("the change is explained");
        assert!(note.contains("32") && note.contains("480"), "{note}");
        // below and above a real range
        let range = BufferRange::Range { min: 64, max: 1024 };
        let low = plan_buffer(Some(32), range);
        assert_eq!(low.ask, Some(64));
        assert!(low.note.as_deref().is_some_and(|n| n.contains("32") && n.contains("64–1024") && n.contains("smallest")), "{:?}", low.note);
        let high = plan_buffer(Some(2048), range);
        assert_eq!(high.ask, Some(1024));
        assert!(high.note.as_deref().is_some_and(|n| n.contains("2048") && n.contains("largest")), "{:?}", high.note);
        // zero is not a size
        let zero = plan_buffer(Some(0), range);
        assert_eq!(zero.ask, None);
        assert!(zero.note.is_some());
    }

    #[test]
    fn choices_follow_the_device() {
        assert_eq!(buffer_choices(BufferRange::Unknown, &PREFERRED), PREFERRED.to_vec());
        assert_eq!(buffer_choices(BufferRange::Range { min: 64, max: 512 }, &PREFERRED), vec![64, 128, 256, 512]);
        // one odd size (WASAPI shared mode at 48 kHz) is offered as it is
        assert_eq!(buffer_choices(BufferRange::Range { min: 480, max: 480 }, &PREFERRED), vec![480]);
        // a narrow range between two preferred sizes offers its ends
        assert_eq!(buffer_choices(BufferRange::Range { min: 300, max: 400 }, &PREFERRED), vec![300, 400]);
        // an ASIO driver fixed at 128 in its control panel
        assert_eq!(buffer_choices(BufferRange::Range { min: 128, max: 128 }, &PREFERRED), vec![128]);
        // every choice a device is offered is one the plan asks for unchanged
        for range in [BufferRange::Unknown, BufferRange::Range { min: 64, max: 512 }, BufferRange::Range { min: 480, max: 480 }, BufferRange::Range { min: 300, max: 400 }] {
            for b in buffer_choices(range, &PREFERRED) {
                assert_eq!(plan_buffer(Some(b), range), BufferPlan { ask: Some(b), note: None }, "{range:?} {b}");
            }
        }
    }

    #[test]
    fn unusable_bounds_are_unknown() {
        assert_eq!(BufferRange::from_bounds(Some(64), Some(1024)), BufferRange::Range { min: 64, max: 1024 });
        assert_eq!(BufferRange::from_bounds(None, Some(1024)), BufferRange::Unknown);
        assert_eq!(BufferRange::from_bounds(Some(0), Some(0)), BufferRange::Unknown);
        assert_eq!(BufferRange::from_bounds(Some(512), Some(64)), BufferRange::Unknown);
        assert_eq!(BufferRange::Range { min: 480, max: 480 }.only(), Some(480));
        assert_eq!(BufferRange::Range { min: 64, max: 480 }.only(), None);
        assert!((frames_to_ms(480, 48_000) - 10.0).abs() < 1e-9);
        assert_eq!(frames_to_ms(480, 0), 0.0);
    }
}
