//! What `#[service]` generates, used the way services are used.

use std::{
    collections::HashMap,
    future::Future,
    pin::pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum LibraryError {
    NotFound(u64),
}

#[architect::service]
pub trait Library {
    async fn title(&self, id: u64) -> Result<String, LibraryError>;
    /// Borrowed arguments work too.
    async fn find(&self, title: &str) -> Option<u64>;
    async fn rename(&self, id: u64, title: String);
    fn count(&self) -> usize;
}

/// An implementation: plain `async fn`, no macro.
pub struct MemoryLibrary(Mutex<HashMap<u64, String>>);

impl MemoryLibrary {
    fn new() -> Self {
        Self(Mutex::new(HashMap::from([(1, "Silent Night".to_string())])))
    }
}

impl Library for MemoryLibrary {
    async fn title(&self, id: u64) -> Result<String, LibraryError> {
        self.0.lock().unwrap().get(&id).cloned().ok_or(LibraryError::NotFound(id))
    }
    async fn find(&self, title: &str) -> Option<u64> {
        self.0.lock().unwrap().iter().find(|(_, t)| *t == title).map(|(id, _)| *id)
    }
    async fn rename(&self, id: u64, title: String) {
        self.0.lock().unwrap().insert(id, title);
    }
    fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

/// Generic code: works with a concrete library (zero-cost) and a handle.
async fn shout(library: &impl Library, id: u64) -> Result<String, LibraryError> {
    Ok(library.title(id).await?.to_uppercase())
}

#[test]
fn static_dispatch_with_a_concrete_implementation() {
    let library = MemoryLibrary::new();
    assert_eq!(block_on(shout(&library, 1)), Ok("SILENT NIGHT".into()));
    assert_eq!(block_on(library.find("Silent Night")), Some(1));
    assert_eq!(library.count(), 1);
}

#[test]
fn a_handle_is_a_library_too() {
    let library: LibraryRef = Arc::new(MemoryLibrary::new());
    assert_eq!(block_on(shout(&library, 1)), Ok("SILENT NIGHT".into()));
    block_on(library.rename(1, "Silent Night (Live)".into()));
    assert_eq!(block_on(library.title(1)), Ok("Silent Night (Live)".into()));
    assert_eq!(block_on(library.title(2)), Err(LibraryError::NotFound(2)));
    assert_eq!(library.count(), 1);
}

/// A service that needs a library holds the handle in its Deps.
pub struct Deps {
    pub library: LibraryRef,
}

pub struct Report {
    deps: Deps,
}

impl Report {
    async fn line(&self, id: u64) -> String {
        match self.deps.library.title(id).await {
            Ok(title) => format!("{id}: {title}"),
            Err(LibraryError::NotFound(_)) => format!("{id}: missing"),
        }
    }
}

#[test]
fn services_hold_handles_in_deps() {
    let report = Report { deps: Deps { library: Arc::new(MemoryLibrary::new()) } };
    assert_eq!(block_on(report.line(1)), "1: Silent Night");
    assert_eq!(block_on(report.line(9)), "9: missing");
}

#[test]
fn handles_cross_threads() {
    let library: LibraryRef = Arc::new(MemoryLibrary::new());
    let title = std::thread::spawn(move || block_on(library.title(1))).join().unwrap();
    assert_eq!(title, Ok("Silent Night".into()));
}

#[test]
fn boxes_and_references_are_libraries() {
    let boxed: Box<dyn DynLibrary> = Box::new(MemoryLibrary::new());
    assert_eq!(block_on(shout(&boxed, 1)), Ok("SILENT NIGHT".into()));
    let concrete = MemoryLibrary::new();
    assert_eq!(block_on(shout(&&concrete, 1)), Ok("SILENT NIGHT".into()));
}

// ── local services: no Send or Sync required ──

#[architect::service(local)]
pub trait Counter {
    async fn bump(&self) -> u32;
}

pub struct CellCounter(std::cell::Cell<u32>);

impl Counter for CellCounter {
    async fn bump(&self) -> u32 {
        self.0.set(self.0.get() + 1);
        self.0.get()
    }
}

#[test]
fn local_services_accept_non_send_state() {
    let counter: std::rc::Rc<dyn DynCounter> = std::rc::Rc::new(CellCounter(std::cell::Cell::new(0)));
    assert_eq!(block_on(counter.bump()), 1);
    assert_eq!(block_on(counter.bump()), 2);
}
