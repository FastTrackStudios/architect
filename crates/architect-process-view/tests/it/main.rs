//! architect-process-view's tests: the wire's bytes, the socket and the
//! shared memory, the guest's ring over shared memory, sessions with a
//! real program (this test binary, run again as the view program), and,
//! by hand, frames on the GPU.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::as_conversions
)]
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod sock;
mod wire;

#[cfg(feature = "guest-frames")]
mod ring;

#[cfg(all(feature = "host", feature = "guest-frames"))]
mod gpu;
#[cfg(all(feature = "host", feature = "guest-frames"))]
mod session;

use std::time::{Duration, Instant};

/// Runs `check` until it gives a value, waking on `woken` (a channel
/// something sends to when the state changes) or every 100 ms, for at
/// most `within`; panics saying `what` if it never does.
pub fn until<T>(
    woken: &std::sync::mpsc::Receiver<()>,
    within: Duration,
    what: &str,
    mut check: impl FnMut() -> Option<T>,
) -> T {
    let deadline = Instant::now() + within;
    loop {
        if let Some(value) = check() {
            return value;
        }
        let left = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("not within {within:?}: {what}"));
        let _ = woken.recv_timeout(left.min(Duration::from_millis(100)));
    }
}
