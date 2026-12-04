//! Services as native traits, zero-cost by default.
//!
//! Put [`#[service]`](macro@service) on a trait whose methods take `&self`,
//! sync or `async fn`:
//!
//! ```
//! #[architect::service]
//! pub trait Library {
//!     async fn title(&self, id: u64) -> Option<String>;
//!     fn len(&self) -> usize;
//! }
//! ```
//!
//! and you get:
//!
//! - **`Library`**, the native trait. Each `async fn` becomes
//!   `fn title(&self, id: u64) -> impl Future<Output = Option<String>> + Send`.
//!   Generic code (`impl Library`, `T: Library`) is statically dispatched and
//!   allocates nothing. Implementations write plain `async fn`; they need no
//!   macro.
//! - **`DynLibrary`**, a `dyn`-compatible twin, implemented for every
//!   `Library`. Its async methods return a [`BoxFuture`] (one allocation per
//!   call); its sync methods are plain vtable calls (no allocation).
//! - **`LibraryRef`** = `Arc<dyn DynLibrary>`, the handle to hold where you
//!   want compile isolation: a crate holding it never recompiles when the
//!   implementation changes.
//! - **`Library` for `Arc<T>`, `Box<T>`, `&T` and `dyn DynLibrary`**, so the
//!   handle is itself a `Library`. One generic function takes a concrete
//!   implementation (zero-cost) or a `LibraryRef` (boxed) alike.
//!
//! `#[service(local)]` drops the `Send` and `Sync` bounds, for single-threaded
//! code and wasm.
//!
//! ## Subscriptions
//!
//! A method may return a stream. Through the handle it's boxed, as an
//! `async fn`'s future is:
//!
//! ```
//! use architect::Stream;
//!
//! #[architect::service]
//! pub trait Transport {
//!     /// Every tempo from now on.
//!     fn tempos(&self, at_least: u32) -> impl Stream<Item = u32> + Send;
//! }
//! # struct Fixed;
//! # impl Transport for Fixed {
//! #     fn tempos(&self, at_least: u32) -> impl Stream<Item = u32> + Send { futures_util::stream::iter([at_least, 120]) }
//! # }
//! # let _handle: TransportRef = std::sync::Arc::new(Fixed);
//! ```
//!
//! A subscription's arguments are owned, because the stream outlives the call.
//!
//! ## What a feature needs: `#[derive(Deps)]`
//!
//! A struct of handles. `new` takes the implementations themselves, and a
//! function can ask for only the handle it uses:
//!
//! ```
//! use architect::{Deps, Has};
//!
//! #[architect::service]
//! pub trait Clock { fn now(&self) -> u64; }
//! #[architect::service]
//! pub trait Names { fn name(&self, id: u64) -> String; }
//!
//! #[derive(Deps)]
//! pub struct GreetingDeps {
//!     clock: ClockRef,
//!     names: NamesRef,
//! }
//!
//! fn stamp(deps: &impl Has<ClockRef>) -> u64 {
//!     architect::dep::<ClockRef>(deps).now()
//! }
//!
//! # struct Noon; impl Clock for Noon { fn now(&self) -> u64 { 12 } }
//! # struct Guests; impl Names for Guests { fn name(&self, id: u64) -> String { format!("guest {id}") } }
//! // Where the app is built: the one place that names implementations.
//! let deps = GreetingDeps::new(Noon, Guests);
//! assert_eq!(stamp(&deps), 12);
//! ```
//!
//! ## A fake for tests: `#[service(fake)]`
//!
//! Also generates `FakeLibrary` and `LibraryCall`, in test builds and when
//! the declaring crate's `fake` feature is on (so declare
//! `fake = ["architect/fake"]` there, and other crates' tests turn it on):
//!
//! ```ignore
//! #[architect::service(fake)]
//! pub trait Library {
//!     async fn find(&self, title: &str) -> Option<u64>;
//!     async fn rename(&self, id: u64, title: String);
//! }
//!
//! let library = FakeLibrary::new();
//! library.on_find(|title| (title == "Silent Night").then_some(7));
//!
//! retitle(&library, "Silent Night", "Stille Nacht").await;
//! assert_eq!(library.calls(), [
//!     LibraryCall::Find { title: "Silent Night".into() },
//!     LibraryCall::Rename { id: 7, title: "Stille Nacht".into() },
//! ]);
//! ```
//!
//! - `calls()` is every call in order, with an owned copy of each argument
//!   (`&str` is kept as a `String`). Arguments need `Clone`, `Debug` and
//!   `PartialEq`.
//! - `on_<method>(|args| answer)` says what a method returns. A method with
//!   no answer panics and names itself. A method that returns nothing needs
//!   none. A subscription's answer is a `Vec` of items to replay.
//! - A method the fake can't stand in for (it returns a borrow, or takes
//!   something like `&[&str]`) is a compile error that says so. Mark it
//!   `#[fake(skip)]` and the fake panics if it's called.
//!
//! ## A span round every call: [`Traced`]
//!
//! With the `tracing` feature, wrap an implementation once where the app is
//! built, and every call has a span named `Trait::method`, with the error
//! recorded in it when a method returns `Err`. See [`Traced`].
//!
//! ## A surface for agents and scripts: `#[service(surface)]`
//!
//! With the `surface` feature, `#[service(surface)]` also makes
//! `LibrarySurface<T>`, an [`surface::Surface`]: one op per method
//! (`library.<method>`), its arguments one object, its `Result`'s error a
//! typed refusal, `#[read]` / `#[destroys]` its effect, `#[surface(skip)]`
//! left out. `architect-mcp` serves any surface to a model and
//! `architect-luau` to a script, so a service needs no code of its own for
//! either. Argument and answer types need serde and `schemars::JsonSchema`.
//!
//! ## Real-time pairs
//!
//! [`#[architect::processor]`](macro@processor) and the `rt` module (the
//! `rt` feature): a struct whose fields say how each thing crosses to a
//! real-time thread becomes a Controller/Processor pair.
//!
//! ## What a service can't be
//!
//! Anything that couldn't be called through `dyn`, or couldn't stay
//! zero-cost, is rejected with a message saying why:
//!
//! ```compile_fail
//! #[architect::service]
//! pub trait Store {
//!     // error: service methods can't be generic
//!     async fn get<T>(&self, key: T) -> Option<String>;
//! }
//! ```
//!
//! ```compile_fail
//! #[architect::service]
//! pub trait Store {
//!     // error: service methods take `&self`
//!     async fn clear(&mut self);
//! }
//! ```
//!
//! ```compile_fail
//! #[architect::service]
//! pub trait Store {
//!     // error: a service trait holds only methods
//!     type Key;
//! }
//! ```
//!
//! ```compile_fail
//! # pub trait Library: Send + Sync {}
//! #[architect::service]
//! pub trait Counter {
//!     async fn bump(&self) -> u32;
//! }
//! struct Cell(std::cell::Cell<u32>);
//! impl Counter for Cell {
//!     async fn bump(&self) -> u32 { 1 }
//! }
//! // error: a non-`local` service must be Send + Sync, futures included
//! let _handle: CounterRef = std::sync::Arc::new(Cell(std::cell::Cell::new(0)));
//! ```
//!
//! The crate is `no_std` (it needs `alloc` only for the `dyn` twin's boxes),
//! so contract crates can use it.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(any(feature = "rt", feature = "fake"))]
extern crate std;

use alloc::{boxed::Box, sync::Arc};
use core::{future::Future, pin::Pin};

pub use architect_macros::{Deps, processor, service};
/// The trait a subscription returns (`futures_core::Stream`).
pub use futures_core::Stream;

#[cfg(feature = "rt")]
pub mod rt;

/// What an app can be asked to do, as data (`architect-surface`): what
/// `#[service(surface)]` makes, and MCP and Luau are generated from.
#[cfg(feature = "surface")]
pub use architect_surface as surface;

/// What a `Dyn` twin's async method returns.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a `#[service(local)]` twin's async method returns.
pub type LocalBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// What a `Dyn` twin's subscription returns.
pub type BoxStream<'a, T> = Pin<Box<dyn Stream<Item = T> + Send + 'a>>;

/// What a `#[service(local)]` twin's subscription returns.
pub type LocalBoxStream<'a, T> = Pin<Box<dyn Stream<Item = T> + 'a>>;

/// A subscription someone can keep: a stream that owns what it needs, so it
/// can be handed to a task or returned from a request handler.
///
/// ```
/// use architect::Subscription;
///
/// #[architect::service]
/// pub trait Transport {
///     /// The tempo now, then again each time it changes.
///     fn tempos(&self) -> Subscription<u32>;
/// }
/// # struct Fixed;
/// # impl Transport for Fixed {
/// #     fn tempos(&self) -> Subscription<u32> { Box::pin(futures_util::stream::iter([120])) }
/// # }
/// ```
///
/// It's a boxed stream: one allocation when someone subscribes, which is
/// rare. A method that returns `impl Stream<Item = T> + Send` allocates
/// nothing, but that stream borrows the service, so it has to be consumed
/// where it was made. Use this one when the stream outlives the call.
pub type Subscription<T> = BoxStream<'static, T>;

/// A [`Subscription`] for a `#[service(local)]`: nothing has to be `Send`.
pub type LocalSubscription<T> = LocalBoxStream<'static, T>;

/// What a host needs to know about any processor, to list it.
///
/// `#[architect::processor]` implements this for the processor it
/// generates. A processor written by hand implements it in three lines, and
/// this trait is `no_std`, so a processor crate can stay `no_std` too.
pub trait Processor {
    /// A short name for meters and reports: "transport", "clip player".
    const NAME: &'static str;

    /// How many frames this processor delays its output by. A look-ahead
    /// limiter says its look-ahead. A host adds these up, and that total is
    /// what delay compensation shifts everything else by.
    fn latency_frames(&self) -> u32 {
        0
    }
}

/// A service with a span round every call.
///
/// With the `tracing` feature on, `#[service]` implements the trait for
/// `Traced<T>` whenever `T` implements it: each call opens a span named
/// `Trait::method`, and a method that returns `Err` records the error in
/// it. The assembly wraps an implementation once, and no implementation
/// writes `#[tracing::instrument]`:
///
/// ```ignore
/// let library: LibraryRef = Arc::new(Traced(MemoryLibrary::new()));
/// ```
///
/// It's a plain wrapper: static dispatch, no allocation, and nothing at all
/// for code that doesn't use it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Traced<T>(pub T);

/// "This holds a `T`": what [`#[derive(Deps)]`](derive@Deps) implements for
/// each field, so a function can ask for only what it uses.
///
/// ```ignore
/// fn count(deps: &impl Has<LibraryRef>) -> usize {
///     architect::dep::<LibraryRef>(deps).count()
/// }
/// ```
pub trait Has<T> {
    fn get(&self) -> &T;
}

/// The `T` that `deps` holds. The same as [`Has::get`], with the type
/// named up front: `dep::<LibraryRef>(deps)`.
pub fn dep<T>(deps: &impl Has<T>) -> &T {
    deps.get()
}

/// Turns an implementation into the handle for its service. `#[service]`
/// implements it for the `dyn` twin; you don't write it.
pub trait Wrap<T> {
    fn wrap(implementation: T) -> Arc<Self>;
}

/// A service handle that can be made from the implementation `T`. This is
/// what lets `Deps::new` take implementations by value.
#[diagnostic::on_unimplemented(
    message = "`{T}` isn't an implementation of the service behind `{Self}`",
    note = "a `Deps` field is a service handle (`LibraryRef`), and `new` takes something that implements that service and is `Send + Sync + 'static`"
)]
pub trait FromService<T> {
    fn from_service(implementation: T) -> Self;
}

impl<D: ?Sized + Wrap<T>, T> FromService<T> for Arc<D> {
    fn from_service(implementation: T) -> Self {
        D::wrap(implementation)
    }
}

#[doc(hidden)]
pub mod __private {
    #[cfg(feature = "surface")]
    pub use architect_surface as surface;
    pub use alloc::{boxed::Box, sync::Arc};
    pub use core::{future::Future, pin::Pin};
    pub use futures_core::Stream;
    #[cfg(feature = "rt")]
    pub use tokio::sync::watch;

    /// What generated fakes are made of.
    #[cfg(feature = "fake")]
    pub mod fake {
        pub use alloc::{borrow::ToOwned, boxed::Box, vec::Vec};
        use core::{pin::Pin, task::{Context, Poll}};
        pub use std::sync::Mutex;
        use std::sync::{MutexGuard, PoisonError};

        /// A panic in one answer mustn't hide what the test wanted to see.
        pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
            mutex.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// A stream that hands out a list and ends.
        pub struct Replay<T>(alloc::vec::IntoIter<T>);

        pub fn replay<T>(items: Vec<T>) -> Replay<T> {
            Replay(items.into_iter())
        }

        impl<T> Unpin for Replay<T> {}

        impl<T> futures_core::Stream for Replay<T> {
            type Item = T;
            fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<T>> {
                Poll::Ready(self.0.next())
            }
        }
    }

    /// What `Traced` impls are made of.
    #[cfg(feature = "tracing")]
    pub mod trace {
        pub use tracing;

        /// An error to record on the current span. Recorded with its
        /// `Display` text when it has one, and as a bare "failed"
        /// otherwise, so a service's error type needn't be `Display`.
        pub struct Failed<'a, E>(pub &'a E);

        pub trait WithText {
            fn record(&self);
        }
        impl<E: core::fmt::Display> WithText for &Failed<'_, E> {
            fn record(&self) {
                tracing::error!(error = %self.0, "failed");
            }
        }

        pub trait WithoutText {
            fn record(&self);
        }
        impl<E> WithoutText for Failed<'_, E> {
            fn record(&self) {
                tracing::error!("failed");
            }
        }
    }
}
