//! Process views without a UI: a pane of the app's window drawn by
//! another program.
//!
//! A process view runs in a program of its own: its own wgpu device, its
//! own crash domain, built and released on its own. The program renders
//! each frame into memory the app's GPU device reads directly (a dma-buf
//! texture on Linux, [`wire::Transport::Dmabuf`]; an `IOSurface` on
//! macOS, [`wire::Transport::IoSurface`]), or, where the app's device
//! can't import one, into shared memory the app uploads
//! ([`wire::Transport::Shm`]). The app forwards the pane's input and
//! size, and draws the program's newest frame in the pane's place.
//!
//! This is architect `main`'s `features/process-view` (7e36656) on the
//! lean line, without its UI: the app draws the frame itself, with the
//! texture `host::Importer` hands it.
//!
//! - [`wire`]: the messages, and `sock`: the socket pair they travel on,
//!   with the frames' descriptors beside them.
//! - [`view`]: the input events and theme tokens the wire carries.
//! - `shm`: the shared memory a frame is read back into where the GPU
//!   can't share it, the same on every platform.
//! - `surface` (macOS): `IOSurface`s, the frames the GPU shares there, and
//!   the Mach port they travel on beside the socket.
//! - `gpu` (with `host` or `guest-frames`): sharing a texture between two
//!   processes' wgpu devices.
//! - `host` (feature): the app's side: `host::Session`, one running
//!   program, the sessions by key, and `host::Importer`, the newest
//!   frame as a texture of whichever device paints.
//! - `guest` (feature `guest-frames`): the program's side for any
//!   renderer: `guest::Ring`, the frames it exports, and the hello.
//!
//! Linux (a dma-buf texture, else shared memory) and macOS (an
//! `IOSurface`-backed texture, else shared memory).

pub mod view;
pub mod wire;

pub use view::{Button, ThemeTokens, ViewInput};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod sock;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod shm;

#[cfg(target_os = "macos")]
pub mod surface;

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(feature = "guest-frames", feature = "host")
))]
pub mod gpu;

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "guest-frames"
))]
pub mod guest;

#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "host"))]
pub mod host;
