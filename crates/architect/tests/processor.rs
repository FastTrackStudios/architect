//! `#[architect::processor]`: two pairs like the ones daw-lite wrote by hand
//! (a transport, a clip player), from a struct that says how each field crosses.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use architect::rt::{self, Processor};

rt::count_allocations!();

// ── a transport: commands in, state out, a count, a rule checked on the way in ──

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Playback {
    pub playing: bool,
    pub bpm: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Play,
    Stop,
    SetTempo(f64),
}

#[derive(Debug, PartialEq)]
pub enum Refused {
    AlreadyPlaying,
    NotPlaying,
    Busy,
}

/// The rule, as a pure function. Both halves use it.
fn apply(state: Playback, action: Action) -> Result<Playback, Refused> {
    match action {
        Action::Play if state.playing => Err(Refused::AlreadyPlaying),
        Action::Play => Ok(Playback { playing: true, ..state }),
        Action::Stop if !state.playing => Err(Refused::NotPlaying),
        Action::Stop => Ok(Playback { playing: false, ..state }),
        Action::SetTempo(bpm) => Ok(Playback { bpm, ..state }),
    }
}

/// Where playback is, and what moves it.
#[architect::processor(name = "transport")]
pub struct Transport {
    /// Everything anyone can do to the transport.
    #[command(capacity = 8)]
    actions: Action,
    /// Whether it's playing, and how fast.
    #[state]
    pub playback: Playback,
    /// Frames processed so far.
    #[measure]
    pub frames: u64,
    /// The state once everything already sent has been applied.
    #[control]
    expected: Playback,
    /// The position, in beats.
    #[init(0.0)]
    beats: f64,
    sample_rate: u32,
}

impl TransportProcessor {
    /// One block. Returns the beats it covers.
    pub fn process(&mut self, frames: u32) -> (f64, f64) {
        let mut playback = self.playback.get();
        while let Some(action) = self.actions.pop() {
            playback = apply(playback, action).unwrap_or(playback);
        }
        self.playback.set(playback);

        let start = self.beats;
        if playback.playing {
            self.beats += f64::from(frames) / f64::from(self.sample_rate) * playback.bpm / 60.0;
        }
        self.frames.set(self.frames.get() + u64::from(frames));
        (start, self.beats)
    }
}

impl TransportController {
    /// The one way in: checked against what was already sent, then queued.
    pub fn execute(&self, action: Action) -> Result<(), Refused> {
        let mut expected = self.expected.lock(); // held across the check and the send
        let next = apply(*expected, action)?;
        self.send_actions(action).map_err(|_| Refused::Busy)?;
        *expected = next;
        Ok(())
    }
}

fn transport() -> (TransportController, TransportProcessor) {
    let stopped = Playback { playing: false, bpm: 120.0 };
    Transport::pair(stopped, stopped, 48_000)
}

#[tokio::test]
async fn an_action_takes_effect_on_the_next_block_and_reaches_subscribers() {
    let (controller, mut processor) = transport();
    let mut playback = controller.subscribe_playback();

    controller.execute(Action::Play).unwrap();
    assert!(!controller.playback().playing, "nothing changes until the real-time thread runs");

    assert_eq!(processor.process(480), (0.0, 0.02)); // 10 ms at 120 bpm
    tokio::time::timeout(Duration::from_secs(2), playback.changed()).await.expect("subscribers are woken").unwrap();
    assert!(playback.borrow().playing);
    assert!(controller.clone().playback().playing);
    assert_eq!(controller.frames(), 480);
}

#[test]
fn an_action_is_checked_against_what_was_already_sent() {
    let (controller, mut processor) = transport();
    assert_eq!(controller.execute(Action::Play), Ok(()));
    assert_eq!(controller.execute(Action::Play), Err(Refused::AlreadyPlaying), "even before the processor has run");
    assert_eq!(controller.clone().execute(Action::Stop), Ok(()));
    assert_eq!(processor.process(480), (0.0, 0.0), "play then stop, both applied");
}

#[test]
fn a_full_queue_refuses_and_changes_nothing() {
    let (controller, _processor) = transport();
    for bpm in 0..8 {
        controller.execute(Action::SetTempo(f64::from(bpm) + 60.0)).unwrap();
    }
    assert_eq!(controller.execute(Action::Play), Err(Refused::Busy));
    assert_eq!(controller.execute(Action::Stop), Err(Refused::NotPlaying), "the refused Play wasn't recorded as sent");
}

#[test]
fn the_host_can_list_a_processor() {
    let (controller, mut processor) = transport();
    assert_eq!((TransportProcessor::NAME, processor.latency_frames()), ("transport", 0));

    let budget_nanos = 10_000_000;
    assert_eq!(processor.timed(budget_nanos, |transport| transport.process(480)), (0.0, 0.0));
    processor.timed(budget_nanos, |transport| transport.process(480));

    let meter = controller.meter();
    assert_eq!((meter.name(), meter.latency_frames()), ("transport", 0));
    assert_eq!((meter.stats().blocks, meter.stats().over_budget), (2, 0));
}

#[test]
fn a_test_waits_for_published_state_without_sleeping() {
    let (controller, mut processor) = transport();
    controller.execute(Action::Play).unwrap();
    processor.process(480);

    // What the processor set, read on its own side, then waited for on the other.
    let set = processor.playback();
    assert!(set.playing);
    assert!(controller.wait_for_playback(set, Duration::from_secs(2)), "the state pump publishes it");
    assert_eq!(controller.playback(), set);

    // A state that never comes: the wait ends at its limit, with `false`.
    let never = Playback { playing: true, bpm: 1.0 };
    assert!(!controller.wait_for_playback(never, Duration::from_millis(20)));
}

/// The state the processor set in a block that has returned is what the
/// controller reads next, on any thread: no wait. Before, the read came
/// from the pump thread's copy, and a caller that drives the blocks itself
/// (an offline render, a test) read the old state for as many blocks as
/// it took the OS to run the pump: in Studio, a seek seen as not applied
/// after 16 blocks in about 1 run in 18. Here, 2,000 times, it was stale
/// in almost every run.
#[test]
fn the_state_a_finished_block_set_is_read_at_once() {
    for _ in 0..2_000 {
        let (controller, mut processor) = transport();
        controller.execute(Action::Play).unwrap();
        processor.process(480);
        assert!(controller.playback().playing, "read straight after the block that set it");
        controller.execute(Action::Stop).unwrap();
        processor.process(480);
        assert!(!controller.clone().playback().playing, "and by a clone");
    }
}

/// A subscriber made after a block has returned starts from that block's state.
#[test]
fn a_new_subscription_starts_from_the_state_a_finished_block_set() {
    let (controller, mut processor) = transport();
    controller.execute(Action::Play).unwrap();
    processor.process(480);
    assert!(controller.subscribe_playback().borrow().playing);
}

#[test]
fn a_meter_says_which_one_it_is() {
    let (first, _a) = transport();
    let (second, _b) = transport();
    first.meter().set_label("drums transport");
    assert_eq!(first.meter().label().as_deref(), Some("drums transport"), "every clone sees it");
    assert_eq!((second.meter().name(), second.meter().label()), ("transport", None), "the kind is shared, the label isn't");
}

// ── a clip player: a value in, a measurement out, a declared delay ──

/// Plays whatever is under the playhead.
#[architect::processor(name = "clip player", latency = self.lookahead_frames)]
pub struct Player {
    /// What to play: each clip's start and end, in beats.
    #[value]
    #[init(Vec::new())]
    pub schedule: Vec<(f64, f64)>,
    /// How many clips are sounding now.
    #[measure]
    pub sounding: u32,
    /// Notes started so far.
    #[init(0)]
    started: u64,
    #[init([false; 16])]
    on: [bool; 16],
    lookahead_frames: u32,
}

impl PlayerProcessor {
    pub fn process(&mut self, beats: f64) -> u64 {
        let schedule = self.schedule.read();
        let mut sounding = 0;
        for (slot, (start, end)) in self.on.iter_mut().zip(schedule) {
            let now = beats >= *start && beats < *end;
            if now && !*slot {
                self.started += 1;
            }
            *slot = now;
            sounding += u32::from(now);
        }
        for slot in self.on.iter_mut().skip(schedule.len()) {
            *slot = false;
        }
        self.sounding.set(sounding);
        self.started
    }
}

#[test]
fn it_plays_the_latest_schedule() {
    let (controller, mut processor) = Player::pair(64);
    assert_eq!((processor.process(1.0), controller.sounding()), (0, 0));

    controller.set_schedule(vec![(0.0, 4.0), (0.5, 2.0)]);
    assert_eq!((processor.process(1.0), controller.sounding()), (2, 2));

    // Ten changes between two blocks: the processor sees only the last.
    for n in 0..10 {
        controller.set_schedule_with(|schedule| {
            schedule.clear();
            schedule.extend((0..n).map(|clip| (f64::from(clip), f64::from(clip) + 8.0)));
        });
    }
    processor.process(1.0);
    assert_eq!(controller.sounding(), 2, "of the nine clips in the last schedule, the two that cover beat 1");
}

#[test]
fn it_declares_its_delay() {
    let (controller, mut processor) = Player::pair(64);
    assert_eq!((PlayerProcessor::NAME, processor.latency_frames()), ("clip player", 64));
    processor.timed(5_000_000, |player| player.process(0.0));
    assert_eq!(controller.meter().latency_frames(), 64);
}

#[test]
fn processing_never_touches_the_allocator_while_the_schedule_changes() {
    let (controller, mut processor) = Player::pair(0);
    let (transport_controller, mut transport) = transport();
    static DONE: AtomicBool = AtomicBool::new(false);

    // The document changing as fast as it can, and actions arriving.
    let editor = std::thread::spawn(move || {
        let mut size = 0u32;
        while !DONE.load(Ordering::Relaxed) {
            size = (size + 37) % 200;
            controller.set_schedule((0..size).map(|n| (f64::from(n % 16), f64::from(n % 16) + 2.0)).collect());
            let _ = transport_controller.execute(if size.is_multiple_of(2) { Action::Play } else { Action::Stop });
        }
    });

    let started = rt::assert_no_alloc(|| {
        let mut started = 0;
        for _ in 0..20_000u32 {
            let (beats, _) = transport.timed(5_000_000, |transport| transport.process(256));
            started = processor.timed(5_000_000, |player| player.process(beats % 16.0));
        }
        started
    });

    DONE.store(true, Ordering::Relaxed);
    editor.join().unwrap();
    assert!(started > 0, "and it really was playing");
}
