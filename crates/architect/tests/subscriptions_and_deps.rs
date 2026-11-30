//! Subscriptions (methods that return a stream), and `#[derive(Deps)]`.

use std::sync::Arc;

use architect::{Deps, Has, Stream};
use futures_util::StreamExt;

#[architect::service]
pub trait Ticker {
    /// Every tick from `from` up to now.
    fn ticks(&self, from: u32) -> impl Stream<Item = u32> + Send;
    async fn latest(&self) -> u32;
}

pub struct Counter(u32);

impl Ticker for Counter {
    fn ticks(&self, from: u32) -> impl Stream<Item = u32> + Send {
        futures_util::stream::iter(from..self.0)
    }
    async fn latest(&self) -> u32 {
        self.0
    }
}

/// Generic code: a concrete ticker (no boxing) or a handle, alike.
async fn total(ticker: &impl Ticker) -> u32 {
    ticker.ticks(0).fold(0, |sum, tick| async move { sum + tick }).await
}

#[tokio::test]
async fn a_subscription_works_natively_and_through_the_handle() {
    let counter = Counter(5);
    assert_eq!(counter.ticks(2).collect::<Vec<_>>().await, [2, 3, 4]);
    assert_eq!(total(&counter).await, 10);

    let handle: TickerRef = Arc::new(counter);
    assert_eq!(handle.ticks(3).collect::<Vec<_>>().await, [3, 4]);
    assert_eq!(total(&handle).await, 10);
    assert_eq!(total(&Box::new(Counter(3))).await, 3);
}

#[tokio::test]
async fn a_subscription_through_the_handle_can_be_held_by_a_task() {
    let handle: TickerRef = Arc::new(Counter(4));
    let seen = tokio::spawn(async move { handle.ticks(0).collect::<Vec<_>>().await }).await.unwrap();
    assert_eq!(seen, [0, 1, 2, 3]);
}

// A single-threaded service: nothing has to be `Send`.
#[architect::service(local)]
pub trait Notes {
    fn changes(&self) -> impl Stream<Item = std::rc::Rc<str>>;
}

struct OneNote;
impl Notes for OneNote {
    fn changes(&self) -> impl Stream<Item = std::rc::Rc<str>> {
        futures_util::stream::iter([std::rc::Rc::from("edited")])
    }
}

#[tokio::test]
async fn a_local_subscription_needs_no_send() {
    let handle: NotesRef = Arc::new(OneNote);
    assert_eq!(handle.changes().collect::<Vec<_>>().await, [std::rc::Rc::from("edited")]);
}

// ── Deps ──

#[architect::service]
pub trait Greeter {
    fn greet(&self, name: &str) -> String;
}

struct Polite;
impl Greeter for Polite {
    fn greet(&self, name: &str) -> String {
        format!("Good evening, {name}")
    }
}

/// What the feature needs. Fields are handles, so this crate never
/// rebuilds when an implementation changes.
#[derive(Deps)]
pub struct WelcomeDeps {
    ticker: TickerRef,
    greeter: GreeterRef,
}

/// Asks for only what it uses.
fn welcome(deps: &impl Has<GreeterRef>, name: &str) -> String {
    architect::dep::<GreeterRef>(deps).greet(name)
}

async fn welcome_with_count(deps: &(impl Has<GreeterRef> + Has<TickerRef>), name: &str) -> String {
    let latest = architect::dep::<TickerRef>(deps).latest().await;
    format!("{} ({latest})", welcome(deps, name))
}

#[tokio::test]
async fn deps_are_built_from_the_implementations_and_asked_for_by_type() {
    let deps = WelcomeDeps::new(Counter(7), Polite);
    assert_eq!(welcome(&deps, "Cody"), "Good evening, Cody");
    assert_eq!(welcome_with_count(&deps, "Cody").await, "Good evening, Cody (7)");
    // The fields are there too, for code that holds the whole struct.
    assert_eq!(deps.ticker.latest().await, 7);
    assert_eq!(deps.greeter.greet("Sam"), "Good evening, Sam");
}
