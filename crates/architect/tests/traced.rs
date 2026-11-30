//! `Traced<T>`: a span round every service call, added once by whoever
//! wires the app. No implementation writes `#[tracing::instrument]`.

use std::{
    fmt::Debug,
    future::Future,
    pin::pin,
    sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}},
    task::{Context, Poll, Waker},
};

use architect::{Stream, Traced};
use std::{alloc::{GlobalAlloc, Layout, System}, cell::Cell};

thread_local! { static ALLOCATIONS: Cell<usize> = const { Cell::new(0) }; }

struct Counting;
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
use tracing::{Event, Metadata, Subscriber, field::{Field, Visit}, span};

fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

/// Has `Display`: its text is recorded.
#[derive(Debug, PartialEq)]
pub struct NotFound(u64);
impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no song {}", self.0)
    }
}

/// Has no `Display`: the failure is still recorded, without text.
#[derive(Debug, PartialEq)]
pub struct Opaque;

#[architect::service]
pub trait Library {
    async fn title(&self, id: u64) -> Result<String, NotFound>;
    fn count(&self) -> usize;
    /// Named for what it is to a person, with the arguments worth seeing.
    #[traced(name = "rename", record(id, title))]
    fn rename(&self, id: u64, title: &str, _quietly: bool) -> Result<(), NotFound>;
    /// Called every frame: no span.
    #[traced(skip)]
    fn version(&self) -> u64;
    fn check(&self) -> Result<(), Opaque>;
    fn changes(&self) -> impl Stream<Item = u64> + Send;
}

struct OneSong;
impl Library for OneSong {
    async fn title(&self, id: u64) -> Result<String, NotFound> {
        if id == 1 { Ok("Silent Night".into()) } else { Err(NotFound(id)) }
    }
    fn count(&self) -> usize {
        1
    }
    fn rename(&self, id: u64, _title: &str, _quietly: bool) -> Result<(), NotFound> {
        if id == 1 { Ok(()) } else { Err(NotFound(id)) }
    }
    fn version(&self) -> u64 {
        3
    }
    fn check(&self) -> Result<(), Opaque> {
        Err(Opaque)
    }
    fn changes(&self) -> impl Stream<Item = u64> + Send {
        futures_util::stream::iter([1])
    }
}

/// Keeps every span's name and every event, with the span it happened in.
#[derive(Default)]
struct Seen {
    lines: Mutex<Vec<String>>,
    names: Mutex<Vec<String>>,
    current: Mutex<Vec<u64>>,
    ids: AtomicU64,
}

impl Subscriber for Seen {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, attributes: &span::Attributes<'_>) -> span::Id {
        let name = attributes.metadata().name().to_string();
        struct Fields(Vec<String>);
        impl Visit for Fields {
            fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
                self.0.push(format!(" {}={:?}", field.name(), value));
            }
        }
        let mut fields = Fields(Vec::new());
        attributes.record(&mut fields);
        self.lines.lock().unwrap().push(format!("span {name}{}", fields.0.concat()));
        self.names.lock().unwrap().push(name);
        span::Id::from_u64(self.ids.fetch_add(1, Ordering::Relaxed) + 1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, event: &Event<'_>) {
        struct Fields(Vec<String>);
        impl Visit for Fields {
            fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
                self.0.push(format!("{}={:?}", field.name(), value));
            }
        }
        let mut fields = Fields(Vec::new());
        event.record(&mut fields);
        let inside = self.current.lock().unwrap().last().map(|id| self.names.lock().unwrap()[*id as usize - 1].clone()).unwrap_or_default();
        self.lines.lock().unwrap().push(format!("event in {inside}: {}", fields.0.join(" ")));
    }
    fn enter(&self, id: &span::Id) {
        self.current.lock().unwrap().push(id.into_u64());
    }
    fn exit(&self, _: &span::Id) {
        self.current.lock().unwrap().pop();
    }
}

fn seen(work: impl FnOnce()) -> Vec<String> {
    let seen = Arc::new(Seen::default());
    tracing::subscriber::with_default(seen.clone(), work);
    let seen = seen.lines.lock().unwrap();
    seen.clone()
}

#[test]
fn every_call_gets_a_span_named_for_the_method() {
    let library = Traced(OneSong);
    let lines = seen(|| {
        assert_eq!(library.count(), 1);
        assert_eq!(block_on(library.title(1)), Ok("Silent Night".into()));
        drop(library.changes());
    });
    assert_eq!(lines, ["span Library::count", "span Library::title", "span Library::changes"]);
}

#[test]
fn an_error_is_recorded_inside_the_span() {
    let library = Traced(OneSong);
    let lines = seen(|| {
        assert_eq!(block_on(library.title(9)), Err(NotFound(9)));
        assert_eq!(library.check(), Err(Opaque));
    });
    assert_eq!(
        lines,
        [
            "span Library::title",
            "event in Library::title: message=failed error=no song 9",
            "span Library::check",
            "event in Library::check: message=failed",
        ]
    );
}

#[test]
fn it_is_wrapped_once_where_the_app_is_built() {
    let handle: LibraryRef = Arc::new(Traced(OneSong));
    let lines = seen(|| {
        let handle = handle.clone();
        assert_eq!(std::thread::scope(|scope| scope.spawn(|| handle.count()).join().unwrap()), 1);
        assert_eq!(handle.count(), 1);
    });
    // The other thread has no subscriber set, so only this thread's call shows.
    assert_eq!(lines, ["span Library::count"]);
}

#[test]
fn with_nobody_listening_a_traced_call_allocates_nothing() {
    let library = Traced(OneSong);
    let before = ALLOCATIONS.with(Cell::get);
    let mut songs = 0;
    for _ in 0..1_000 {
        songs += library.count();
        songs += usize::from(block_on(library.title(9)).is_err());
    }
    assert_eq!(ALLOCATIONS.with(Cell::get) - before, 0, "the wrapper is static dispatch: no box, no span when nothing subscribes");
    assert_eq!(songs, 2_000);
}

#[test]
fn a_method_can_name_its_span_record_arguments_or_have_none() {
    let library = Traced(OneSong);
    let lines = seen(|| {
        assert_eq!(library.rename(1, "Stille Nacht", true), Ok(()));
        assert_eq!(library.rename(9, "x", false), Err(NotFound(9)));
        assert_eq!(library.version(), 3);
    });
    assert_eq!(
        lines,
        ["span rename id=1 title=\"Stille Nacht\"", "span rename id=9 title=\"x\"", "event in rename: message=failed error=no song 9"],
        "`version` is marked skip: it has no span"
    );
}
