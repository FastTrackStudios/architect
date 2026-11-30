//! The four crossings, by hand: what arrives, in what order, and that the
//! real-time side never touches the allocator.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use architect::rt;

rt::count_allocations!();

#[test]
fn commands_arrive_once_and_in_order() {
    let (send, mut receive) = rt::commands::<u32>(4);
    let other = send.clone();
    send.send(1).unwrap();
    other.send(2).unwrap();
    send.send(3).unwrap();
    assert_eq!(receive.drain().collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(receive.pop(), None);
}

#[test]
fn a_full_queue_hands_the_command_back() {
    let (send, mut receive) = rt::commands::<String>(1);
    send.send("first".into()).unwrap();
    let rt::Full(returned) = send.send("second".into()).unwrap_err();
    assert_eq!(returned, "second");
    assert_eq!(receive.pop().as_deref(), Some("first"));
}

#[test]
fn a_sender_can_check_and_send_as_one_step() {
    let (send, mut receive) = rt::commands::<u32>(2);
    let mut way_in = send.lock();
    assert!(way_in.has_room());
    way_in.send(7).unwrap();
    way_in.send(8).unwrap();
    assert!(!way_in.has_room());
    drop(way_in);
    assert_eq!(receive.drain().collect::<Vec<_>>(), [7, 8]);
}

#[test]
fn the_reader_sees_only_the_latest_value() {
    let (write, mut read) = rt::latest(vec![0u32]);
    assert_eq!(read.read(), &[0]);
    for n in 1..=10 {
        write.write(vec![n; n as usize]);
    }
    assert!(read.updated());
    assert_eq!(read.read(), &[10; 10]);

    // Built in place, in a buffer that's reused.
    write.clone().write_with(|buffer| {
        buffer.clear();
        buffer.extend([4, 5, 6]);
    });
    assert_eq!(read.read(), &[4, 5, 6]);
    assert!(!read.updated());
}

#[tokio::test]
async fn the_last_state_arrives_however_fast_it_changes() {
    let (state, mut set) = rt::state(0u32);
    let mut subscription = state.subscribe();
    assert_eq!((state.get(), set.get()), (0, 0));

    // A thousand changes, far faster than anything reads them.
    for n in 1..=1_000 {
        set.set(n);
    }
    assert_eq!(set.get(), 1_000);

    // Subscribers may skip states in between. They always end on the last.
    while *subscription.borrow_and_update() != 1_000 {
        tokio::time::timeout(Duration::from_secs(2), subscription.changed()).await.expect("the last state arrives").unwrap();
    }
    assert_eq!(state.clone().get(), 1_000);
}

#[tokio::test]
async fn setting_the_same_state_tells_nobody() {
    let (state, mut set) = rt::state(5u32);
    let mut subscription = state.subscribe();
    set.set(5);
    let woken = tokio::time::timeout(Duration::from_millis(50), subscription.changed()).await;
    assert!(woken.is_err(), "nothing changed, so nobody is woken");
}

#[test]
fn the_last_state_is_delivered_even_if_the_processor_goes_away() {
    let (state, mut set) = rt::state(1u32);
    set.set(2);
    drop(set);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while state.get() != 2 {
        assert!(std::time::Instant::now() < deadline, "the last state never arrived");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_measurement_is_one_number_of_any_plain_kind() {
    let (read, write) = rt::measure::<f32>();
    assert_eq!(read.get(), 0.0);
    write.set(-0.25);
    assert_eq!((read.get(), write.get()), (-0.25, -0.25));

    let (read, write) = rt::measure::<bool>();
    assert!(!read.get());
    write.set(true);
    assert!(read.clone().get());

    let (read, write) = rt::measure::<i64>();
    write.set(-9_000_000_000);
    assert_eq!(read.get(), -9_000_000_000);

    let (read, write) = rt::measure::<i32>();
    write.set(-3);
    assert_eq!(read.get(), -3);

    let (read, write) = rt::measure::<u64>();
    write.set(u64::MAX);
    assert_eq!(read.get(), u64::MAX);
}

#[test]
fn a_block_meter_reports_what_was_recorded() {
    let (meter, record) = rt::block_meter("gain");
    // 99 quick blocks (3 µs) and one slow one (9 ms), against a 5 ms budget.
    for _ in 0..99 {
        record.record(3_000, 5_000_000);
    }
    record.record(9_000_000, 5_000_000);

    let stats = meter.stats();
    assert_eq!((meter.name(), meter.latency_frames()), ("gain", 0));
    assert_eq!((stats.blocks, stats.over_budget), (100, 1));
    assert_eq!(stats.p50_micros, 4, "3 µs is in the bucket under 4");
    assert_eq!(stats.p99_micros, 16_384, "the slow block: 9 ms is under 16.384 ms");
    assert_eq!(stats.max_micros, 9_000.0);
    assert!((stats.load_percent - 1.8594).abs() < 0.0001);
    assert_eq!(stats.peak_load_percent, 180.0);

    assert_eq!(record.time(5_000_000, || 21 * 2), 42);
    assert_eq!(meter.stats().blocks, 101);
}

#[test]
fn the_real_time_side_never_touches_the_allocator() {
    let (send, mut commands) = rt::commands::<u64>(64);
    let (write, mut schedule) = rt::latest(Vec::<u64>::new());
    let (state, mut set_state) = rt::state(0u64);
    let (level, set_level) = rt::measure::<f32>();
    let (meter, record) = rt::block_meter("everything");
    static DONE: AtomicBool = AtomicBool::new(false);

    // The control side, as busy as it can be, on another thread.
    let control = std::thread::spawn(move || {
        let mut n = 0u64;
        while !DONE.load(Ordering::Relaxed) {
            n += 1;
            let _ = send.send(n);
            write.write((0..n % 200).collect());
            write.write_with(|buffer| {
                buffer.clear();
                buffer.extend(0..n % 50);
            });
            std::hint::black_box((state.get(), level.get(), meter.stats()));
        }
    });

    let (mut received, mut read) = (0u64, 0usize);
    rt::assert_no_alloc(|| {
        for block in 0..20_000u64 {
            record.time(5_000_000, || {
                received += commands.drain().count() as u64;
                read += schedule.read().len();
                set_state.set(block);
                set_level.set(block as f32);
            });
        }
    });

    DONE.store(true, Ordering::Relaxed);
    control.join().unwrap();
    assert!(received > 0 && read > 0, "and it really was exchanging: {received} commands, {read} values");
}

#[test]
fn what_the_real_time_side_gives_back_is_freed_on_the_control_side() {
    let (mut collector, mut give_back) = rt::give_back::<Box<[u64; 64]>>(2);
    let (send, mut boxes) = rt::commands::<Box<[u64; 64]>>(2);
    let mut current = Box::new([0u64; 64]);

    for round in 1..=50u64 {
        // The control side: room for the old one to come back, then the new one.
        collector.reserve().unwrap();
        send.send(Box::new([round; 64])).unwrap();
        // The real-time side swaps it in and gives the old one back: no allocation, no free.
        rt::assert_no_alloc(|| {
            let new = boxes.pop().expect("sent");
            give_back.give(std::mem::replace(&mut current, new));
        });
        assert_eq!(collector.collect(), 1);
    }
    assert_eq!((current[0], collector.in_flight()), (50, 0));
}

#[test]
fn the_control_side_is_told_when_too_much_is_out() {
    let (mut collector, mut give_back) = rt::give_back::<Box<u8>>(2);
    collector.reserve().unwrap();
    collector.reserve().unwrap();
    assert_eq!(collector.reserve(), Err(rt::Busy { in_flight: 2 }), "nothing has come back");

    give_back.give(Box::new(1));
    assert_eq!(collector.reserve(), Ok(()), "reserving collects first");
    assert_eq!(collector.in_flight(), 2);
}

#[test]
fn a_host_sets_the_latency_of_a_processor_it_runs_behind_dyn() {
    let (meter, record) = rt::block_meter("reverb");
    record.set_latency(256);
    assert_eq!(meter.latency_frames(), 256);
}

#[test]
fn allocations_are_counted_per_thread() {
    let ((), calls) = rt::allocator_calls(|| drop(std::hint::black_box(vec![1u8; 16])));
    assert_eq!(calls, 2, "one allocation and one free");
}

#[test]
#[should_panic(expected = "allocated or freed 2 time(s)")]
fn allocating_where_it_must_not_fails_the_test() {
    rt::assert_no_alloc(|| drop(std::hint::black_box(Box::new(7u64))));
}
