//! What an app can be asked to do, as data.
//!
//! A [`Surface`] is a list of named operations ([`Op`]: a name like
//! `mixer.set_volume`, what it does, whether it reads, changes or destroys,
//! the JSON Schema of its arguments and of its answer) and one way to call
//! any of them ([`Surface::call`]), refused with a typed [`Fault`]. Every
//! front end that isn't a screen is generated from it and has no code per
//! operation: `architect-mcp` serves it to a model, and `architect-luau` gives it
//! to a script.
//!
//! Where a surface comes from:
//! - `#[architect::service(surface)]` on a service trait makes
//!   `<Trait>Surface<T>`. Each method is an op, its arguments an object, its
//!   `Result`'s error a fault, and `#[read]` / `#[destroys]` mark its effect.
//!   Any app built on architect gets MCP and scripting from its services
//!   with no per-service code.
//! - An app whose public API is a table of actions (Studio's
//!   `actions::CATALOG`) implements [`Surface`] once over the table.
//! - [`Joined`] puts several surfaces behind one.
//!
//! A call blocks its caller until it's answered. It is never made on a
//! real-time thread. A surface sends commands to processors the way any
//! front end does.
//!
//! **Grouping.** [`Surface::begin_group`] / [`Surface::end_group`] make
//! many calls into one undo step. A script run and an agent's batch each
//! use one, through [`grouped`]. When the work fails, `end_group(.., false)`
//! takes back everything the group did.

use std::{fmt, sync::Arc, time::Duration};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
pub use serde_json::Value;

/// What an operation does to what it touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Changes nothing.
    Reads,
    /// Changes something. A document change is one undo step.
    Changes,
    /// Takes away what was made or recorded. A front end asks first.
    Destroys,
}

/// One operation a surface offers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Op {
    /// `module.operation`, e.g. `mixer.set_volume`. Unique in its surface.
    pub name: String,
    /// One line: what it does.
    pub summary: String,
    /// Everything its documentation says (the summary is its first line).
    pub description: String,
    pub effect: Effect,
    /// The JSON Schema of its arguments: always an object, with any shared
    /// definitions it points into inline (`$defs`).
    pub input: Value,
    /// The JSON Schema of what it answers, when known.
    pub output: Option<Value>,
    /// Why it can't be called through this surface, though it exists (a
    /// window's own action with no window attached). `None`: it can.
    pub unavailable: Option<String>,
}

impl Op {
    /// An op that takes `input` and answers nothing in particular.
    pub fn new(name: impl Into<String>, effect: Effect, description: impl Into<String>, input: Value) -> Op {
        let description = description.into();
        let summary = first_line(&description);
        Op {
            name: name.into(),
            summary,
            description,
            effect,
            input,
            output: None,
            unavailable: None,
        }
    }

    /// Its module: what's before the last `.` (`mixer` in `mixer.set_volume`).
    pub fn module(&self) -> &str {
        self.name.rsplit_once('.').map_or("", |(module, _)| module)
    }

    /// Its own name, without the module (`set_volume`).
    pub fn short(&self) -> &str {
        self.name.rsplit_once('.').map_or(&self.name, |(_, short)| short)
    }

    /// Whether it can be called through the surface that listed it.
    pub fn is_available(&self) -> bool {
        self.unavailable.is_none()
    }
}

/// The first line of a description, for a summary.
pub fn first_line(text: &str) -> String {
    text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default().to_owned()
}

/// What kind of no a fault is: what a caller can do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// The call itself is wrong: arguments its schema won't take. Fix the call.
    BadCall,
    /// No such operation, or no such thing it names. Read first (see `see`).
    NotFound,
    /// The operation's own rule said no (its error is in `detail`).
    Refused,
    /// The thing moved on since it was read (a stale revision).
    Conflict,
    /// The caller may not do this.
    NotAllowed,
    /// Busy now: try again later.
    Busy,
    /// It exists, but nothing here serves it.
    NotServed,
    /// It exists, but can't be reached from here now (no window attached).
    Unavailable,
    /// A limit was reached: a budget, a size, a count.
    Limit,
    /// It went wrong in a way none of the above names.
    Failed,
}

/// Whether trying again can work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "when", rename_all = "snake_case")]
pub enum Retry {
    /// Not as it is.
    #[default]
    Never,
    /// After reading what `see` names, with the call changed.
    AfterReading,
    /// The same call, later.
    Later { after_ms: u64 },
}

/// Why a call was refused, as data a program can act on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Fault {
    pub class: Class,
    /// One sentence a person can read.
    pub message: String,
    /// The operation's own error, as its JSON, when it has one.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub detail: Value,
    /// Operations that answer the question this raises (`mixer.get_mix`
    /// after `no_such_track`), or names it might have meant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub see: Vec<String>,
    #[serde(default)]
    pub retry: Retry,
}

impl Fault {
    pub fn new(class: Class, message: impl Into<String>) -> Fault {
        Fault {
            class,
            message: message.into(),
            detail: Value::Null,
            see: Vec::new(),
            retry: Retry::Never,
        }
    }

    pub fn with_detail(mut self, detail: Value) -> Fault {
        self.detail = detail;
        self
    }

    pub fn with_see(mut self, see: impl IntoIterator<Item = impl Into<String>>) -> Fault {
        self.see = see.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_retry(mut self, retry: Retry) -> Fault {
        self.retry = retry;
        self
    }

    /// No operation is called `name`; `see` holds the nearest names there are.
    pub fn unknown_op(name: &str, ops: &[Op]) -> Fault {
        Fault::new(Class::NotFound, format!("there's no operation called {name}"))
            .with_see(near(name, ops))
            .with_retry(Retry::AfterReading)
    }

    /// The arguments aren't what `op`'s schema takes.
    pub fn bad_arguments(op: &str, why: impl fmt::Display) -> Fault {
        Fault::new(Class::BadCall, format!("{op}: {why}"))
            .with_see([op.to_owned()])
            .with_retry(Retry::AfterReading)
    }

    /// The surface doesn't do this at all (no grouping, no subscriptions).
    pub fn unsupported(what: &str) -> Fault {
        Fault::new(Class::NotServed, format!("this surface has no {what}"))
    }

    /// An operation's own error: refused by its rule, its error as detail.
    pub fn refused<E: Serialize + fmt::Display>(error: &E) -> Fault {
        Fault::new(Class::Refused, error.to_string())
            .with_detail(serde_json::to_value(error).unwrap_or(Value::Null))
            .with_retry(Retry::AfterReading)
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if !self.see.is_empty() {
            write!(f, " (see: {})", self.see.join(", "))?;
        }
        Ok(())
    }
}

impl std::error::Error for Fault {}

/// Up to five names in `ops` nearest `name`: the same short name in
/// another module first, then names sharing a word with it.
pub fn near(name: &str, ops: &[Op]) -> Vec<String> {
    let short = name.rsplit_once('.').map_or(name, |(_, short)| short);
    let words: Vec<&str> = short.split(['_', '.']).filter(|word| word.len() > 2).collect();
    let mut scored: Vec<(usize, &str)> = ops
        .iter()
        .filter_map(|op| {
            let score = if op.short() == short {
                100
            } else {
                words.iter().filter(|word| op.short().contains(**word)).count()
            };
            (score > 0).then_some((score, op.name.as_str()))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    scored.into_iter().take(5).map(|(_, name)| name.to_owned()).collect()
}

/// The op `name` names in `ops`: its full name, or a short name only one
/// module has.
pub fn resolve<'a>(ops: &'a [Op], name: &str) -> Result<&'a Op, Fault> {
    if let Some(op) = ops.iter().find(|op| op.name == name) {
        return Ok(op);
    }
    let mut found = ops.iter().filter(|op| op.short() == name);
    match (found.next(), found.next()) {
        (Some(op), None) => Ok(op),
        (Some(first), Some(second)) => Err(Fault::new(
            Class::BadCall,
            format!("{name} is the name of more than one operation: say which"),
        )
        .with_see([first.name.clone(), second.name.clone()].into_iter().chain(found.map(|op| op.name.clone())))
        .with_retry(Retry::AfterReading)),
        (None, _) => Err(Fault::unknown_op(name, ops)),
    }
}

/// What a subscription gives when asked for its next event.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    Event(Value),
    /// Nothing arrived in the time given.
    Quiet,
    /// It won't give any more.
    Ended,
}

/// Events from a surface, read one at a time by whoever asked.
pub struct Subscription(Box<dyn FnMut(Duration) -> Next + Send>);

impl Subscription {
    /// Events from `next`, which waits at most the time it's given.
    pub fn new(next: impl FnMut(Duration) -> Next + Send + 'static) -> Subscription {
        Subscription(Box::new(next))
    }

    /// The next event, waiting at most `within`.
    pub fn next_within(&mut self, within: Duration) -> Next {
        (self.0)(within)
    }
}

impl fmt::Debug for Subscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Subscription")
    }
}

/// What an app can be asked to do. See the crate's docs.
pub trait Surface: Send + Sync {
    /// Every operation, in a stable order.
    fn ops(&self) -> &[Op];

    /// Run `op` (a full name, or a short name only one module has) with
    /// `args` (an object; `null` is no arguments). Answers what it answers,
    /// `null` for nothing.
    fn call(&self, op: &str, args: Value) -> Result<Value, Fault>;

    /// Open one undo step that every call until [`Surface::end_group`] goes
    /// into. Default: this surface has no grouping.
    fn begin_group(&self, label: &str) -> Result<(), Fault> {
        let _ = label; // nothing to group: refused below
        Err(Fault::unsupported("undo grouping"))
    }

    /// Close the step `label` opened: kept, or (`keep: false`) taken back
    /// whole.
    fn end_group(&self, label: &str, keep: bool) -> Result<(), Fault> {
        let _ = (label, keep); // nothing to group: refused below
        Err(Fault::unsupported("undo grouping"))
    }

    /// Events from `op` (a subscription the surface offers). Default: none.
    fn subscribe(&self, op: &str, args: Value) -> Result<Subscription, Fault> {
        let _ = args; // nothing to subscribe to: refused below
        Err(Fault::new(Class::NotServed, format!("{op} isn't a subscription here")))
    }

    /// The op `name` names, as [`resolve`] finds it.
    fn op(&self, name: &str) -> Result<&Op, Fault> {
        resolve(self.ops(), name)
    }
}

impl<S: Surface + ?Sized> Surface for Arc<S> {
    fn ops(&self) -> &[Op] {
        (**self).ops()
    }
    fn call(&self, op: &str, args: Value) -> Result<Value, Fault> {
        (**self).call(op, args)
    }
    fn begin_group(&self, label: &str) -> Result<(), Fault> {
        (**self).begin_group(label)
    }
    fn end_group(&self, label: &str, keep: bool) -> Result<(), Fault> {
        (**self).end_group(label, keep)
    }
    fn subscribe(&self, op: &str, args: Value) -> Result<Subscription, Fault> {
        (**self).subscribe(op, args)
    }
}

impl<S: Surface + ?Sized> Surface for &S {
    fn ops(&self) -> &[Op] {
        (**self).ops()
    }
    fn call(&self, op: &str, args: Value) -> Result<Value, Fault> {
        (**self).call(op, args)
    }
    fn begin_group(&self, label: &str) -> Result<(), Fault> {
        (**self).begin_group(label)
    }
    fn end_group(&self, label: &str, keep: bool) -> Result<(), Fault> {
        (**self).end_group(label, keep)
    }
    fn subscribe(&self, op: &str, args: Value) -> Result<Subscription, Fault> {
        (**self).subscribe(op, args)
    }
}

/// Run `work` as one undo step named `label`: kept when it succeeds, taken
/// back whole when it fails. A surface with no grouping runs it ungrouped.
pub fn grouped<T, E: From<Fault>>(surface: &dyn Surface, label: &str, work: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    let opened = match surface.begin_group(label) {
        Ok(()) => true,
        Err(fault) if fault.class == Class::NotServed => false,
        Err(fault) => return Err(fault.into()),
    };
    let done = work();
    if opened {
        surface.end_group(label, done.is_ok())?;
    }
    done
}

/// Several surfaces as one: their ops in order, each call sent to the one
/// that has it. Two with an op of the same name is a bug, caught by
/// [`Joined::new`].
pub struct Joined {
    parts: Vec<Arc<dyn Surface>>,
    ops: Vec<Op>,
    /// For each op, the part that has it.
    owner: Vec<usize>,
}

impl Joined {
    /// # Panics
    /// When two parts have an op of the same name.
    pub fn new(parts: Vec<Arc<dyn Surface>>) -> Joined {
        let mut ops: Vec<Op> = Vec::new();
        let mut owner = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            for op in part.ops() {
                assert!(
                    !ops.iter().any(|seen| seen.name == op.name),
                    "two surfaces both have an op called {}",
                    op.name
                );
                ops.push(op.clone());
                owner.push(index);
            }
        }
        Joined { parts, ops, owner }
    }

    fn part(&self, op: &str) -> Result<(&Arc<dyn Surface>, String), Fault> {
        let found = resolve(&self.ops, op)?;
        let index = self.ops.iter().position(|op| op.name == found.name).expect("resolve found it in this list");
        Ok((&self.parts[self.owner[index]], found.name.clone()))
    }
}

impl Surface for Joined {
    fn ops(&self) -> &[Op] {
        &self.ops
    }
    fn call(&self, op: &str, args: Value) -> Result<Value, Fault> {
        let (part, name) = self.part(op)?;
        part.call(&name, args)
    }
    /// Opens the step in every part that groups; parts that don't are passed over.
    fn begin_group(&self, label: &str) -> Result<(), Fault> {
        let mut any = false;
        for part in &self.parts {
            match part.begin_group(label) {
                Ok(()) => any = true,
                Err(fault) if fault.class == Class::NotServed => {}
                Err(fault) => return Err(fault),
            }
        }
        if any { Ok(()) } else { Err(Fault::unsupported("undo grouping")) }
    }
    fn end_group(&self, label: &str, keep: bool) -> Result<(), Fault> {
        let mut first = Ok(());
        for part in &self.parts {
            match part.end_group(label, keep) {
                Err(fault) if fault.class != Class::NotServed && first.is_ok() => first = Err(fault),
                _ => {}
            }
        }
        first
    }
    fn subscribe(&self, op: &str, args: Value) -> Result<Subscription, Fault> {
        let (part, name) = self.part(op)?;
        part.subscribe(&name, args)
    }
}

/// The JSON Schema of `T`, as a value.
pub fn schema_of<T: JsonSchema>() -> Value {
    serde_json::to_value(schemars::schema_for!(T)).expect("a schema is JSON")
}

/// Ops whose name, summary or description has `like` in it (any case), in
/// `module` if given, with `effect` if given: what a search tool answers.
pub fn search<'a>(ops: &'a [Op], like: Option<&str>, module: Option<&str>, effect: Option<Effect>) -> Vec<&'a Op> {
    let like = like.map(str::to_lowercase);
    ops.iter()
        .filter(|op| module.is_none_or(|module| op.module() == module))
        .filter(|op| effect.is_none_or(|effect| op.effect == effect))
        .filter(|op| {
            like.as_deref().is_none_or(|like| {
                like.split_whitespace().all(|word| {
                    op.name.to_lowercase().contains(word) || op.description.to_lowercase().contains(word)
                })
            })
        })
        .collect()
}

/// The modules of `ops`, in order of first appearance.
pub fn modules(ops: &[Op]) -> Vec<&str> {
    let mut seen: Vec<&str> = Vec::new();
    for op in ops {
        if !seen.contains(&op.module()) {
            seen.push(op.module());
        }
    }
    seen
}

/// Drive a future to its end on this thread, for a surface over async
/// methods. Nothing here needs a runtime. A future that waits on a
/// runtime's I/O must be called from outside that runtime's threads.
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::task::{Context, Poll, Wake, Waker};
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}

/// What `#[architect::service(surface)]` generates code with. Not an API.
#[doc(hidden)]
pub mod __private {
    pub use schemars;
    pub use serde;
    pub use serde_json;

    use super::{Fault, Next, Subscription, Value};

    use futures_core::Stream;

    /// The arguments in `args` as `T`, or a fault naming `op`.
    pub fn arguments<T: serde::de::DeserializeOwned>(op: &str, args: Value) -> Result<T, Fault> {
        let args = if args.is_null() { Value::Object(Default::default()) } else { args };
        serde_json::from_value(args).map_err(|why| Fault::bad_arguments(op, why))
    }

    /// An answer as JSON.
    pub fn answer<T: serde::Serialize>(value: &T) -> Result<Value, Fault> {
        serde_json::to_value(value).map_err(|why| Fault::new(super::Class::Failed, format!("the answer isn't JSON: {why}")))
    }

    /// A subscription whose events `run` sends from a thread of its own:
    /// for a stream that borrows its service, made and read on that thread.
    /// The thread ends when the stream does, or at the first event after
    /// the subscription is dropped.
    pub fn on_thread(run: impl FnOnce(&std::sync::mpsc::Sender<Value>) + Send + 'static) -> Subscription {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || run(&send));
        Subscription::new(move |within| match receive.recv_timeout(within) {
            Ok(event) => Next::Event(event),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Next::Quiet,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Next::Ended,
        })
    }

    /// Send each item of `stream`, as JSON, until it ends or nobody listens.
    pub fn drain<S, T>(stream: S, send: &std::sync::mpsc::Sender<Value>)
    where
        S: Stream<Item = T>,
        T: serde::Serialize,
    {
        let mut stream = std::pin::pin!(stream);
        while let Some(item) = super::block_on(std::future::poll_fn(|context| stream.as_mut().poll_next(context))) {
            let Ok(event) = serde_json::to_value(&item) else { return };
            if send.send(event).is_err() {
                return;
            }
        }
    }

    /// An input schema with no `$schema` key and an object at its root.
    pub fn input<T: schemars::JsonSchema>() -> Value {
        let mut schema = super::schema_of::<T>();
        if let Some(fields) = schema.as_object_mut() {
            fields.remove("$schema");
            fields.remove("title");
        }
        schema
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(test)]
mod tests;
