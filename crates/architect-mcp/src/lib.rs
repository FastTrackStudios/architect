//! An MCP server for any [`Surface`]. Nothing in it is written per
//! operation: every tool, resource and fault comes from the surface's ops.
//!
//! **Tools.** A session always has the generic tools:
//! - `actions {like?, module?, effect?}`: search the ops (name, summary, effect);
//! - `describe {name}`: one op's schemas and description;
//! - `run {name, args?}`: call any op;
//! - `batch {calls: [{name, args?}], label?}`: several calls as one undo step, all or nothing;
//! - `watch {name, args?, max?, within_ms?}`: events from a subscription;
//! - `tools {sets}`: switch which tool sets are offered (`notifications/tools/list_changed`);
//! - `script {source, args?}`: when a [`Scripts`] runner is given (`architect-luau`).
//!
//! It also has one generated tool per op of each **tool set** it was given
//! ([`ToolSet`]; the default sets at [`Server::with_default_sets`], others
//! named at start with [`Session::with_sets`] or switched with `tools`). The
//! tool's name is the op's name with `.` as `_`, its input is the op's
//! schema, and its hints come from the op's effect. An op that can't be called
//! here (`Op::unavailable`) is never a tool. `describe` says why.
//!
//! **Resources.** Each op that reads and needs no arguments is a resource
//! (`<scheme>://<op>`); a reading op with arguments is a template
//! (`<scheme>://<op>{?a,b}`); `<scheme>://ops` is the op list.
//!
//! **Faults.** A refused call is `isError: true` with the [`Fault`] as
//! `structuredContent`, and one sentence plus `see:` as text.
//!
//! **Transports.** [`Server::handle`] is pure: one message in, the replies
//! and notifications out. [`Server::serve_stdio`] runs it over newline
//! JSON. [`Server::handle_http`] is streamable HTTP's POST (answered with
//! JSON; `Origin` must be local, a bearer token when set), for whatever HTTP
//! listener the app has.

use std::{
    collections::BTreeMap,
    io::{self, BufRead, Write},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use architect_surface::{Class, Effect, Fault, Next, Op, Surface, Value, grouped, search};
use serde_json::json;

/// The protocol versions spoken, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// The generic tools, always offered.
pub const GENERIC_TOOLS: &[&str] = &["actions", "describe", "run", "batch", "watch", "tools"];

/// An answer's pictures: an op that answers an object with this key
/// (`[{"data": <base64>, "mimeType": "image/png"}]`) has them sent as image
/// content, not in its text or structured content.
pub const IMAGES: &str = "_images";

/// The most calls one batch holds.
pub const MAX_BATCH: usize = 64;

/// A tool set: a name a client asks for, and the ops it offers as tools,
/// each an op's full name or a module (`mixer` is every `mixer.*`).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSet {
    pub name: String,
    pub description: String,
    pub ops: Vec<String>,
}

impl ToolSet {
    pub fn new(name: impl Into<String>, description: impl Into<String>, ops: impl IntoIterator<Item = impl Into<String>>) -> ToolSet {
        ToolSet {
            name: name.into(),
            description: description.into(),
            ops: ops.into_iter().map(Into::into).collect(),
        }
    }

    /// Whether `op` is in the set.
    pub fn has(&self, op: &Op) -> bool {
        self.ops.iter().any(|entry| entry == "*" || *entry == op.name || entry == op.module())
    }
}

/// Another name for an op, kept so older clients' tools still answer
/// (offered in the set `aliases`).
#[derive(Debug, Clone, PartialEq)]
pub struct Alias {
    pub name: String,
    pub op: String,
    /// Fixed arguments merged under the caller's.
    pub args: Value,
}

/// A prompt: words with `{{argument}}` holes, and its arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    pub name: String,
    pub description: String,
    /// Each argument: its name, what it is, whether it's required.
    pub arguments: Vec<(String, String, bool)>,
    pub text: String,
}

/// Something that runs a script against the surface: `architect-luau`'s
/// runtime, given to [`Server::with_scripts`] for the `script` tool.
pub trait Scripts: Send + Sync {
    /// Run `source` (named `name` in its errors) with `args`, as one undo step.
    fn run(&self, name: &str, source: &str, args: Value) -> Result<Value, Fault>;
}

/// One client's session: what it negotiated and which sets it has.
#[derive(Debug, Clone, Default)]
pub struct Session {
    pub protocol: Option<String>,
    pub client: Option<String>,
    /// The sets offered now; `None`: the server's default.
    sets: Option<Vec<String>>,
}

impl Session {
    pub fn with_sets(sets: impl IntoIterator<Item = impl Into<String>>) -> Session {
        Session {
            sets: Some(sets.into_iter().map(Into::into).collect()),
            ..Session::default()
        }
    }
}

/// The server. See the crate's docs.
pub struct Server {
    name: String,
    version: String,
    surface: Arc<dyn Surface>,
    sets: Vec<ToolSet>,
    default_sets: Vec<String>,
    aliases: Vec<Alias>,
    prompts: Vec<Prompt>,
    scheme: String,
    instructions: Option<String>,
    scripts: Option<Arc<dyn Scripts>>,
    token: Option<String>,
    sessions: Mutex<BTreeMap<String, Session>>,
}

impl Server {
    /// A server over `surface`. With no sets given, every op is a tool (the
    /// set `all`); give sets with [`Server::with_sets`].
    pub fn new(name: impl Into<String>, version: impl Into<String>, surface: Arc<dyn Surface>) -> Server {
        let name = name.into();
        Server {
            scheme: name.to_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), "-"),
            name,
            version: version.into(),
            surface,
            sets: vec![ToolSet::new("all", "Every operation as a tool.", ["*"])],
            default_sets: vec!["all".into()],
            aliases: Vec::new(),
            prompts: Vec::new(),
            instructions: None,
            scripts: None,
            token: None,
            sessions: Mutex::default(),
        }
    }

    /// The tool sets (the set `all` is always there too).
    pub fn with_sets(mut self, sets: Vec<ToolSet>) -> Server {
        self.sets.retain(|set| set.name == "all");
        self.sets.extend(sets);
        self
    }

    /// The sets a session starts with.
    pub fn with_default_sets(mut self, sets: impl IntoIterator<Item = impl Into<String>>) -> Server {
        self.default_sets = sets.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_aliases(mut self, aliases: Vec<Alias>) -> Server {
        self.aliases = aliases;
        self
    }

    pub fn with_prompts(mut self, prompts: Vec<Prompt>) -> Server {
        self.prompts = prompts;
        self
    }

    /// The resources' URI scheme (default: the name, lower case).
    pub fn with_scheme(mut self, scheme: impl Into<String>) -> Server {
        self.scheme = scheme.into();
        self
    }

    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Server {
        self.instructions = Some(instructions.into());
        self
    }

    /// The `script` tool, run by `scripts`.
    pub fn with_scripts(mut self, scripts: Arc<dyn Scripts>) -> Server {
        self.scripts = Some(scripts);
        self
    }

    /// Over HTTP, every request must bring `Authorization: Bearer <token>`.
    pub fn with_token(mut self, token: impl Into<String>) -> Server {
        self.token = Some(token.into());
        self
    }

    pub fn surface(&self) -> &Arc<dyn Surface> {
        &self.surface
    }

    pub fn sets(&self) -> &[ToolSet] {
        &self.sets
    }

    /// The sets `session` has now.
    pub fn sets_of<'a>(&'a self, session: &'a Session) -> &'a [String] {
        session.sets.as_deref().unwrap_or(&self.default_sets)
    }

    /// Answer one JSON-RPC message: the reply (none for a notification),
    /// then any notifications it caused.
    pub fn handle(&self, session: &mut Session, message: Value) -> Vec<Value> {
        let id = message.get("id").cloned();
        let method = message["method"].as_str().unwrap_or_default().to_owned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = id else {
            // A notification (`notifications/initialized`, `…/cancelled`): nothing to answer.
            return Vec::new();
        };
        let mut notes = Vec::new();
        let result = match method.as_str() {
            "initialize" => Ok(self.initialize(session, &params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": self.tools(session) })),
            "tools/call" => Ok(self.call_tool(session, &params, &mut notes)),
            "resources/list" => Ok(json!({ "resources": self.resources() })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": self.templates() })),
            "resources/read" => self.read_resource(&params),
            "prompts/list" => Ok(json!({ "prompts": self.prompts.iter().map(prompt_listing).collect::<Vec<_>>() })),
            "prompts/get" => self.get_prompt(&params),
            "" => Err(rpc_error(-32600, "a request names its method")),
            other => Err(rpc_error(-32601, &format!("there's no method {other}"))),
        };
        let reply = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
        };
        std::iter::once(reply).chain(notes).collect()
    }

    fn initialize(&self, session: &mut Session, params: &Value) -> Value {
        let asked = params["protocolVersion"].as_str().unwrap_or_default();
        // One the client asked for if spoken here, else the newest spoken:
        // the client decides whether it can go on.
        let protocol = PROTOCOL_VERSIONS.iter().find(|version| **version == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
        session.protocol = Some((*protocol).to_owned());
        session.client = params["clientInfo"]["name"].as_str().map(str::to_owned);
        let mut result = json!({
            "protocolVersion": protocol,
            "capabilities": {
                "tools": { "listChanged": true },
                "resources": {},
                "prompts": {},
            },
            "serverInfo": { "name": self.name, "version": self.version },
        });
        if let Some(instructions) = &self.instructions {
            result["instructions"] = json!(instructions);
        }
        result
    }

    /// The tools `session` is offered now.
    pub fn tools(&self, session: &Session) -> Vec<Value> {
        let mut tools = self.generic_tools();
        let sets: Vec<&ToolSet> = self
            .sets_of(session)
            .iter()
            .filter_map(|name| self.sets.iter().find(|set| set.name == *name))
            .collect();
        for op in self.surface.ops().iter().filter(|op| op.is_available()) {
            if sets.iter().any(|set| set.has(op)) {
                tools.push(op_tool(op));
            }
        }
        if self.sets_of(session).iter().any(|set| set == "aliases") {
            for alias in &self.aliases {
                if let Ok(op) = self.surface.op(&alias.op) {
                    let mut tool = op_tool(op);
                    tool["name"] = json!(alias.name);
                    tool["description"] = json!(format!("Older name for {}. {}", op.name, op.description));
                    tools.push(tool);
                }
            }
        }
        tools
    }

    fn generic_tools(&self) -> Vec<Value> {
        let modules: Vec<&str> = architect_surface::modules(self.surface.ops());
        let effects = json!(["reads", "changes", "destroys"]);
        let sets: Vec<&str> = self.sets.iter().map(|set| set.name.as_str()).chain(["aliases"]).collect();
        let sets_described: Vec<String> = self.sets.iter().map(|set| format!("{}: {}", set.name, set.description)).collect();
        let mut tools = vec![
            json!({
                "name": "actions",
                "description": format!("Search everything {} can do: each operation's name, what it does, and whether it reads, changes or destroys. Words in `like` must all appear. Modules: {}.", self.name, modules.join(", ")),
                "inputSchema": { "type": "object", "properties": {
                    "like": { "type": "string" },
                    "module": { "type": "string", "enum": modules },
                    "effect": { "type": "string", "enum": effects },
                }, "additionalProperties": false },
                "annotations": { "readOnlyHint": true },
            }),
            json!({
                "name": "describe",
                "description": "One operation in full: what it does, the JSON Schema of its arguments and of its answer, and why it can't be called here if it can't.",
                "inputSchema": { "type": "object", "properties": { "name": { "type": "string" } }, "required": ["name"], "additionalProperties": false },
                "annotations": { "readOnlyHint": true },
            }),
            json!({
                "name": "run",
                "description": "Call any operation by its name (`module.operation`, or the bare name when one module has it) with its arguments.",
                "inputSchema": { "type": "object", "properties": { "name": { "type": "string" }, "args": { "type": "object" } }, "required": ["name"], "additionalProperties": false },
            }),
            json!({
                "name": "batch",
                "description": format!("Several calls as one undo step, all or nothing: if one is refused, everything before it is taken back and the answer names its step. At most {MAX_BATCH}."),
                "inputSchema": { "type": "object", "properties": {
                    "calls": { "type": "array", "maxItems": MAX_BATCH, "items": { "type": "object", "properties": { "name": { "type": "string" }, "args": { "type": "object" } }, "required": ["name"] } },
                    "label": { "type": "string" },
                }, "required": ["calls"], "additionalProperties": false },
            }),
            json!({
                "name": "watch",
                "description": "Events from a subscription: at most `max` (default 20), waiting at most `within_ms` (default 1000) in all.",
                "inputSchema": { "type": "object", "properties": {
                    "name": { "type": "string" }, "args": { "type": "object" },
                    "max": { "type": "integer", "minimum": 1, "maximum": 1000 },
                    "within_ms": { "type": "integer", "minimum": 0, "maximum": 60000 },
                }, "required": ["name"], "additionalProperties": false },
                "annotations": { "readOnlyHint": true },
            }),
            json!({
                "name": "tools",
                "description": format!("Choose which tool sets are offered as tools of their own (the generic tools always are). Sets: {}; `aliases` adds older tool names.", sets_described.join("; ")),
                "inputSchema": { "type": "object", "properties": {
                    "sets": { "type": "array", "items": { "type": "string", "enum": sets } },
                }, "required": ["sets"], "additionalProperties": false },
            }),
        ];
        if self.scripts.is_some() {
            tools.push(json!({
                "name": "script",
                "description": format!("Run a Luau script against {}: each module is a table of its operations (`mixer.set_volume{{id = 2, gain = 0.5}}`), `call(name, args)` calls any, `args` holds what you pass. The whole run is one undo step, taken back if it fails. No files, network or OS. Its instructions, memory and time are limited. Answers what it returns, what it printed, and on failure the line.", self.name),
                "inputSchema": { "type": "object", "properties": { "source": { "type": "string" }, "args": { "type": "object" }, "name": { "type": "string" } }, "required": ["source"], "additionalProperties": false },
            }));
        }
        tools
    }

    fn call_tool(&self, session: &mut Session, params: &Value, notes: &mut Vec<Value>) -> Value {
        let name = params["name"].as_str().unwrap_or_default();
        let args = params.get("arguments").cloned().unwrap_or(json!({}));
        // A generic tool's arguments, checked by name against its own schema:
        // a mistyped key is refused, never silently ignored.
        if let Some(tool) = self.generic_tools().into_iter().find(|tool| tool["name"] == name)
            && let Some(unknown) = unknown_argument(&tool["inputSchema"], &args)
        {
            let known: Vec<String> = tool["inputSchema"]["properties"].as_object().map(|fields| fields.keys().cloned().collect()).unwrap_or_default();
            return tool_result(Err(Fault::bad_arguments(name, format!("there's no argument `{unknown}`; it takes: {}", known.join(", ")))));
        }
        let answered = match name {
            "actions" => Ok(self.actions(&args)),
            "describe" => self.describe(&args),
            "run" => {
                let op = args["name"].as_str().unwrap_or_default();
                self.call_op(op, args.get("args").cloned().unwrap_or(json!({})))
            }
            "batch" => self.batch(&args),
            "watch" => self.watch(&args),
            "tools" => self.switch_sets(session, &args, notes),
            "script" => match &self.scripts {
                Some(scripts) => scripts.run(
                    args["name"].as_str().unwrap_or("script"),
                    args["source"].as_str().unwrap_or_default(),
                    args.get("args").cloned().unwrap_or(json!({})),
                ),
                None => Err(Fault::unsupported("scripting")),
            },
            tool => match self.aliases.iter().find(|alias| alias.name == tool) {
                Some(alias) => {
                    let mut merged = alias.args.clone();
                    if let (Some(into), Some(from)) = (merged.as_object_mut(), args.as_object()) {
                        into.extend(from.clone());
                    }
                    let merged = if merged.is_null() { args } else { merged };
                    self.call_op(&alias.op, merged)
                }
                None => match self.op_of_tool(tool) {
                    Some(op) => self.call_op(&op, args),
                    None => Err(Fault::new(Class::NotFound, format!("there's no tool {tool}")).with_see(["actions"])),
                },
            },
        };
        tool_result(answered)
    }

    /// The op a generated tool's name stands for.
    fn op_of_tool(&self, tool: &str) -> Option<String> {
        self.surface
            .ops()
            .iter()
            .find(|op| tool_name(&op.name) == tool)
            .map(|op| op.name.clone())
    }

    /// Call `op` (an op's name, or its tool's: `notes_add` is `notes.add`,
    /// so `run` and `batch` take either), its arguments checked by name
    /// against its schema first.
    pub fn call_op(&self, op: &str, args: Value) -> Result<Value, Fault> {
        let found = match self.surface.op(op) {
            Ok(found) => found,
            Err(fault) => match self.op_of_tool(op) {
                Some(named) => self.surface.op(&named)?,
                None if GENERIC_TOOLS.contains(&op) || op == "script" => {
                    return Err(Fault::new(Class::NotFound, format!("`{op}` is a tool of its own, not an op: call the `{op}` tool directly (run and batch take ops: `actions` lists them)")).with_see([op]));
                }
                None => return Err(fault),
            },
        };
        if let Some(why) = &found.unavailable {
            return Err(Fault::new(Class::Unavailable, format!("{}: {why}", found.name)));
        }
        if let Some(unknown) = unknown_argument(&found.input, &args) {
            return Err(Fault::bad_arguments(&found.name, format!("there's no argument `{unknown}`")));
        }
        let name = found.name.clone();
        self.surface.call(&name, args)
    }

    fn actions(&self, args: &Value) -> Value {
        let effect = match args["effect"].as_str() {
            Some("reads") => Some(Effect::Reads),
            Some("changes") => Some(Effect::Changes),
            Some("destroys") => Some(Effect::Destroys),
            _ => None,
        };
        let found = search(self.surface.ops(), args["like"].as_str(), args["module"].as_str(), effect);
        let items: Vec<Value> = found
            .iter()
            .map(|op| {
                let mut item = json!({ "name": op.name, "summary": op.summary, "effect": op.effect });
                if let Some(why) = &op.unavailable {
                    item["unavailable"] = json!(why);
                }
                item
            })
            .collect();
        json!({ "count": items.len(), "items": items })
    }

    fn describe(&self, args: &Value) -> Result<Value, Fault> {
        let op = self.surface.op(args["name"].as_str().unwrap_or_default())?;
        Ok(json!({
            "name": op.name,
            "tool": tool_name(&op.name),
            "summary": op.summary,
            "description": op.description,
            "effect": op.effect,
            "input": op.input,
            "output": op.output,
            "unavailable": op.unavailable,
        }))
    }

    fn batch(&self, args: &Value) -> Result<Value, Fault> {
        let calls = args["calls"].as_array().cloned().unwrap_or_default();
        if calls.is_empty() || calls.len() > MAX_BATCH {
            return Err(Fault::new(Class::Limit, format!("a batch holds 1 to {MAX_BATCH} calls, not {}", calls.len())));
        }
        let label = args["label"].as_str().unwrap_or("Agent: batch").to_owned();
        let surface: &dyn Surface = &*self.surface;
        grouped(surface, &label, || {
            let mut answers = Vec::new();
            for (step, call) in calls.iter().enumerate() {
                let name = call["name"].as_str().unwrap_or_default();
                match self.call_op(name, call.get("args").cloned().unwrap_or(json!({}))) {
                    Ok(answer) => answers.push(answer),
                    Err(mut fault) => {
                        fault.message = format!("step {step} ({name}): {}", fault.message);
                        fault.detail = json!({ "step": step, "error": fault.detail });
                        return Err(fault);
                    }
                }
            }
            Ok(json!({ "answers": answers }))
        })
    }

    fn watch(&self, args: &Value) -> Result<Value, Fault> {
        let name = args["name"].as_str().unwrap_or_default();
        let max = args["max"].as_u64().unwrap_or(20).clamp(1, 1000) as usize;
        let within = Duration::from_millis(args["within_ms"].as_u64().unwrap_or(1000).min(60_000));
        let mut subscription = self.surface.subscribe(name, args.get("args").cloned().unwrap_or(json!({})))?;
        let until = Instant::now() + within;
        let mut events = Vec::new();
        let mut ended = false;
        while events.len() < max {
            let left = until.saturating_duration_since(Instant::now());
            match subscription.next_within(left) {
                Next::Event(event) => events.push(event),
                Next::Quiet => break,
                Next::Ended => {
                    ended = true;
                    break;
                }
            }
        }
        Ok(json!({ "events": events, "ended": ended }))
    }

    fn switch_sets(&self, session: &mut Session, args: &Value, notes: &mut Vec<Value>) -> Result<Value, Fault> {
        let asked: Vec<String> = args["sets"]
            .as_array()
            .map(|sets| sets.iter().filter_map(|set| set.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        if let Some(unknown) = asked.iter().find(|name| *name != "aliases" && !self.sets.iter().any(|set| set.name == **name)) {
            return Err(Fault::bad_arguments("tools", format!("there's no tool set {unknown}"))
                .with_see(self.sets.iter().map(|set| set.name.clone())));
        }
        session.sets = Some(asked.clone());
        notes.push(json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }));
        Ok(json!({ "sets": asked, "tools": self.tools(session).len() }))
    }

    fn resources(&self) -> Vec<Value> {
        let mut resources = vec![json!({
            "uri": format!("{}://ops", self.scheme),
            "name": "ops",
            "description": format!("Every operation {} has: name, summary, effect.", self.name),
            "mimeType": "application/json",
        })];
        for op in self.reads().filter(|op| takes_nothing(&op.input)) {
            resources.push(json!({
                "uri": format!("{}://{}", self.scheme, op.name),
                "name": op.name,
                "description": op.summary,
                "mimeType": "application/json",
            }));
        }
        resources
    }

    fn templates(&self) -> Vec<Value> {
        self.reads()
            .filter_map(|op| {
                let fields = properties(&op.input);
                (!takes_nothing(&op.input)).then(|| {
                    json!({
                        "uriTemplate": format!("{}://{}{{?{}}}", self.scheme, op.name, fields.join(",")),
                        "name": op.name,
                        "description": op.summary,
                        "mimeType": "application/json",
                    })
                })
            })
            .collect()
    }

    fn reads(&self) -> impl Iterator<Item = &Op> {
        self.surface.ops().iter().filter(|op| op.effect == Effect::Reads && op.is_available())
    }

    fn read_resource(&self, params: &Value) -> Result<Value, Value> {
        let uri = params["uri"].as_str().unwrap_or_default();
        let prefix = format!("{}://", self.scheme);
        let Some(rest) = uri.strip_prefix(&prefix) else {
            return Err(rpc_error(-32002, &format!("there's no resource {uri}")));
        };
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        let contents = if path == "ops" {
            Ok(self.actions(&json!({}))["items"].clone())
        } else {
            match self.reads().find(|op| op.name == path) {
                Some(op) => self.surface.call(&op.name.clone(), query_args(query)),
                None => return Err(rpc_error(-32002, &format!("there's no resource {uri}"))),
            }
        };
        match contents {
            Ok(value) => Ok(json!({ "contents": [{ "uri": uri, "mimeType": "application/json", "text": value.to_string() }] })),
            Err(fault) => Err(json!({ "code": -32603, "message": fault.to_string(), "data": fault })),
        }
    }

    fn get_prompt(&self, params: &Value) -> Result<Value, Value> {
        let name = params["name"].as_str().unwrap_or_default();
        let Some(prompt) = self.prompts.iter().find(|prompt| prompt.name == name) else {
            return Err(rpc_error(-32602, &format!("there's no prompt {name}")));
        };
        let mut text = prompt.text.clone();
        for (argument, _, required) in &prompt.arguments {
            match params["arguments"][argument].as_str() {
                Some(value) => text = text.replace(&format!("{{{{{argument}}}}}"), value),
                None if *required => return Err(rpc_error(-32602, &format!("the prompt {name} needs `{argument}`"))),
                None => text = text.replace(&format!("{{{{{argument}}}}}"), ""),
            }
        }
        Ok(json!({ "description": prompt.description, "messages": [{ "role": "user", "content": { "type": "text", "text": text } }] }))
    }

    /// Serve newline JSON from `input` to `output` until `input` ends:
    /// what a client that starts this as a process speaks. Lines that
    /// aren't JSON are answered with a parse error.
    pub fn serve_stdio(&self, input: impl BufRead, mut output: impl Write, session: &mut Session) -> io::Result<()> {
        for line in input.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let replies = match serde_json::from_str::<Value>(&line) {
                Ok(Value::Array(batch)) => batch.into_iter().flat_map(|message| self.handle(session, message)).collect(),
                Ok(message) => self.handle(session, message),
                Err(why) => vec![json!({ "jsonrpc": "2.0", "id": null, "error": rpc_error(-32700, &why.to_string()) })],
            };
            for reply in replies {
                writeln!(output, "{reply}")?;
            }
            output.flush()?;
        }
        Ok(())
    }

    /// Streamable HTTP: the reply to one request at the MCP endpoint.
    pub fn handle_http(&self, request: HttpRequest) -> HttpReply {
        if let Some(origin) = request.header("origin")
            && !is_local_origin(origin)
        {
            return HttpReply::status(403, "requests from a web page are refused");
        }
        if let Some(token) = &self.token {
            let expected = format!("Bearer {token}");
            if request.header("authorization") != Some(expected.as_str()) {
                return HttpReply::status(401, "a bearer token is needed");
            }
        }
        match request.method.as_str() {
            "POST" => {}
            "DELETE" => {
                if let Some(id) = request.header("mcp-session-id") {
                    self.sessions.lock().unwrap_or_else(PoisonError::into_inner).remove(id);
                }
                return HttpReply::status(200, "");
            }
            // No server-initiated stream: every answer goes with its request.
            _ => return HttpReply::status(405, "POST a JSON-RPC message"),
        }
        let message: Value = match serde_json::from_slice(&request.body) {
            Ok(message) => message,
            Err(why) => return HttpReply::json(400, &json!({ "jsonrpc": "2.0", "id": null, "error": rpc_error(-32700, &why.to_string()) }), None),
        };
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let initializing = message["method"] == "initialize";
        let id = match (request.header("mcp-session-id"), initializing) {
            (_, true) => new_session_id(sessions.len()),
            (Some(id), false) if sessions.contains_key(id) => id.to_owned(),
            (Some(_), false) => return HttpReply::status(404, "that session has ended: initialize again"),
            (None, false) => return HttpReply::status(400, "a request names its session (Mcp-Session-Id)"),
        };
        let session = sessions.entry(id.clone()).or_default();
        let mut replies = self.handle(session, message);
        drop(sessions);
        // Notifications have no stream to go on over plain JSON: dropped.
        replies.truncate(1);
        match replies.pop() {
            Some(reply) => HttpReply::json(200, &reply, Some(id)),
            None => HttpReply::status(202, ""),
        }
    }
}

/// A tool's name for an op: `.` as `_` (tool names allow `[A-Za-z0-9_-]`).
pub fn tool_name(op: &str) -> String {
    op.replace('.', "_")
}

fn op_tool(op: &Op) -> Value {
    let mut tool = json!({
        "name": tool_name(&op.name),
        "title": op.name,
        "description": op.description,
        "inputSchema": op.input,
        "annotations": {
            "readOnlyHint": op.effect == Effect::Reads,
            "destructiveHint": op.effect == Effect::Destroys,
        },
    });
    if let Some(output) = &op.output {
        tool["outputSchema"] = output.clone();
    }
    tool
}

/// A call's answer as a tool result: its JSON as text and, as structured
/// content, itself (an object) or `{"result": it}`; a fault as `isError`.
fn tool_result(answered: Result<Value, Fault>) -> Value {
    match answered {
        Ok(mut answer) => {
            let images: Vec<Value> = answer
                .as_object_mut()
                .and_then(|fields| fields.remove(IMAGES))
                .and_then(|images| images.as_array().cloned())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|image| Some(json!({ "type": "image", "data": image["data"].as_str()?, "mimeType": image["mimeType"].as_str().unwrap_or("image/png") })))
                .collect();
            let structured = if answer.is_object() { answer.clone() } else { json!({ "result": answer }) };
            let text = if answer.is_null() { "done".to_owned() } else { answer.to_string() };
            let content: Vec<Value> = std::iter::once(json!({ "type": "text", "text": text })).chain(images).collect();
            json!({ "content": content, "structuredContent": structured, "isError": false })
        }
        Err(fault) => {
            let mut text = fault.message.clone();
            if !fault.see.is_empty() {
                text.push_str(&format!("\nsee: {}", fault.see.join(", ")));
            }
            json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": serde_json::to_value(&fault).unwrap_or(Value::Null),
                "isError": true,
            })
        }
    }
}

fn prompt_listing(prompt: &Prompt) -> Value {
    json!({
        "name": prompt.name,
        "description": prompt.description,
        "arguments": prompt.arguments.iter().map(|(name, description, required)| json!({ "name": name, "description": description, "required": required })).collect::<Vec<_>>(),
    })
}

fn rpc_error(code: i64, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

/// The first argument `args` has that `schema` doesn't, when the schema
/// says which it takes (an object with `properties` and nothing that could
/// add more: no `additionalProperties: true`, no `oneOf`/`anyOf`/`allOf`).
pub fn unknown_argument(schema: &Value, args: &Value) -> Option<String> {
    let fields = args.as_object()?;
    let known = schema.get("properties")?.as_object()?;
    let open = schema.get("additionalProperties").is_some_and(|more| more != &Value::Bool(false))
        || ["oneOf", "anyOf", "allOf", "$ref"].iter().any(|key| schema.get(*key).is_some());
    if open {
        return None;
    }
    fields.keys().find(|key| !known.contains_key(*key)).cloned()
}

/// Whether an op's input takes no arguments at all: no fields, and nothing
/// that could add some (`$ref`, `oneOf`, `anyOf`, `allOf`). Only such a read
/// is a resource; one that takes any (even all optional) is a template, so a
/// resource read never misses an argument its op needs.
fn takes_nothing(schema: &Value) -> bool {
    schema["properties"].as_object().is_none_or(serde_json::Map::is_empty) && ["oneOf", "anyOf", "allOf", "$ref"].iter().all(|key| schema.get(*key).is_none())
}

fn properties(schema: &Value) -> Vec<String> {
    schema["properties"].as_object().map(|fields| fields.keys().cloned().collect()).unwrap_or_default()
}

/// `a=1&b=x` as arguments: each value JSON where it reads as JSON, else text.
fn query_args(query: &str) -> Value {
    let mut args = serde_json::Map::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value);
        args.insert(percent_decode(key), serde_json::from_str(&value).unwrap_or(Value::String(value)));
    }
    Value::Object(args)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' if at + 3 <= bytes.len() => {
                let hex = std::str::from_utf8(&bytes[at + 1..at + 3]).ok().and_then(|hex| u8::from_str_radix(hex, 16).ok());
                match hex {
                    Some(byte) => {
                        out.push(byte);
                        at += 3;
                        continue;
                    }
                    None => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            byte => out.push(byte),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_local_origin(origin: &str) -> bool {
    let host = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let host = host.split('/').next().unwrap_or_default();
    let host = host.rsplit_once(':').filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit())).map_or(host, |(host, _)| host);
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

fn new_session_id(salt: usize) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_nanos());
    format!("{nanos:x}-{salt:x}-{:x}", std::process::id())
}

/// One HTTP request, as the app's listener hands it over.
#[derive(Debug, Clone, Default)]
pub struct HttpRequest {
    pub method: String,
    /// Header names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }
}

/// What to answer it with.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpReply {
    fn status(status: u16, text: &str) -> HttpReply {
        HttpReply {
            status,
            headers: vec![("content-type".into(), "text/plain; charset=utf-8".into())],
            body: text.as_bytes().to_vec(),
        }
    }

    fn json(status: u16, body: &Value, session: Option<String>) -> HttpReply {
        let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
        if let Some(session) = session {
            headers.push(("mcp-session-id".into(), session));
        }
        HttpReply {
            status,
            headers,
            body: body.to_string().into_bytes(),
        }
    }
}

#[cfg(test)]
mod tests;
