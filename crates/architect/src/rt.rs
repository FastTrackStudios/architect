//! What crosses between a real-time thread and everything else.
//!
//! A real-time loop (an audio block, a video frame, a lighting tick) is
//! built as two halves: a **processor** that one thread owns and calls on
//! time, and a **controller** that everything else holds. They never share a
//! lock. Each thing that crosses is one of four kinds, and each kind has one
//! right mechanism:
//!
//! | Kind | Example | Function | Inside |
//! |---|---|---|---|
//! | A **command**: do this once, in order | play, seek | [`commands`] | `rtrb` |
//! | A **value** going in: only the latest matters | a schedule, a mix | [`latest`] | `triple_buffer` |
//! | **State** coming out: only the latest matters, and subscribers are woken | the transport | [`state`] | `triple_buffer`, one small thread, `tokio::sync::watch` |
//! | A **measurement**: one number, read at the reader's own pace | a peak, a count | [`measure`] | an atomic |
//!
//! And one for memory: what the real-time side is finished with goes back
//! to be freed on the control side, through [`give_back`].
//!
//! Every function returns `(control side, real-time side)`. The real-time
//! side never allocates, frees, locks or waits.
//!
//! # `#[architect::processor]`
//!
//! Write a struct whose fields say how each thing crosses, and the pair is
//! generated:
//!
//! ```
//! #[derive(Debug, Clone, Copy, PartialEq)]
//! pub enum Action { Mute, Unmute }
//!
//! /// A gain stage.
//! #[architect::processor(name = "gain")]
//! pub struct Gain {
//!     /// Mute and unmute. Private: callers go through `execute` below.
//!     #[command(capacity = 16)]
//!     actions: Action,
//!     /// The level to aim for.
//!     #[value]
//!     pub level: f32,
//!     /// Whether it's muted.
//!     #[state]
//!     pub muted: bool,
//!     /// The loudest sample in the last block.
//!     #[measure]
//!     pub peak: f32,
//!     /// How many actions were sent (the controller's own).
//!     #[control]
//!     #[init(0)]
//!     sent: u64,
//!     /// The level right now, gliding to the target (the processor's own).
//!     #[init(1.0)]
//!     current: f32,
//! }
//!
//! // You write what a block does...
//! impl GainProcessor {
//!     pub fn process(&mut self, block: &mut [f32]) {
//!         while let Some(action) = self.actions.pop() {
//!             self.muted.set(action == Action::Mute);
//!         }
//!         let target = if self.muted.get() { 0.0 } else { *self.level.read() };
//!         let mut peak = 0.0_f32;
//!         for sample in block {
//!             self.current += (target - self.current) * 0.5;
//!             *sample *= self.current;
//!             peak = peak.max(sample.abs());
//!         }
//!         self.peak.set(peak);
//!     }
//! }
//!
//! // ...and anything the controller does beyond the generated methods.
//! impl GainController {
//!     pub fn execute(&self, action: Action) -> bool {
//!         let mut sent = self.sent.lock(); // held across the send: one step
//!         let queued = self.send_actions(action).is_ok();
//!         *sent += u64::from(queued);
//!         queued
//!     }
//! }
//!
//! // Starting values are the arguments, in declaration order: `level`, then `muted`.
//! let (controller, mut processor) = Gain::pair(1.0, false);
//!
//! controller.set_level(0.5);            // any thread
//! controller.execute(Action::Mute);
//!
//! let mut block = [1.0_f32; 4];
//! processor.process(&mut block);        // the real-time thread
//! assert_eq!(block, [0.5, 0.25, 0.125, 0.0625]);
//! assert_eq!(controller.peak(), 0.5);
//! ```
//!
//! From `struct Gain` you get `GainProcessor`, `GainController` (`Clone`),
//! `Gain::pair(..)`, and `impl Processor for GainProcessor`.
//!
//! | A field marked | Is, in the processor | Is, in the controller | Controller methods |
//! |---|---|---|---|
//! | `#[command]` (or `#[command(capacity = 64)]`) | [`CommandReceiver<T>`] | [`CommandSender<T>`] | `send_<field>(T)` |
//! | `#[value]` | [`LatestReader<T>`] | [`LatestWriter<T>`] | `set_<field>(T)`, `set_<field>_with(\|buffer\| ..)` |
//! | `#[state]` | [`StateWriter<T>`] | [`StateReader<T>`] | `<field>()`, `subscribe_<field>()`, `wait_for_<field>(T, within)`; and `<field>()` on the processor |
//! | `#[measure]` | [`MeasureWriter<T>`] | [`MeasureReader<T>`] | `<field>()` |
//! | `#[control]` | (absent) | [`Shared<T>`] | none: lock it in your own methods |
//! | (nothing) | `T` | (absent) | none |
//!
//! The rules:
//!
//! - **A generated method has the field's visibility.** A private
//!   `#[command]` can only be sent from your own `impl` block, which is how
//!   a controller keeps one checked way in.
//! - **Starting values are `pair`'s arguments, in declaration order**, for
//!   every field that holds a value (`#[value]`, `#[state]`, `#[control]`
//!   and plain fields). `#[init(expr)]` on a field gives its starting value
//!   in place; later ones may use earlier fields' names. A command queue
//!   starts empty and a measurement starts at zero.
//! - **Doc comments on a field become the docs of its methods.**
//! - **`timed(budget_nanos, |p| p.process(..))`** on the processor runs one
//!   block and records how long it took; `controller.meter()` is the handle
//!   a host reports from ([`Meter`]: the name, the declared delay, the block
//!   times).
//! - **`latency = <expr>`** in the attribute says how many frames the
//!   processor delays its output by; it may use `self`.
//!
//! A type that can't cross the way it's marked is a compile error on the field:
//!
//! ```compile_fail
//! #[architect::processor]
//! pub struct Meter {
//!     /// error: `String` can't be a `#[measure]`
//!     #[measure]
//!     label: String,
//! }
//! ```
//!
//! ```compile_fail
//! #[architect::processor]
//! pub struct Player {
//!     /// error: `Vec<u8>` can't be a `#[state]` (it would allocate on the real-time thread)
//!     #[state]
//!     notes: Vec<u8>,
//! }
//! ```
//!
//! ```compile_fail
//! #[architect::processor]
//! pub struct Player {
//!     /// error: a field crosses one way
//!     #[command]
//!     #[state]
//!     playing: bool,
//! }
//! ```
//!
//! # Proving "never allocates"
//!
//! ```ignore
//! architect::rt::count_allocations!();   // once, at the top of the test file
//!
//! #[test]
//! fn processing_never_touches_the_allocator() {
//!     let (_controller, mut processor) = Gain::pair(1.0, false);
//!     architect::rt::assert_no_alloc(|| processor.process(&mut [0.0; 256]));
//! }
//! ```
//!
//! [`assert_no_alloc`] counts allocations **and frees**, on the calling
//! thread only, so the test can change things from another thread meanwhile.
//!
//! # By hand
//!
//! The crossings are also plain functions:
//!
//! ```
//! use architect::rt;
//!
//! let (send, mut actions) = rt::commands::<&str>(8);
//! let (level, level_now) = rt::measure::<f32>();
//!
//! send.send("play").unwrap();           // any thread
//! assert_eq!(actions.pop(), Some("play")); // the real-time thread
//! level_now.set(0.5);
//! assert_eq!(level.get(), 0.5);
//! ```

use std::{
    boxed::Box,
    cell::Cell,
    fmt,
    future::Future,
    pin::pin,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
    thread_local,
    time::{Duration, Instant},
};

use tokio::sync::watch;

pub use crate::Processor;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic elsewhere mustn't stop the control side from working.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ── commands: control → real-time, each one once, in order ──────────────

/// A queue of commands into a real-time thread. Each one arrives once, in
/// the order sent. `capacity` is how many can wait between two blocks.
pub fn commands<T: Send>(capacity: usize) -> (CommandSender<T>, CommandReceiver<T>) {
    let (producer, consumer) = rtrb::RingBuffer::new(capacity);
    (CommandSender(Arc::new(Mutex::new(producer))), CommandReceiver(consumer))
}

/// The queue was full: the real-time thread hasn't caught up. The command
/// comes back, so nothing is lost.
#[derive(thiserror::Error)]
#[error("the command queue is full")]
pub struct Full<T>(pub T);

impl<T> fmt::Debug for Full<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Full(..)")
    }
}

/// The control side of [`commands`]. Clone it anywhere.
pub struct CommandSender<T>(Arc<Mutex<rtrb::Producer<T>>>);

impl<T> Clone for CommandSender<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> CommandSender<T> {
    /// Queue a command for the next block.
    pub fn send(&self, command: T) -> Result<(), Full<T>> {
        self.lock().send(command)
    }

    /// Hold the way in while you decide: check something, send, and update
    /// your own record, with no other sender in between.
    pub fn lock(&self) -> SendGuard<'_, T> {
        SendGuard(lock(&self.0))
    }
}

/// The way in, held. See [`CommandSender::lock`].
pub struct SendGuard<'a, T>(MutexGuard<'a, rtrb::Producer<T>>);

impl<T> SendGuard<'_, T> {
    pub fn send(&mut self, command: T) -> Result<(), Full<T>> {
        self.0.push(command).map_err(|rtrb::PushError::Full(command)| Full(command))
    }

    /// Whether there's room for another command.
    pub fn has_room(&self) -> bool {
        !self.0.is_full()
    }
}

/// The real-time side of [`commands`].
pub struct CommandReceiver<T>(rtrb::Consumer<T>);

impl<T> CommandReceiver<T> {
    /// The next command, if one is waiting. Real-time safe.
    pub fn pop(&mut self) -> Option<T> {
        self.0.pop().ok()
    }

    /// Every command waiting now, in order. Real-time safe.
    pub fn drain(&mut self) -> impl Iterator<Item = T> + '_ {
        std::iter::from_fn(|| self.pop())
    }
}

// ── latest: control → real-time, only the newest matters ────────────────

/// A value going into a real-time thread, where only the newest matters.
/// Writing can't fail and never waits; if ten are written during one block,
/// the reader sees the tenth.
///
/// Inside is a triple buffer: three copies that the two sides swap. The
/// real-time side never copies, allocates or frees.
pub fn latest<T: Clone + Send>(initial: T) -> (LatestWriter<T>, LatestReader<T>) {
    let (input, output) = triple_buffer::triple_buffer(&initial);
    (LatestWriter(Arc::new(Mutex::new(input))), LatestReader(output))
}

/// The control side of [`latest`]. Clone it anywhere.
pub struct LatestWriter<T: Send>(Arc<Mutex<triple_buffer::Input<T>>>);

impl<T: Send> Clone for LatestWriter<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Send> LatestWriter<T> {
    /// Publish a new value. The one it replaces is dropped here, on the
    /// control side.
    pub fn write(&self, value: T) {
        lock(&self.0).write(value);
    }

    /// Build the new value inside a buffer that's reused, then publish it.
    /// For a `Vec` this avoids allocating each time: `clear()` it and fill
    /// it.
    ///
    /// The buffer holds an **older** value, not the last one written (the
    /// three copies take turns). Replace everything in it.
    pub fn write_with(&self, fill: impl FnOnce(&mut T)) {
        let mut input = lock(&self.0);
        fill(input.input_buffer_mut());
        input.publish();
    }
}

/// The real-time side of [`latest`].
pub struct LatestReader<T: Send>(triple_buffer::Output<T>);

impl<T: Send> LatestReader<T> {
    /// The newest value. Taking a new one is a swap, not a copy. Real-time safe.
    pub fn read(&mut self) -> &T {
        self.0.read()
    }

    /// Whether a newer value is waiting for the next [`read`](Self::read).
    pub fn updated(&self) -> bool {
        self.0.updated()
    }
}

// ── state: real-time → control, only the newest matters, pushed ─────────

/// State coming out of a real-time thread. The control side can read the
/// latest at any time, or subscribe and be woken when it changes: nobody
/// polls.
///
/// A change can't be lost, however slow the readers are: the value crosses
/// in a slot that's overwritten, not a queue that fills. Readers may skip
/// states in between. They always end on the last.
///
/// One small thread (the pump) moves the latest state into a
/// `tokio::sync::watch` channel, so subscribers are woken. It sleeps until
/// the real-time side wakes it, and exits when either side is gone. A read
/// ([`StateReader::get`]) doesn't wait for the pump: it takes what the last
/// finished `set` wrote, so a caller that drives the blocks itself (an
/// offline render, a test) reads the state its last block left.
///
/// `T` is `Copy`, so setting it can't allocate.
pub fn state<T: StateValue>(initial: T) -> (StateReader<T>, StateWriter<T>) {
    let (input, output) = triple_buffer::triple_buffer(&initial);
    let (publish, subscribe) = watch::channel(initial);
    let published = Arc::new(Published { latest: Mutex::new(output), publish });
    let alive = Arc::new(());
    let writer_alive: Weak<()> = Arc::downgrade(&alive);

    let pump_published = Arc::clone(&published);
    let pump = thread::Builder::new()
        .name("architect-state-pump".into())
        .spawn(move || {
            let published = pump_published;
            loop {
                published.catch_up();
                // Nobody left to tell, or nothing more to say.
                if published.publish.is_closed() || writer_alive.strong_count() == 0 {
                    published.catch_up();
                    break;
                }
                // Sleeps until the real-time side unparks it. The timeout
                // only notices that one side has gone away.
                thread::park_timeout(Duration::from_millis(250));
            }
        })
        .expect("start the state pump thread")
        .thread()
        .clone();

    (
        StateReader { subscribe, published },
        StateWriter { current: initial, latest: input, pump, _alive: alive },
    )
}

/// The control side's end of the slot, shared by the pump and every reader.
/// Only the control side locks it; the real-time side writes the other end.
struct Published<T: Send> {
    latest: Mutex<triple_buffer::Output<T>>,
    publish: watch::Sender<T>,
}

impl<T: Copy + Send> Published<T> {
    /// Move what the real-time side last wrote, if it's new, into the
    /// channel (waking subscribers). Under the lock, so two callers can't
    /// publish out of order.
    fn catch_up(&self) {
        let mut latest = lock(&self.latest);
        if latest.updated() {
            self.publish.send_replace(*latest.read());
        }
    }
}

/// What [`state`] can carry: plain `Copy` data that can be compared.
/// Implemented for every type that qualifies.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be a `#[state]`",
    note = "state is `Copy + PartialEq + Send + Sync`, so setting it on the real-time thread can't allocate. Keep heap data on the control side and publish a small `Copy` summary of it"
)]
pub trait StateValue: Copy + PartialEq + Send + Sync + 'static {}
impl<T: Copy + PartialEq + Send + Sync + 'static> StateValue for T {}

/// The real-time side of [`state`].
pub struct StateWriter<T: Send> {
    current: T,
    latest: triple_buffer::Input<T>,
    pump: Thread,
    _alive: Arc<()>,
}

impl<T: Copy + PartialEq + Send> StateWriter<T> {
    /// The state as last set. Real-time safe.
    pub fn get(&self) -> T {
        self.current
    }

    /// Set the state. Does nothing if it's unchanged; otherwise publishes it
    /// and wakes the pump. Real-time safe: the one system call is waking a
    /// thread that's already asleep, and it never waits.
    pub fn set(&mut self, state: T) {
        if state != self.current {
            self.current = state;
            self.latest.write(state);
            self.pump.unpark();
        }
    }
}

/// The control side of [`state`]. Clone it anywhere.
pub struct StateReader<T: Send> {
    subscribe: watch::Receiver<T>,
    published: Arc<Published<T>>,
}

impl<T: Send> Clone for StateReader<T> {
    fn clone(&self) -> Self {
        StateReader { subscribe: self.subscribe.clone(), published: Arc::clone(&self.published) }
    }
}

impl<T: Copy + Send> StateReader<T> {
    /// The latest state: what the last `set` that has returned wrote, on
    /// whatever thread made it. Never waits for the pump.
    pub fn get(&self) -> T {
        self.published.catch_up();
        *self.subscribe.borrow()
    }

    /// The state as a channel: `changed().await` returns when it changes.
    /// It starts from the latest.
    pub fn subscribe(&self) -> watch::Receiver<T> {
        self.published.catch_up();
        self.subscribe.clone()
    }

    /// Block this thread until the state is `value`, for at most `within`.
    /// `false` if it wasn't by then, or the real-time side is gone first.
    ///
    /// For a test that drives the processor by hand: set the state in a
    /// block, then wait here for what the processor set
    /// (`processor.<field>()`) to reach subscribers. It wakes the moment it
    /// does: no sleep, and no async runtime needed.
    pub fn wait_for(&self, value: T, within: Duration) -> bool
    where
        T: PartialEq,
    {
        let deadline = Instant::now() + within;
        let mut receiver = self.subscribe();
        let waker = Waker::from(Arc::new(Unpark(thread::current())));
        let mut context = Context::from_waker(&waker);
        loop {
            if *receiver.borrow_and_update() == value {
                return true;
            }
            let closed = {
                let mut changed = pin!(receiver.changed());
                loop {
                    match changed.as_mut().poll(&mut context) {
                        Poll::Ready(result) => break result.is_err(),
                        Poll::Pending => match deadline.checked_duration_since(Instant::now()) {
                            Some(left) if !left.is_zero() => thread::park_timeout(left),
                            _ => return false,
                        },
                    }
                }
            };
            if closed {
                return *receiver.borrow() == value;
            }
        }
    }
}

/// Wakes a thread blocked in [`StateReader::wait_for`].
struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

// ── measure: real-time → control, one number ────────────────────────────

/// A number that fits in an atomic: `u32`, `u64`, `i32`, `i64`, `f32`,
/// `f64` or `bool`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be a `#[measure]`",
    note = "a measurement is one number in an atomic: u32, u64, i32, i64, f32, f64 or bool. For anything larger, use `#[state]`"
)]
pub trait Measurable: Copy + Send + 'static {
    #[doc(hidden)]
    fn to_bits(self) -> u64;
    #[doc(hidden)]
    fn from_bits(bits: u64) -> Self;
}

macro_rules! measurable {
    ($($ty:ty: $to:expr, $from:expr;)*) => {$(
        impl Measurable for $ty {
            fn to_bits(self) -> u64 { ($to)(self) }
            fn from_bits(bits: u64) -> Self { ($from)(bits) }
        }
    )*};
}
measurable! {
    u32: u64::from, |b| b as u32;
    u64: |v| v, |b| b;
    i32: |v: i32| v as u32 as u64, |b| b as u32 as i32;
    i64: |v: i64| v as u64, |b| b as i64;
    f32: |v: f32| u64::from(v.to_bits()), |b| f32::from_bits(b as u32);
    f64: f64::to_bits, f64::from_bits;
    bool: u64::from, |b| b != 0;
}

/// One number written by a real-time thread and read by anyone, at their
/// own pace. It starts at zero (`false` for a `bool`).
pub fn measure<T: Measurable>() -> (MeasureReader<T>, MeasureWriter<T>) {
    let bits = Arc::new(AtomicU64::new(T::to_bits(T::from_bits(0))));
    (MeasureReader(bits.clone(), std::marker::PhantomData), MeasureWriter(bits, std::marker::PhantomData))
}

/// The real-time side of [`measure`].
pub struct MeasureWriter<T>(Arc<AtomicU64>, std::marker::PhantomData<T>);

impl<T: Measurable> MeasureWriter<T> {
    /// Real-time safe.
    pub fn set(&self, value: T) {
        self.0.store(value.to_bits(), Relaxed);
    }

    /// What was last set. Real-time safe.
    pub fn get(&self) -> T {
        T::from_bits(self.0.load(Relaxed))
    }
}

/// The control side of [`measure`]. Clone it anywhere.
pub struct MeasureReader<T>(Arc<AtomicU64>, std::marker::PhantomData<T>);

impl<T> Clone for MeasureReader<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), std::marker::PhantomData)
    }
}

impl<T: Measurable> MeasureReader<T> {
    pub fn get(&self) -> T {
        T::from_bits(self.0.load(Relaxed))
    }
}

#[doc(hidden)]
pub fn __read_measure<T: Measurable>(reader: &MeasureReader<T>) -> T {
    reader.get()
}

// ── the controller's own ────────────────────────────────────────────────

/// Something only the control side holds, shared by every clone of a
/// controller (a `#[control]` field). The processor never sees it.
pub struct Shared<T>(Arc<Mutex<T>>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Shared<T> {
    pub fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(value)))
    }

    /// Hold it. While you do, no other clone of the controller can: check,
    /// send a command and update it as one step.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        lock(&self.0)
    }
}

// ── give back: real-time → control, memory to free ──────────────────────

/// A way back for what the real-time side has finished with (a replaced
/// schedule, a removed processor, an old buffer), so it's freed on the
/// control side and never on the real-time thread.
///
/// The bound is built in: the control side [`reserve`](Collector::reserve)s
/// a place before it hands the real-time side anything that will come back,
/// and is told [`Busy`] once `capacity` are out. So the queue back always
/// has room, and [`GiveBack::give`] never fails and never frees.
///
/// ```
/// use architect::rt;
///
/// let (mut collector, mut give_back) = rt::give_back::<Box<[f32]>>(2);
/// let (send, mut buffers) = rt::commands::<Box<[f32]>>(2);
///
/// collector.reserve().unwrap();                  // the control side: room for it to come back
/// send.send(vec![0.0; 256].into()).unwrap();
///
/// let mut current: Box<[f32]> = vec![0.0; 64].into();
/// if let Some(new) = buffers.pop() {             // the real-time thread
///     give_back.give(std::mem::replace(&mut current, new));
/// }
///
/// assert_eq!(collector.collect(), 1);            // the old buffer is freed here
/// assert_eq!(collector.in_flight(), 0);
/// ```
pub fn give_back<T: Send>(capacity: usize) -> (Collector<T>, GiveBack<T>) {
    let (producer, consumer) = rtrb::RingBuffer::new(capacity);
    (Collector { returns: consumer, in_flight: 0, capacity }, GiveBack(producer))
}

/// `capacity` things are already out to the real-time side: collect what
/// comes back (or wait for its next block) before handing it more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{in_flight} given to the real-time side haven't come back yet")]
pub struct Busy {
    pub in_flight: usize,
}

/// The control side of [`give_back`]: it frees what comes back.
pub struct Collector<T> {
    returns: rtrb::Consumer<T>,
    in_flight: usize,
    capacity: usize,
}

impl<T> Collector<T> {
    /// Make room for one more thing to come back, before handing the
    /// real-time side what it will replace. Collects first; [`Busy`] when
    /// `capacity` are still out.
    pub fn reserve(&mut self) -> Result<(), Busy> {
        self.collect();
        if self.in_flight >= self.capacity {
            return Err(Busy { in_flight: self.in_flight });
        }
        self.in_flight += 1;
        Ok(())
    }

    /// Free everything that has come back, here. Returns how many. Call it
    /// on a timer too, so memory is freed when nothing is being changed.
    pub fn collect(&mut self) -> usize {
        let mut collected = 0;
        while let Ok(returned) = self.returns.pop() {
            drop(returned);
            collected += 1;
        }
        self.in_flight = self.in_flight.saturating_sub(collected);
        collected
    }

    /// How many places are reserved and not yet collected.
    pub fn in_flight(&self) -> usize {
        self.in_flight
    }
}

/// The real-time side of [`give_back`].
pub struct GiveBack<T>(rtrb::Producer<T>);

impl<T> GiveBack<T> {
    /// Send `finished` back to be freed. Real-time safe: never allocates,
    /// frees or waits. There's room for everything the control side
    /// reserved; given more than that, the extra is dropped here, which
    /// frees on this thread, so don't.
    pub fn give(&mut self, finished: T) {
        if let Err(rtrb::PushError::Full(finished)) = self.0.push(finished) {
            drop(finished);
        }
    }
}

// ── block meter: how long each block took ───────────────────────────────

const BUCKETS: usize = 32;

#[derive(Default)]
struct BlockTotals {
    blocks: AtomicU64,
    total_nanos: AtomicU64,
    total_budget_nanos: AtomicU64,
    budget_nanos: AtomicU64,
    max_nanos: AtomicU64,
    over_budget: AtomicU64,
    latency_frames: AtomicU32,
    /// Which one this is, when there are many of a kind. Control side only.
    label: Mutex<Option<Arc<str>>>,
    /// `buckets[n]` counts blocks that took under 2ⁿ microseconds (and not under 2ⁿ⁻¹).
    buckets: [AtomicU64; BUCKETS],
}

/// A stopwatch for one processor: the recorder for the real-time thread,
/// the [`Meter`] for whoever reports. `#[architect::processor]` makes one
/// for every processor.
pub fn block_meter(name: &'static str) -> (Meter, BlockRecorder) {
    let totals = Arc::new(BlockTotals::default());
    (Meter { name, totals: totals.clone() }, BlockRecorder(totals))
}

/// The real-time side of [`block_meter`].
pub struct BlockRecorder(Arc<BlockTotals>);

impl BlockRecorder {
    /// Record one block that took `nanos`, against a budget of
    /// `budget_nanos` (the block's own length in time). Real-time safe: a
    /// few atomic adds.
    pub fn record(&self, nanos: u64, budget_nanos: u64) {
        let totals = &self.0;
        totals.blocks.fetch_add(1, Relaxed);
        totals.total_nanos.fetch_add(nanos, Relaxed);
        totals.total_budget_nanos.fetch_add(budget_nanos, Relaxed);
        totals.budget_nanos.store(budget_nanos, Relaxed);
        totals.max_nanos.fetch_max(nanos, Relaxed);
        if nanos > budget_nanos {
            totals.over_budget.fetch_add(1, Relaxed);
        }
        let micros = nanos / 1_000;
        let bucket = (u64::BITS - micros.leading_zeros()) as usize; // 0 for under 1 µs
        totals.buckets[bucket.min(BUCKETS - 1)].fetch_add(1, Relaxed);
    }

    /// Time `work` and record it. Reading the clock isn't a system call.
    #[inline]
    pub fn time<R>(&self, budget_nanos: u64, work: impl FnOnce() -> R) -> R {
        let began = Instant::now();
        let result = work();
        self.record(began.elapsed().as_nanos() as u64, budget_nanos);
        result
    }

    /// Say how many frames the processor delays its output by, for the
    /// [`Meter`] to report. A host that runs processors behind `dyn` (a
    /// graph) reads each one's latency once and sets it here; [`Timed`] and
    /// generated processors set it on every block.
    pub fn set_latency(&self, frames: u32) {
        self.0.latency_frames.store(frames, Relaxed);
    }

    /// The reporting side of this recorder, under `name`.
    pub fn meter(&self, name: &'static str) -> Meter {
        Meter { name, totals: self.0.clone() }
    }
}

/// Something on a real-time thread that's timed: it can hand out its
/// [`Meter`]. Generated processors and [`Timed`] both are.
pub trait Metered {
    fn meter(&self) -> Meter;
}

/// A hand-written processor with a stopwatch round it, so it's measured
/// like a generated one. The name and the delay come from its
/// [`Processor`] impl.
///
/// ```
/// use architect::rt::{self, Metered, Processor};
///
/// struct Doubler;
/// impl Processor for Doubler {
///     const NAME: &'static str = "doubler";
/// }
/// impl Doubler {
///     fn process(&mut self, sample: f32) -> f32 { sample * 2.0 }
/// }
///
/// let mut doubler = rt::timed(Doubler);
/// let budget_nanos = 5_333_333; // 256 frames at 48 kHz
/// assert_eq!(doubler.timed(budget_nanos, |doubler| doubler.process(0.25)), 0.5);
/// assert_eq!((doubler.meter().name(), doubler.meter().stats().blocks), ("doubler", 1));
/// ```
pub struct Timed<P> {
    processor: P,
    recorder: BlockRecorder,
}

/// Put a stopwatch round a hand-written processor. See [`Timed`].
pub fn timed<P: Processor>(processor: P) -> Timed<P> {
    let (_, recorder) = block_meter(P::NAME);
    Timed { processor, recorder }
}

impl<P: Processor> Timed<P> {
    /// Do one block's work and record how long it took, against
    /// `budget_nanos` (the block's own length in time). Real-time safe.
    #[inline]
    pub fn timed<R>(&mut self, budget_nanos: u64, work: impl FnOnce(&mut P) -> R) -> R {
        let began = Instant::now();
        let result = work(&mut self.processor);
        self.recorder.record(began.elapsed().as_nanos() as u64, budget_nanos);
        self.recorder.set_latency(self.processor.latency_frames());
        result
    }
}

impl<P: Processor> Metered for Timed<P> {
    fn meter(&self) -> Meter {
        self.recorder.meter(P::NAME)
    }
}

/// The meters of everything on one real-time thread, in the order it runs.
/// Each processor is added as it's put in place, so the list a host reports
/// can't drift from what actually runs:
///
/// ```
/// # use architect::rt::{self, Processor};
/// # struct Doubler; impl Processor for Doubler { const NAME: &'static str = "doubler"; }
/// # struct Chain { doubler: rt::Timed<Doubler> }
/// let mut meters = rt::Meters::new();
/// let chain = Chain { doubler: meters.add(rt::timed(Doubler)) };
/// # let _ = chain.doubler;
/// assert_eq!(meters.into_vec()[0].name(), "doubler");
/// ```
#[derive(Default)]
pub struct Meters(std::vec::Vec<Meter>);

impl Meters {
    pub fn new() -> Self {
        Self::default()
    }

    /// Note `processor`'s meter and hand the processor straight back.
    pub fn add<P: Metered>(&mut self, processor: P) -> P {
        self.0.push(processor.meter());
        processor
    }

    /// A meter that isn't a processor's: the whole thread, how late it was woken.
    pub fn push(&mut self, meter: Meter) {
        self.0.push(meter);
    }

    pub fn into_vec(self) -> std::vec::Vec<Meter> {
        self.0
    }
}

/// One processor's measurements, for whoever reports them. Clone it anywhere.
#[derive(Clone)]
pub struct Meter {
    name: &'static str,
    totals: Arc<BlockTotals>,
}

impl Meter {
    /// The processor's name ([`Processor::NAME`]): what kind it is.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Say which one this is, when a host runs many of a kind (a graph's
    /// gains): `"vocal gain"`, a node id. Every clone of this meter, and
    /// every meter from the same recorder, sees it. The real-time side
    /// never touches it.
    pub fn set_label(&self, label: impl Into<Arc<str>>) {
        *lock(&self.totals.label) = Some(label.into());
    }

    /// The label set with [`set_label`](Self::set_label), if any.
    pub fn label(&self) -> Option<Arc<str>> {
        lock(&self.totals.label).clone()
    }

    /// What the processor last said it delays its output by.
    pub fn latency_frames(&self) -> u32 {
        self.totals.latency_frames.load(Relaxed)
    }

    /// The numbers so far.
    pub fn stats(&self) -> BlockStats {
        let totals = &self.totals;
        let blocks = totals.blocks.load(Relaxed);
        let mut counts = [0u64; BUCKETS];
        for (count, bucket) in counts.iter_mut().zip(&totals.buckets) {
            *count = bucket.load(Relaxed);
        }
        // The upper edge of the bucket that holds the given share of blocks.
        let percentile = |share: f64| {
            let (mut seen, target) = (0u64, (blocks as f64 * share) as u64);
            for (n, count) in counts.iter().enumerate() {
                seen += count;
                if seen > target {
                    return 1u64 << n;
                }
            }
            0
        };
        let share = |nanos: u64, of: u64| if of == 0 { 0.0 } else { nanos as f64 / of as f64 * 100.0 };
        BlockStats {
            blocks,
            load_percent: share(totals.total_nanos.load(Relaxed), totals.total_budget_nanos.load(Relaxed)),
            peak_load_percent: share(totals.max_nanos.load(Relaxed), totals.budget_nanos.load(Relaxed)),
            mean_micros: if blocks == 0 { 0.0 } else { totals.total_nanos.load(Relaxed) as f64 / blocks as f64 / 1_000.0 },
            p50_micros: percentile(0.50),
            p99_micros: percentile(0.99),
            max_micros: totals.max_nanos.load(Relaxed) as f64 / 1_000.0,
            over_budget: totals.over_budget.load(Relaxed),
        }
    }
}

/// A processor's numbers at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct BlockStats {
    pub blocks: u64,
    /// How much of the time available was used, on average: 100 would mean
    /// every block took its whole budget. What a DAW shows as "CPU".
    pub load_percent: f64,
    /// The same for the single longest block.
    pub peak_load_percent: f64,
    pub mean_micros: f64,
    /// Half of all blocks took less than this.
    pub p50_micros: u64,
    /// 99 in 100 blocks took less than this.
    pub p99_micros: u64,
    pub max_micros: f64,
    /// Blocks that took longer than their budget: each is an audible glitch.
    pub over_budget: u64,
}

// ── proving "never allocates" ───────────────────────────────────────────

thread_local! {
    static ALLOCATOR_CALLS: Cell<u64> = const { Cell::new(0) };
}

#[doc(hidden)]
pub fn __count_allocator_call() {
    let _ = ALLOCATOR_CALLS.try_with(|calls| calls.set(calls.get() + 1));
}

fn allocator_calls_so_far() -> u64 {
    ALLOCATOR_CALLS.with(Cell::get)
}

/// Run `work` and count the times **this thread** called the allocator,
/// allocations and frees alike. Other threads aren't counted, so a test
/// can hammer the control side from another thread meanwhile.
///
/// The test binary must contain [`count_allocations!`](crate::rt::count_allocations) once.
#[track_caller]
pub fn allocator_calls<R>(work: impl FnOnce() -> R) -> (R, u64) {
    // Make sure something is counting, or "0 calls" would mean nothing.
    let probe = allocator_calls_so_far();
    drop(std::hint::black_box(Box::new(0u8)));
    assert!(
        allocator_calls_so_far() > probe,
        "nothing is counting allocations: put `architect::rt::count_allocations!();` at the top of this test file"
    );
    let before = allocator_calls_so_far();
    let result = work();
    (result, allocator_calls_so_far() - before)
}

/// Run `work` and fail if this thread allocated or freed anything.
///
/// ```ignore
/// architect::rt::count_allocations!();
///
/// #[test]
/// fn processing_never_touches_the_allocator() {
///     let (controller, mut processor) = Gain::pair();
///     architect::rt::assert_no_alloc(|| processor.process(&mut [0.0; 256]));
/// }
/// ```
#[track_caller]
pub fn assert_no_alloc<R>(work: impl FnOnce() -> R) -> R {
    let (result, calls) = allocator_calls(work);
    assert_eq!(calls, 0, "this thread allocated or freed {calls} time(s) where it must not");
    result
}

/// Install an allocator that counts calls per thread, for
/// [`assert_no_alloc`] and [`allocator_calls`]. Once per test binary, at
/// the top of the file.
#[doc(hidden)]
#[macro_export]
macro_rules! __count_allocations {
    () => {
        struct __ArchitectCountingAllocator;

        unsafe impl ::std::alloc::GlobalAlloc for __ArchitectCountingAllocator {
            unsafe fn alloc(&self, layout: ::std::alloc::Layout) -> *mut u8 {
                $crate::rt::__count_allocator_call();
                unsafe { ::std::alloc::GlobalAlloc::alloc(&::std::alloc::System, layout) }
            }
            unsafe fn dealloc(&self, pointer: *mut u8, layout: ::std::alloc::Layout) {
                $crate::rt::__count_allocator_call();
                unsafe { ::std::alloc::GlobalAlloc::dealloc(&::std::alloc::System, pointer, layout) }
            }
            unsafe fn realloc(&self, pointer: *mut u8, layout: ::std::alloc::Layout, size: usize) -> *mut u8 {
                $crate::rt::__count_allocator_call();
                unsafe { ::std::alloc::GlobalAlloc::realloc(&::std::alloc::System, pointer, layout, size) }
            }
        }

        #[global_allocator]
        static __ARCHITECT_COUNTING_ALLOCATOR: __ArchitectCountingAllocator = __ArchitectCountingAllocator;
    };
}

#[doc(inline)]
pub use crate::__count_allocations as count_allocations;
