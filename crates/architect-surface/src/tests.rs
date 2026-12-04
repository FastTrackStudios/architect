use serde_json::json;

use crate::{Class, Effect, Fault, Joined, Next, Surface, grouped, near, resolve, search, testing::Notes};

#[test]
fn a_short_name_one_module_has_resolves_and_a_wrong_one_says_what_is_near() {
    let notes = Notes::new();
    assert_eq!(resolve(notes.ops(), "add").unwrap().name, "notes.add");
    assert_eq!(resolve(notes.ops(), "notes.count").unwrap().name, "notes.count");
    let fault = resolve(notes.ops(), "notes.ad").unwrap_err();
    assert_eq!(fault.class, Class::NotFound);
    let fault = resolve(notes.ops(), "notes.add_note").unwrap_err();
    assert_eq!(fault.see, ["notes.add"]);
    assert_eq!(near("remove", notes.ops()), ["notes.remove"]);
}

#[test]
fn a_call_answers_and_a_refusal_is_typed_with_what_to_read() {
    let notes = Notes::new();
    assert_eq!(notes.call("add", json!({ "text": "a" })).unwrap(), json!(0));
    assert_eq!(notes.call("count", json!(null)).unwrap(), json!(1));
    let fault = notes.call("remove", json!({ "id": 9 })).unwrap_err();
    assert_eq!((fault.class, fault.detail["error"].clone()), (Class::Refused, json!("no_such_note")));
    assert_eq!(fault.see, ["notes.list"]);
    let fault = notes.call("add", json!({ "text": "a", "colour": 1 })).unwrap_err();
    assert_eq!(fault.class, Class::BadCall);
    assert!(fault.message.contains("colour"), "{fault}");
}

#[test]
fn a_group_is_one_undo_step_and_a_failed_one_is_taken_back_whole() {
    let notes = Notes::new();
    let kept: Result<(), Fault> = grouped(&notes, "two", || {
        notes.call("add", json!({ "text": "a" }))?;
        notes.call("add", json!({ "text": "b" }))?;
        Ok(())
    });
    kept.unwrap();
    assert_eq!((notes.texts(), notes.steps()), (vec!["a".to_owned(), "b".to_owned()], 1));
    let failed: Result<(), Fault> = grouped(&notes, "bad", || {
        notes.call("add", json!({ "text": "c" }))?;
        notes.call("remove", json!({ "id": 99 }))?;
        Ok(())
    });
    assert_eq!(failed.unwrap_err().class, Class::Refused);
    assert_eq!((notes.texts().len(), notes.steps()), (2, 1));
    notes.call("undo", json!({})).unwrap();
    assert!(notes.texts().is_empty());
}

#[test]
fn a_subscription_gives_each_event_then_is_quiet() {
    let notes = Notes::new();
    let mut added = notes.subscribe("notes.added", json!({})).unwrap();
    notes.call("add", json!({ "text": "a" })).unwrap();
    assert_eq!(added.next_within(std::time::Duration::from_millis(10)), Next::Event(json!(0)));
    assert_eq!(added.next_within(std::time::Duration::ZERO), Next::Quiet);
}

#[test]
fn search_finds_by_words_module_and_effect() {
    let notes = Notes::new();
    let names = |ops: Vec<&crate::Op>| ops.into_iter().map(|op| op.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(search(notes.ops(), Some("BY its id"), None, None)), ["notes.remove"]);
    assert_eq!(names(search(notes.ops(), None, Some("history"), None)), ["history.undo"]);
    assert_eq!(names(search(notes.ops(), None, None, Some(Effect::Destroys))), ["notes.remove"]);
}

#[test]
fn joined_surfaces_route_each_call_and_group_together() {
    let (a, b) = (std::sync::Arc::new(Notes::new()), std::sync::Arc::new(Renamed(Notes::new())));
    let joined = Joined::new(vec![a.clone(), b.clone()]);
    assert_eq!(joined.ops().len(), 6);
    joined.call("more.count", json!({})).unwrap();
    joined.call("notes.add", json!({ "text": "x" })).unwrap();
    assert_eq!(a.texts(), ["x"]);
}

/// A surface with one op of another name, to join beside `Notes`.
struct Renamed(Notes);
impl Surface for Renamed {
    fn ops(&self) -> &[crate::Op] {
        static OPS: std::sync::OnceLock<Vec<crate::Op>> = std::sync::OnceLock::new();
        OPS.get_or_init(|| vec![crate::Op::new("more.count", Effect::Reads, "How many.", json!({ "type": "object" }))])
    }
    fn call(&self, _op: &str, _args: serde_json::Value) -> Result<serde_json::Value, Fault> {
        self.0.call("notes.count", json!({}))
    }
}
