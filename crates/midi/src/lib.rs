//! MIDI input (IO-01). Each device's callback thread parses its messages, assigns note
//! identities and offers every event to a tap (the direct route to the audio engine) before
//! queueing it for the coordinator thread, which displays it and maps controllers.

pub mod input;
pub mod parser;

pub use input::{LiveTap, MidiClock, MidiDeviceInfo, MidiEvent, MidiInputManager, MidiTime, TapFactory};
pub use parser::{MidiParser, NoteRegistry};
