//! `#[service(surface)]`: a service, with no code of its own for it, is
//! served over MCP and called from a Luau script.

use std::sync::{Arc, Mutex};

use architect::surface::{Class, Effect, Next, Surface};
use serde_json::json;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Song {
    pub id: u64,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error, serde::Serialize)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum LibraryError {
    #[error("there's no song {id}")]
    NoSuchSong { id: u64 },
}

#[architect::service(surface)]
pub trait Library {
    /// Every song, in order.
    #[read]
    fn songs(&self) -> Vec<Song>;
    /// Add a song; answers its id.
    async fn add(&self, title: &str) -> u64;
    /// Retitle a song.
    fn retitle(&self, id: u64, title: String) -> Result<(), LibraryError>;
    /// Remove a song.
    #[destroys]
    fn remove(&self, id: u64) -> Result<Song, LibraryError>;
    /// Each id added from now on.
    fn added(&self) -> impl architect::Stream<Item = u64> + Send;
    #[surface(skip)]
    fn secret(&self) -> u64;
}

#[derive(Default)]
struct Shelf {
    songs: Mutex<Vec<Song>>,
}

impl Library for Shelf {
    fn songs(&self) -> Vec<Song> {
        self.songs.lock().unwrap().clone()
    }
    async fn add(&self, title: &str) -> u64 {
        let mut songs = self.songs.lock().unwrap();
        let id = songs.len() as u64;
        songs.push(Song { id, title: title.to_owned() });
        id
    }
    fn retitle(&self, id: u64, title: String) -> Result<(), LibraryError> {
        let mut songs = self.songs.lock().unwrap();
        let song = songs.iter_mut().find(|song| song.id == id).ok_or(LibraryError::NoSuchSong { id })?;
        song.title = title;
        Ok(())
    }
    fn remove(&self, id: u64) -> Result<Song, LibraryError> {
        let mut songs = self.songs.lock().unwrap();
        let at = songs.iter().position(|song| song.id == id).ok_or(LibraryError::NoSuchSong { id })?;
        Ok(songs.remove(at))
    }
    fn added(&self) -> impl architect::Stream<Item = u64> + Send {
        futures_util::stream::iter([7, 8])
    }
    fn secret(&self) -> u64 {
        42
    }
}

#[test]
fn every_method_is_an_op_with_its_effect_and_schemas_and_a_skipped_one_is_not() {
    let surface = LibrarySurface::new(Shelf::default());
    let names: Vec<(&str, Effect)> = surface.ops().iter().map(|op| (op.name.as_str(), op.effect)).collect();
    assert_eq!(
        names,
        [
            ("library.songs", Effect::Reads),
            ("library.add", Effect::Changes),
            ("library.retitle", Effect::Changes),
            ("library.remove", Effect::Destroys),
            ("library.added", Effect::Reads),
        ]
    );
    let add = surface.op("add").unwrap();
    assert_eq!(add.summary, "Add a song; answers its id.");
    assert_eq!(add.input["properties"]["title"]["type"], "string");
    assert_eq!(add.input["required"], json!(["title"]));
    assert!(surface.op("library.songs").unwrap().output.is_some());
}

#[test]
fn a_call_answers_a_refusal_is_typed_and_an_unknown_argument_is_refused() {
    let surface = LibrarySurface::new(Shelf::default());
    assert_eq!(surface.call("library.add", json!({ "title": "Silent Night" })).unwrap(), json!(0));
    assert_eq!(surface.call("songs", json!(null)).unwrap(), json!([{ "id": 0, "title": "Silent Night" }]));
    let fault = surface.call("retitle", json!({ "id": 9, "title": "x" })).unwrap_err();
    assert_eq!((fault.class, fault.detail.clone()), (Class::Refused, json!({ "error": "no_such_song", "id": 9 })));
    let fault = surface.call("add", json!({ "title": "x", "key": "D" })).unwrap_err();
    assert_eq!(fault.class, Class::BadCall);
    assert_eq!(surface.call("library.added", json!({})).unwrap_err().class, Class::NotServed);
    let mut added = surface.subscribe("added", json!({})).unwrap();
    assert_eq!(added.next_within(std::time::Duration::from_millis(10)), Next::Event(json!(7)));
}

#[test]
fn the_service_is_served_over_mcp_and_scripted_in_luau_with_no_code_of_its_own() {
    let surface: Arc<dyn Surface> = Arc::new(LibrarySurface::new(Shelf::default()));
    let server = architect_mcp::Server::new("Shelf", "0.1", surface.clone());
    let mut session = architect_mcp::Session::default();
    let reply = server.handle(&mut session, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "library_add", "arguments": { "title": "Amazing Grace" } } }));
    assert_eq!(reply[0]["result"]["structuredContent"], json!({ "result": 0 }));
    let runtime = architect_luau::Runtime::new("shelf", surface.clone());
    let report = runtime
        .run("retitle.luau", "library.retitle{ id = 0, title = string.upper(library.songs()[1].title) }\nreturn library.songs()[1].title", json!({}), &architect_luau::Cancel::new())
        .unwrap();
    assert_eq!(report.value, json!("AMAZING GRACE"));
}
