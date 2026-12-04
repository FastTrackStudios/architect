//! Luau scripts over any [`Surface`], with nothing written per operation.
//!
//! A script sees:
//! - **one table per module** of the surface, its ops as functions taking one
//!   table of arguments: `mixer.set_volume{id = 2, gain = 0.5}`. The same
//!   tables are under the app's name too (`studio.mixer…`). Where a module's
//!   name is one of Luau's own (`table`, `string`…), only that copy exists.
//! - `call(name, args)`: any op by name; `ops()`: every op's name, effect and
//!   summary; `describe(name)`: one op's schemas;
//! - `watch(name, args, within_ms)`: an iterator over a subscription's events
//!   (`for ev in watch("notes.added") do … end`), ending when none arrives
//!   within the time (default 1000 ms);
//! - `args`: what the run was given; `print`: kept in the [`Report`].
//!
//! Answers are Lua values (JSON `null` is `nil`). A refused call raises an
//! error whose value is a table: `class`, `message`, `detail`, `see`, `op`
//! and `line`. `pcall` catches it, and uncaught it stops the script, reported
//! with the line ([`ScriptError`]).
//!
//! **Sandboxed.** Each run gets a fresh Luau state with `sandbox(true)`
//! (globals read-only), no `require`, `loadstring`, `getfenv`/`setfenv`, and
//! only `os.clock` of `os`. Luau has no files, network or processes. A
//! module the app hands in ([`Runtime::with_module`]) is the only way to
//! more.
//!
//! **Budgets.** [`Limits`]: steps (counted at every call and loop turn),
//! memory, and wall time; and [`Cancel`] stops a run from another thread.
//! Each is checked at those same points, so a runaway loop stops.
//!
//! **One undo step a run.** [`Runtime::run`] wraps the run in
//! [`architect_surface::grouped`]: kept if it ends well, taken back whole if
//! it fails. The script calls ops exactly as any front end does, on the
//! caller's thread, never on a real-time thread.

use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use architect_surface::{Class, Fault, Next, Surface, Value, grouped};
use mlua::{Lua, LuaSerdeExt, VmState, serde::SerializeOptions};
use serde_json::json;

/// What one run may use.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// Steps: each call and each turn of a loop is one.
    pub steps: u64,
    /// Bytes the Luau state may hold.
    pub memory: usize,
    /// Wall time, calls into the surface included.
    pub time: Duration,
}

impl Default for Limits {
    /// Old Studio's: 10,000,000 steps and 64 MiB; and 30 seconds.
    fn default() -> Limits {
        Limits {
            steps: 10_000_000,
            memory: 64 * 1024 * 1024,
            time: Duration::from_secs(30),
        }
    }
}

/// Stops a run from anywhere: the run ends at its next step.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Cancel {
        Cancel::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// What a run that ended well did.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// What the script returned (its first value), as JSON.
    pub value: Value,
    /// Every `print`, a line each.
    pub printed: Vec<String>,
    /// How many ops it called.
    pub calls: u64,
}

/// What kind of failure a run was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// It doesn't compile.
    Syntax,
    /// A Luau error: `error(...)`, a nil indexed, a bad argument.
    Runtime,
    /// An op refused it, uncaught (the fault is in [`ScriptError::fault`]).
    Call,
    /// A budget ran out.
    Limit,
    /// [`Cancel::cancel`] was called.
    Cancelled,
}

/// Why a run failed, with the script's line where there is one.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptError {
    pub kind: Kind,
    pub script: String,
    pub line: Option<u32>,
    pub message: String,
    /// The op's fault, when an op's refusal stopped it.
    pub fault: Option<Fault>,
    /// What it printed before it stopped.
    pub printed: Vec<String>,
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{line}: {}", self.script, self.message),
            None => write!(f, "{}: {}", self.script, self.message),
        }
    }
}

impl std::error::Error for ScriptError {}

/// A fault from grouping (the step couldn't be opened or closed).
impl From<Fault> for ScriptError {
    fn from(fault: Fault) -> ScriptError {
        ScriptError {
            kind: Kind::Call,
            script: String::new(),
            line: None,
            message: fault.message.clone(),
            fault: Some(fault),
            printed: Vec::new(),
        }
    }
}

impl ScriptError {
    /// As a surface fault: a refusal keeps its class, a budget is `limit`,
    /// anything else `failed`; `detail` holds the line, the kind and what
    /// was printed.
    pub fn to_fault(&self) -> Fault {
        let class = match (self.kind, &self.fault) {
            (Kind::Call, Some(fault)) => fault.class,
            (Kind::Limit | Kind::Cancelled, _) => Class::Limit,
            _ => Class::Failed,
        };
        let mut fault = Fault::new(class, self.to_string()).with_detail(json!({
            "kind": format!("{:?}", self.kind).to_lowercase(),
            "script": self.script,
            "line": self.line,
            "printed": self.printed,
            "fault": self.fault,
        }));
        if let Some(inner) = &self.fault {
            fault.see = inner.see.clone();
            fault.retry = inner.retry;
        }
        fault
    }
}

/// A module the app adds to every run: a global made by `install`.
pub type Module = Arc<dyn Fn(&Lua) -> mlua::Result<()> + Send + Sync>;

/// Runs scripts against one surface. Cheap to clone; each run is its own
/// Luau state.
#[derive(Clone)]
pub struct Runtime {
    surface: Arc<dyn Surface>,
    /// The app's name: the table every module is also under.
    app: String,
    limits: Limits,
    modules: Vec<Module>,
}

/// Names a module can't take as a global of its own: Luau's.
const LUAU_GLOBALS: &[&str] = &[
    "assert", "bit32", "buffer", "call", "collectgarbage", "coroutine", "debug", "describe", "error", "gcinfo", "getmetatable", "ipairs", "math", "next",
    "newproxy", "ops", "os", "pairs", "pcall", "print", "rawequal", "rawget", "rawlen", "rawset", "select", "setmetatable", "string", "table", "tonumber",
    "tostring", "type", "typeof", "unpack", "utf8", "vector", "watch", "xpcall", "args", "_G", "_VERSION",
];

impl Runtime {
    /// Scripts against `surface`, whose modules are also under `app` (the
    /// app's name, e.g. `studio`).
    pub fn new(app: impl Into<String>, surface: Arc<dyn Surface>) -> Runtime {
        Runtime {
            surface,
            app: app.into(),
            limits: Limits::default(),
            modules: Vec::new(),
        }
    }

    pub fn with_limits(mut self, limits: Limits) -> Runtime {
        self.limits = limits;
        self
    }

    /// Something more for every script (a file the app chose, a clock).
    pub fn with_module(mut self, install: impl Fn(&Lua) -> mlua::Result<()> + Send + Sync + 'static) -> Runtime {
        self.modules.push(Arc::new(install));
        self
    }

    pub fn surface(&self) -> &Arc<dyn Surface> {
        &self.surface
    }

    /// Run `source` (named `script` in its errors) with `args`, as one undo
    /// step named `Script: <script>`.
    pub fn run(&self, script: &str, source: &str, args: Value, cancel: &Cancel) -> Result<Report, ScriptError> {
        let label = format!("Script: {script}");
        grouped(&*self.surface, &label, || self.run_ungrouped(script, source, args, cancel))
    }

    /// Run with no undo step of its own: each change is its own step, or
    /// part of a step the caller holds open.
    pub fn run_ungrouped(&self, script: &str, source: &str, args: Value, cancel: &Cancel) -> Result<Report, ScriptError> {
        let run = Run::default();
        let fail = |kind, line, message: String, fault| ScriptError {
            kind,
            script: script.to_owned(),
            line,
            message,
            fault,
            printed: run.printed(),
        };
        let lua = self
            .prepare(&run, cancel, args)
            .map_err(|why| fail(Kind::Runtime, None, format!("the script's world couldn't be made: {why}"), None))?;
        let chunk = lua.load(source).set_name(format!("@{script}"));
        match chunk.eval::<mlua::Value>() {
            Ok(value) => {
                let value = lua.from_value::<Value>(value).unwrap_or(Value::Null);
                Ok(Report {
                    value,
                    printed: run.printed(),
                    calls: run.calls.load(Ordering::Relaxed),
                })
            }
            Err(error) => {
                let stopped = *run.stopped.lock().unwrap_or_else(PoisonError::into_inner);
                let text = error_text(&error);
                let (line, message) = split_line(script, &text);
                let fault = run.last_fault.lock().unwrap_or_else(PoisonError::into_inner).take();
                let kind = match (stopped, &error, &fault) {
                    (Some(kind), _, _) => kind,
                    (None, mlua::Error::SyntaxError { .. }, _) => Kind::Syntax,
                    (None, mlua::Error::MemoryError(_), _) => Kind::Limit,
                    (None, _, Some(fault)) if message.contains(&fault.message) => Kind::Call,
                    _ => Kind::Runtime,
                };
                let fault = (kind == Kind::Call).then_some(fault).flatten();
                Err(fail(kind, line, message, fault))
            }
        }
    }

    fn prepare(&self, run: &Run, cancel: &Cancel, args: Value) -> mlua::Result<Lua> {
        let lua = Lua::new();
        lua.set_memory_limit(self.limits.memory)?;
        let limits = self.limits;
        let began = Instant::now();
        let (steps, stopped, cancel) = (run.steps.clone(), run.stopped.clone(), cancel.clone());
        lua.set_interrupt(move |_| {
            let taken = steps.fetch_add(1, Ordering::Relaxed) + 1;
            let over = if cancel.is_cancelled() {
                Some((Kind::Cancelled, "the run was cancelled".to_owned()))
            } else if taken > limits.steps {
                Some((Kind::Limit, format!("the script took more than {} steps", limits.steps)))
            } else if taken % 1024 == 0 && began.elapsed() > limits.time {
                Some((Kind::Limit, format!("the script ran longer than {:?}", limits.time)))
            } else {
                None
            };
            match over {
                Some((kind, why)) => {
                    *stopped.lock().unwrap_or_else(PoisonError::into_inner) = Some(kind);
                    Err(mlua::Error::runtime(why))
                }
                None => Ok(VmState::Continue),
            }
        });
        let globals = lua.globals();
        for name in ["require", "loadstring", "getfenv", "setfenv", "dofile", "loadfile", "load"] {
            globals.raw_set(name, mlua::Nil)?;
        }
        let os = lua.create_table()?;
        let clock_started = Instant::now();
        os.set("clock", lua.create_function(move |_, ()| Ok(clock_started.elapsed().as_secs_f64()))?)?;
        globals.raw_set("os", os)?;
        let printed = run.printed.clone();
        globals.raw_set(
            "print",
            lua.create_function(move |lua, values: mlua::MultiValue| {
                let parts: Vec<String> = values.iter().map(|value| to_display(lua, value)).collect();
                printed.lock().unwrap_or_else(PoisonError::into_inner).push(parts.join("\t"));
                Ok(())
            })?,
        )?;
        globals.raw_set("args", to_lua(&lua, &args)?)?;
        self.bind_surface(&lua, run)?;
        for install in &self.modules {
            install(&lua)?;
        }
        lua.sandbox(true)?;
        Ok(lua)
    }

    /// `call`, `ops`, `describe`, `watch`, and a table per module.
    fn bind_surface(&self, lua: &Lua, run: &Run) -> mlua::Result<()> {
        let globals = lua.globals();
        let raw_call = {
            let (surface, calls, last_fault) = (self.surface.clone(), run.calls.clone(), run.last_fault.clone());
            lua.create_function(move |lua, (name, args): (String, Option<mlua::Value>)| {
                let args = match args {
                    Some(mlua::Value::Nil) | None => json!({}),
                    Some(value) => lua.from_value::<Value>(value)?,
                };
                calls.fetch_add(1, Ordering::Relaxed);
                match surface.call(&name, args) {
                    Ok(answer) => Ok((true, to_lua(lua, &answer)?)),
                    Err(fault) => {
                        let table = to_lua(lua, &serde_json::to_value(&fault).unwrap_or(Value::Null))?;
                        *last_fault.lock().unwrap_or_else(PoisonError::into_inner) = Some(fault);
                        Ok((false, table))
                    }
                }
            })?
        };
        // The raising half is Luau, so a fault carries the caller's line.
        let (call, op_function): (mlua::Function, mlua::Function) = lua
            .load(
                r#"
                local raw = ...
                local Fault = { __tostring = function(f)
                    if f.line then return "line " .. f.line .. ": " .. f.message end
                    return f.message
                end }
                local function call(name, args)
                    local ok, answer = raw(name, args)
                    if ok then return answer end
                    answer.op = name
                    for level = 2, 8 do
                        local source, line = debug.info(level, "sl")
                        if source == nil then break end
                        if source ~= "architect" and source ~= "=architect" and line and line > 0 then
                            answer.line = line
                            break
                        end
                    end
                    error(setmetatable(answer, Fault), 0)
                end
                return call, function(name)
                    return function(args) return call(name, args) end
                end
                "#,
            )
            .set_name("=architect")
            .call(raw_call)?;
        globals.raw_set("call", call)?;

        let app = lua.create_table()?;
        let ops = self.surface.ops();
        for module in architect_surface::modules(ops) {
            let table = lua.create_table()?;
            for op in ops.iter().filter(|op| op.module() == module) {
                table.raw_set(op.short(), op_function.call::<mlua::Function>(op.name.clone())?)?;
            }
            app.raw_set(module, table.clone())?;
            if !module.is_empty() && !LUAU_GLOBALS.contains(&module) && module != self.app {
                globals.raw_set(module, table)?;
            }
        }
        globals.raw_set(self.app.as_str(), app)?;

        let listing: Vec<Value> = ops
            .iter()
            .map(|op| json!({ "name": op.name, "effect": op.effect, "summary": op.summary, "unavailable": op.unavailable }))
            .collect();
        let listing = Value::Array(listing);
        globals.raw_set("ops", lua.create_function(move |lua, ()| to_lua(lua, &listing))?)?;
        let surface = self.surface.clone();
        globals.raw_set(
            "describe",
            lua.create_function(move |lua, name: String| match surface.op(&name) {
                Ok(op) => to_lua(lua, &json!({ "name": op.name, "effect": op.effect, "description": op.description, "input": op.input, "output": op.output })),
                Err(fault) => Err(mlua::Error::runtime(fault.to_string())),
            })?,
        )?;
        let surface = self.surface.clone();
        globals.raw_set(
            "watch",
            lua.create_function(move |lua, (name, args, within_ms): (String, Option<mlua::Value>, Option<u64>)| {
                let args = match args {
                    Some(mlua::Value::Nil) | None => json!({}),
                    Some(value) => lua.from_value::<Value>(value)?,
                };
                let within = Duration::from_millis(within_ms.unwrap_or(1000));
                let subscription = surface.subscribe(&name, args).map_err(|fault| mlua::Error::runtime(fault.to_string()))?;
                let subscription = Arc::new(Mutex::new(subscription));
                lua.create_function(move |lua, ()| {
                    let next = subscription.lock().unwrap_or_else(PoisonError::into_inner).next_within(within);
                    match next {
                        Next::Event(event) => to_lua(lua, &event),
                        Next::Quiet | Next::Ended => Ok(mlua::Value::Nil),
                    }
                })
            })?,
        )?;
        Ok(())
    }
}

impl architect_mcp::Scripts for Runtime {
    fn run(&self, name: &str, source: &str, args: Value) -> Result<Value, Fault> {
        let report = Runtime::run(self, name, source, args, &Cancel::new()).map_err(|error| error.to_fault())?;
        Ok(json!({ "value": report.value, "printed": report.printed, "calls": report.calls }))
    }
}

/// What a run keeps while it runs.
#[derive(Default)]
struct Run {
    printed: Arc<Mutex<Vec<String>>>,
    steps: Arc<AtomicU64>,
    calls: Arc<AtomicU64>,
    stopped: Arc<Mutex<Option<Kind>>>,
    last_fault: Arc<Mutex<Option<Fault>>>,
}

impl Run {
    fn printed(&self) -> Vec<String> {
        self.printed.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// JSON as Luau: `null` is `nil`, arrays are sequences.
fn to_lua(lua: &Lua, value: &Value) -> mlua::Result<mlua::Value> {
    lua.to_value_with(value, SerializeOptions::new().serialize_none_to_null(false).serialize_unit_to_null(false))
}

/// A value as `print` shows it: text as itself, tables as JSON.
fn to_display(lua: &Lua, value: &mlua::Value) -> String {
    match value {
        mlua::Value::String(text) => text.to_string_lossy(),
        mlua::Value::Table(_) => lua.from_value::<Value>(value.clone()).map_or_else(|_| "table".to_owned(), |json| json.to_string()),
        mlua::Value::Nil => "nil".to_owned(),
        other => other.to_string().unwrap_or_else(|_| other.type_name().to_owned()),
    }
}

/// The message of an error, unwrapped from callback wrappers.
fn error_text(error: &mlua::Error) -> String {
    match error {
        mlua::Error::CallbackError { cause, .. } => error_text(cause),
        mlua::Error::SyntaxError { message, .. } => message.clone(),
        mlua::Error::RuntimeError(message) => message.clone(),
        other => other.to_string(),
    }
}

/// `script:12: message` (or `line 12: message`, a fault's) split into the
/// line and the message; the first line of a traceback only.
fn split_line(script: &str, text: &str) -> (Option<u32>, String) {
    let first = text.lines().next().unwrap_or_default();
    for prefix in [format!("{script}:"), "line ".to_owned()] {
        if let Some(at) = first.find(&prefix) {
            let rest = &first[at + prefix.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let (Ok(line), Some(message)) = (digits.parse(), rest[digits.len()..].strip_prefix(": ")) {
                return (Some(line), message.to_owned());
            }
        }
    }
    (None, first.to_owned())
}

#[cfg(test)]
mod tests;
