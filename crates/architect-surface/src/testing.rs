//! A small surface for testing what's built on surfaces (feature `testing`):
//! a list of notes with undo, written by hand so its behaviour is plain.
//!
//! - `notes.add {text}` → the new note's id (changes)
//! - `notes.remove {id}` → nothing (destroys; `no_such_note` when it isn't there)
//! - `notes.list {}` → every note `[{id, text}]` (reads)
//! - `notes.count {}` → how many (reads)
//! - `history.undo {}` → nothing (changes; `nothing_to_undo`)
//! - `notes.added` → a subscription: each id added from now on
//!
//! Every change is one undo step, unless a group is open: then the group is
//! one step, and a group ended with `keep: false` is taken back.

use std::sync::{Mutex, PoisonError, mpsc};

use serde_json::json;

use crate::{Class, Effect, Fault, Next, Op, Retry, Subscription, Surface, Value};

#[derive(Default)]
struct State {
    notes: Vec<(u64, String)>,
    next: u64,
    /// Each undo step: the notes before it.
    steps: Vec<Vec<(u64, String)>>,
    /// The open group: its label and the notes before it.
    group: Option<(String, Vec<(u64, String)>)>,
    listeners: Vec<mpsc::Sender<u64>>,
}

/// The notes surface. See the module's docs.
pub struct Notes {
    ops: Vec<Op>,
    state: Mutex<State>,
}

impl Default for Notes {
    fn default() -> Notes {
        Notes::new()
    }
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
}

impl Notes {
    pub fn new() -> Notes {
        let ops = vec![
            Op::new("notes.add", Effect::Changes, "Add a note.\nAnswers its id.", object(json!({ "text": { "type": "string" } }), &["text"])),
            Op::new("notes.remove", Effect::Destroys, "Remove a note by its id.", object(json!({ "id": { "type": "integer", "minimum": 0 } }), &["id"])),
            Op::new("notes.list", Effect::Reads, "Every note, in order.", object(json!({}), &[])),
            Op::new("notes.count", Effect::Reads, "How many notes there are.", object(json!({}), &[])),
            Op::new("history.undo", Effect::Changes, "Take back the last step.", object(json!({}), &[])),
        ];
        Notes { ops, state: Mutex::new(State::default()) }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The notes' texts now, in order.
    pub fn texts(&self) -> Vec<String> {
        self.state().notes.iter().map(|(_, text)| text.clone()).collect()
    }

    /// How many undo steps there are.
    pub fn steps(&self) -> usize {
        self.state().steps.len()
    }

    fn change(state: &mut State) {
        if state.group.is_none() {
            let before = state.notes.clone();
            state.steps.push(before);
        }
    }
}

fn refused(error: &str, message: String) -> Fault {
    Fault::new(Class::Refused, message)
        .with_detail(json!({ "error": error }))
        .with_see(["notes.list"])
        .with_retry(Retry::AfterReading)
}

impl Surface for Notes {
    fn ops(&self) -> &[Op] {
        &self.ops
    }

    fn call(&self, op: &str, args: Value) -> Result<Value, Fault> {
        let name = self.op(op)?.name.clone();
        let args = if args.is_null() { json!({}) } else { args };
        let Some(fields) = args.as_object() else {
            return Err(Fault::bad_arguments(&name, "arguments are an object"));
        };
        let allowed: &[&str] = match name.as_str() {
            "notes.add" => &["text"],
            "notes.remove" => &["id"],
            _ => &[],
        };
        if let Some(unknown) = fields.keys().find(|key| !allowed.contains(&key.as_str())) {
            return Err(Fault::bad_arguments(&name, format!("unknown field `{unknown}`")));
        }
        let mut state = self.state();
        match name.as_str() {
            "notes.add" => {
                let text = args["text"].as_str().ok_or_else(|| Fault::bad_arguments(&name, "`text` is a string"))?.to_owned();
                Notes::change(&mut state);
                let id = state.next;
                state.next += 1;
                state.notes.push((id, text));
                state.listeners.retain(|listener| listener.send(id).is_ok());
                Ok(json!(id))
            }
            "notes.remove" => {
                let id = args["id"].as_u64().ok_or_else(|| Fault::bad_arguments(&name, "`id` is a whole number"))?;
                let Some(at) = state.notes.iter().position(|(have, _)| *have == id) else {
                    return Err(refused("no_such_note", format!("there's no note {id}")));
                };
                Notes::change(&mut state);
                state.notes.remove(at);
                Ok(Value::Null)
            }
            "notes.list" => Ok(state.notes.iter().map(|(id, text)| json!({ "id": id, "text": text })).collect()),
            "notes.count" => Ok(json!(state.notes.len())),
            "history.undo" => {
                let before = state.steps.pop().ok_or_else(|| refused("nothing_to_undo", "there's nothing to undo".into()))?;
                state.notes = before;
                Ok(Value::Null)
            }
            other => unreachable!("{other} is in the op list"),
        }
    }

    fn begin_group(&self, label: &str) -> Result<(), Fault> {
        let mut state = self.state();
        if let Some((open, _)) = &state.group {
            return Err(Fault::new(Class::Conflict, format!("the step {open} is open")));
        }
        let before = state.notes.clone();
        state.group = Some((label.to_owned(), before));
        Ok(())
    }

    fn end_group(&self, label: &str, keep: bool) -> Result<(), Fault> {
        let mut state = self.state();
        match state.group.take() {
            Some((open, before)) if open == label => {
                if keep {
                    if before != state.notes {
                        state.steps.push(before);
                    }
                } else {
                    state.notes = before;
                }
                Ok(())
            }
            other => {
                state.group = other;
                Err(Fault::new(Class::Conflict, format!("no step {label} is open")))
            }
        }
    }

    fn subscribe(&self, op: &str, _args: Value) -> Result<Subscription, Fault> {
        if op != "notes.added" && op != "added" {
            return Err(Fault::new(Class::NotServed, format!("{op} isn't a subscription here")));
        }
        let (send, receive) = mpsc::channel();
        self.state().listeners.push(send);
        Ok(Subscription::new(move |within| match receive.recv_timeout(within) {
            Ok(id) => Next::Event(json!(id)),
            Err(mpsc::RecvTimeoutError::Timeout) => Next::Quiet,
            Err(mpsc::RecvTimeoutError::Disconnected) => Next::Ended,
        }))
    }
}
