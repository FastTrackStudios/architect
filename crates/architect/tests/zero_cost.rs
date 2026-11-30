//! Zero-cost, measured: count heap allocations around each kind of call.
//!
//! - generic (static) dispatch, async and sync: **0** allocations;
//! - through the handle (`dyn`), sync: **0**;
//! - through the handle (`dyn`), async: **1** (the boxed future), and only
//!   because the caller chose `dyn`.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    future::Future,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};

struct Counting;
// Counted per thread: tests run side by side, and one test's allocations
// mustn't show up in another's count.
thread_local! { static ALLOCATIONS: Cell<usize> = const { Cell::new(0) }; }

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Polls without allocating (a no-op waker, the future pinned on the stack).
fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn allocations_during<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let before = ALLOCATIONS.with(Cell::get);
    let out = f();
    (out, ALLOCATIONS.with(Cell::get) - before)
}

/// A gain stage: the kind of service a DAW calls on its hot path.
#[architect::service]
pub trait Gain {
    fn apply(&self, sample: f32) -> f32;
    async fn ramp_to(&self, target: f32) -> f32;
}

pub struct Fixed(f32);

impl Gain for Fixed {
    fn apply(&self, sample: f32) -> f32 {
        sample * self.0
    }
    async fn ramp_to(&self, target: f32) -> f32 {
        target * self.0
    }
}

fn process<G: Gain>(gain: &G, block: &mut [f32]) {
    for sample in block {
        *sample = gain.apply(*sample);
    }
}

#[test]
fn generic_calls_allocate_nothing() {
    let gain = Fixed(0.5);
    let mut block = [1.0_f32; 64];
    let ((), n) = allocations_during(|| process(&gain, &mut block));
    assert_eq!(n, 0, "sync, static dispatch");
    assert_eq!(block[0], 0.5);

    let (v, n) = allocations_during(|| block_on(gain.ramp_to(2.0)));
    assert_eq!((v, n), (1.0, 0), "async, static dispatch");
}

#[test]
fn dyn_sync_calls_allocate_nothing() {
    let gain: GainRef = Arc::new(Fixed(0.5));
    let mut block = [1.0_f32; 64];
    let ((), n) = allocations_during(|| process(&gain, &mut block));
    assert_eq!(n, 0, "sync, through the handle: a vtable call");
}

#[test]
fn dyn_async_calls_box_once() {
    let gain: GainRef = Arc::new(Fixed(0.5));
    let (v, n) = allocations_during(|| block_on(gain.ramp_to(2.0)));
    assert_eq!((v, n), (1.0, 1), "async, through the handle: one boxed future");
}
