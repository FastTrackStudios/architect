//! `#[architect::service(fake)]`: a fake that records calls and answers
//! with what the test says.

use std::sync::Arc;

use architect::Stream;
use futures_util::StreamExt;

#[derive(Debug, Clone, PartialEq)]
pub enum LibraryError {
    NotFound(u64),
}

#[architect::service(fake)]
pub trait Library {
    /// The title of a song.
    async fn title(&self, id: u64) -> Result<String, LibraryError>;
    async fn find(&self, title: &str) -> Option<u64>;
    async fn rename(&self, id: u64, title: String);
    fn count(&self) -> usize;
    /// Ids of songs changed since a version.
    fn changes(&self, since: u64) -> impl Stream<Item = u64> + Send;
    /// Returns something borrowed, which a fake can't answer.
    #[fake(skip)]
    fn name(&self) -> &str;
}

/// The code under test: it only knows the trait.
async fn retitle(library: &impl Library, from: &str, to: &str) -> Result<u64, LibraryError> {
    let id = library.find(from).await.ok_or(LibraryError::NotFound(0))?;
    library.rename(id, to.to_string()).await;
    Ok(id)
}

#[tokio::test]
async fn it_answers_what_the_test_says_and_records_every_call() {
    let library = FakeLibrary::new();
    library.on_find(|title| (title == "Silent Night").then_some(7));

    assert_eq!(retitle(&library, "Silent Night", "Stille Nacht").await, Ok(7));
    assert_eq!(
        library.calls(),
        [LibraryCall::Find { title: "Silent Night".into() }, LibraryCall::Rename { id: 7, title: "Stille Nacht".into() }],
        "`rename` returns nothing, so it needed no answer"
    );

    assert_eq!(retitle(&library, "Unknown", "x").await, Err(LibraryError::NotFound(0)));
    assert_eq!(library.calls().len(), 3);
}

#[tokio::test]
async fn an_answer_can_keep_state_and_can_fail() {
    let library = FakeLibrary::new();
    let mut asked = 0;
    library
        .on_title(move |id| {
            asked += 1;
            if asked == 1 { Err(LibraryError::NotFound(id)) } else { Ok(format!("song {id}")) }
        })
        .on_count(|| 2);

    assert_eq!(library.title(4).await, Err(LibraryError::NotFound(4)));
    assert_eq!(library.title(4).await, Ok("song 4".into()));
    assert_eq!(library.count(), 2);
    assert_eq!(library.calls(), [LibraryCall::Title { id: 4 }, LibraryCall::Title { id: 4 }, LibraryCall::Count]);
}

#[tokio::test]
async fn it_works_through_the_handle_and_across_tasks() {
    let fake = Arc::new(FakeLibrary::new());
    fake.on_count(|| 3).on_changes(|since| vec![since + 1, since + 2]);

    let handle: LibraryRef = fake.clone();
    let (count, changed) = tokio::spawn(async move { (handle.count(), handle.changes(10).collect::<Vec<_>>().await) }).await.unwrap();
    assert_eq!((count, changed), (3, vec![11, 12]));
    assert_eq!(fake.calls(), [LibraryCall::Count, LibraryCall::Changes { since: 10 }]);
}

#[tokio::test]
#[should_panic(expected = "FakeLibrary::title was called, but the test never said what it returns. Call `fake.on_title(|..| ...)` first")]
async fn a_call_with_no_answer_says_which_one() {
    let _ = FakeLibrary::new().title(1).await;
}

#[test]
#[should_panic(expected = "FakeLibrary::name was called, but it's marked #[fake(skip)]")]
fn a_skipped_method_panics_if_called() {
    let _ = FakeLibrary::new().name();
}

// A subscription someone can keep answers with the items to replay.
#[architect::service(fake)]
pub trait Tempo {
    /// The tempo now, then each change.
    fn tempos(&self) -> architect::Subscription<u32>;
}

#[tokio::test]
async fn a_kept_subscription_replays_what_the_test_says() {
    let fake = FakeTempo::new();
    fake.on_tempos(|| vec![120, 90]);
    let handle: TempoRef = Arc::new(fake);
    // Owned: it can leave the scope the handle is in.
    let tempos = { handle.tempos() };
    drop(handle);
    assert_eq!(tempos.collect::<Vec<_>>().await, [120, 90]);
}
