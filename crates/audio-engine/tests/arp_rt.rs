//! T-ARP A13 with T-RT (CORE-09, ADR 0018): the arpeggiator's worst-case block runs without a
//! heap operation and within the output it prepared.

use rawdawg_audio_engine::arp::{Arp, ArpSettings, DEFAULT_INPUT_CAPACITY, MAX_KEYS, Mode, Rate, StepClock};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_transport::{TempoEntry, TempoMap};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use rawdawg_types::units::{SampleRate, Tick, UsPerQuarter};

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

const FRAMES: u32 = 8192;

fn run(arp: &mut Arp, input: &[TimedEvent], tempo: &TempoMap, rate: SampleRate, position: &mut i64) -> usize {
    let clock = StepClock::playing(FRAMES, *position, tempo, rate);
    let n = arp.run(input, &[], &clock).len();
    *position += i64::from(FRAMES);
    n
}

#[test]
fn the_worst_case_block_allocates_nothing_and_fits_its_output() {
    // the shortest step (1/32T) at the fastest tempo (400 BPM), the highest rate and the
    // largest block; Chord mode with every key over four octaves; a full stage of input
    let rate = SampleRate(192_000);
    let tempo = TempoMap::new(vec![TempoEntry { tick: Tick(0), us_per_quarter: UsPerQuarter(150_000) }]).unwrap();
    let settings = ArpSettings { on: true, mode: Mode::Chord, rate: Rate::ThirtySecondTriplet, octaves: 4, gate: 1.0, latch: false };
    let mut arp = Arp::new(settings);
    arp.prepare_for(DEFAULT_INPUT_CAPACITY, FRAMES as usize, rate.as_f64());
    let keys: Vec<TimedEvent> = (0..MAX_KEYS as u8).map(|i| TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, u32::from(i) + 1, 24 + i, 0.8)).collect();
    let bends: Vec<TimedEvent> =
        (0..DEFAULT_INPUT_CAPACITY as u32).map(|i| TimedEvent::new(i * 2 % FRAMES, EventSource::MidiDevice(1), 0, EventKind::PitchBend { value: 0.1 })).collect();
    let mut position = 0;
    run(&mut arp, &keys, &tempo, rate, &mut position);
    let (events, allocations) = measure_rt(|| (0..50).map(|_| run(&mut arp, &bends, &tempo, rate, &mut position)).sum::<usize>());
    assert_eq!(allocations, 0, "no heap operation on the audio thread");
    // every bend passes, and three or four steps of 32 notes and their note-offs a block
    assert!(events > 50 * (DEFAULT_INPUT_CAPACITY + 3 * MAX_KEYS * 2), "{events}");
    assert_eq!(arp.overflows(), 0, "the output held the worst case");
    assert_eq!(arp.dropped_steps(), 0);
}
