use std::{sync::Arc, time::Duration};

use architect_surface::{Class, Surface, testing::Notes};
use serde_json::json;

use crate::{Cancel, Kind, Limits, Runtime};

fn runtime() -> (Runtime, Arc<Notes>) {
    let notes = Arc::new(Notes::new());
    (Runtime::new("app", notes.clone()), notes)
}

#[test]
fn a_script_calls_ops_as_module_functions_and_gets_lua_values_back() {
    let (runtime, notes) = runtime();
    let report = runtime
        .run(
            "add.luau",
            r#"
            for _, text in ipairs(args.texts) do notes.add{ text = text } end
            local listed = notes.list()
            print("added", #listed)
            return { count = notes.count(), first = listed[1].text, also = app.notes.count(), via = call("count") }
            "#,
            json!({ "texts": ["a", "b", "c"] }),
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(report.value, json!({ "count": 3, "first": "a", "also": 3, "via": 3 }));
    assert_eq!(report.printed, ["added\t3"]);
    assert_eq!(notes.texts(), ["a", "b", "c"]);
}

#[test]
fn a_run_is_one_undo_step() {
    let (runtime, notes) = runtime();
    runtime.run("two.luau", "notes.add{text='a'} notes.add{text='b'}", json!({}), &Cancel::new()).unwrap();
    assert_eq!(notes.steps(), 1);
    notes.call("history.undo", json!({})).unwrap();
    assert!(notes.texts().is_empty());
}

#[test]
fn an_uncaught_refusal_stops_the_run_at_its_line_and_takes_back_what_it_did() {
    let (runtime, notes) = runtime();
    let error = runtime
        .run("bad.luau", "notes.add{text='a'}\nprint('before')\nnotes.remove{id = 99}\nnotes.add{text='never'}", json!({}), &Cancel::new())
        .unwrap_err();
    assert_eq!((error.kind, error.line), (Kind::Call, Some(3)));
    assert_eq!(error.fault.as_ref().unwrap().detail["error"], "no_such_note");
    assert_eq!(error.printed, ["before"]);
    assert!(notes.texts().is_empty(), "the failed run is taken back whole");
    assert_eq!(error.to_fault().class, Class::Refused);
}

#[test]
fn pcall_catches_a_refusal_as_a_table() {
    let (runtime, _) = runtime();
    let report = runtime
        .run(
            "caught.luau",
            "local ok, err = pcall(notes.remove, { id = 7 })\nreturn { ok = ok, class = err.class, error = err.detail.error, line = err.line, see = err.see[1] }",
            json!({}),
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(report.value, json!({ "ok": false, "class": "refused", "error": "no_such_note", "line": 1, "see": "notes.list" }));
}

#[test]
fn a_luau_error_and_a_syntax_error_say_their_line() {
    let (runtime, _) = runtime();
    let error = runtime.run("oops.luau", "local x = 1\nlocal y = nil\nreturn y.field", json!({}), &Cancel::new()).unwrap_err();
    assert_eq!((error.kind, error.line), (Kind::Runtime, Some(3)));
    let error = runtime.run("syntax.luau", "local x = \nreturn (", json!({}), &Cancel::new()).unwrap_err();
    assert_eq!(error.kind, Kind::Syntax);
    assert!(error.line.is_some(), "{error}");
}

#[test]
fn a_runaway_loop_is_stopped_by_the_step_budget_even_inside_pcall() {
    let (runtime, notes) = runtime();
    let runtime = runtime.with_limits(Limits { steps: 100_000, ..Limits::default() });
    let error = runtime
        .run("loop.luau", "notes.add{text='a'}\nwhile true do pcall(function() while true do end end) end", json!({}), &Cancel::new())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Limit);
    assert!(notes.texts().is_empty());
}

#[test]
fn the_time_budget_stops_a_slow_run() {
    let (runtime, _) = runtime();
    let runtime = runtime.with_limits(Limits { time: Duration::from_millis(50), steps: u64::MAX, ..Limits::default() });
    let error = runtime.run("slow.luau", "while true do end", json!({}), &Cancel::new()).unwrap_err();
    assert_eq!(error.kind, Kind::Limit);
    assert!(error.message.contains("longer than"), "{error}");
}

#[test]
fn the_memory_budget_stops_a_run_that_grows() {
    let (runtime, _) = runtime();
    let runtime = runtime.with_limits(Limits { memory: 4 * 1024 * 1024, ..Limits::default() });
    let error = runtime
        .run("grow.luau", "local t = {}\nfor i = 1, 10000000 do t[i] = string.rep('x', 64) .. i end", json!({}), &Cancel::new())
        .unwrap_err();
    assert_eq!(error.kind, Kind::Limit);
}

#[test]
fn cancel_stops_a_run_from_another_thread() {
    let (runtime, _) = runtime();
    let cancel = Cancel::new();
    let stopper = {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            cancel.cancel();
        })
    };
    let error = runtime.run("forever.luau", "while true do end", json!({}), &cancel).unwrap_err();
    stopper.join().unwrap();
    assert_eq!(error.kind, Kind::Cancelled);
}

#[test]
fn the_sandbox_has_no_files_processes_or_loading_and_globals_are_read_only() {
    let (runtime, _) = runtime();
    let report = runtime
        .run(
            "sandbox.luau",
            "return { io = io == nil, require = require == nil, loadstring = loadstring == nil, execute = os.execute == nil, getenv = os.getenv == nil, clock = type(os.clock()) }",
            json!({}),
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(report.value, json!({ "io": true, "require": true, "loadstring": true, "execute": true, "getenv": true, "clock": "number" }));
    let error = runtime.run("write.luau", "notes.add = nil", json!({}), &Cancel::new()).unwrap_err();
    assert_eq!(error.kind, Kind::Runtime, "a module's table is read-only: {error}");
}

#[test]
fn watch_iterates_a_subscriptions_events() {
    let (runtime, notes) = runtime();
    let report = runtime
        .run(
            "watch.luau",
            "local next_added = watch('notes.added', nil, 10)\nnotes.add{text='a'}\nnotes.add{text='b'}\nlocal seen = {}\nfor id in next_added do table.insert(seen, id) end\nreturn seen",
            json!({}),
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(report.value, json!([0, 1]));
    assert_eq!(notes.texts().len(), 2);
}

#[test]
fn ops_and_describe_answer_from_the_surface() {
    let (runtime, _) = runtime();
    let report = runtime
        .run("look.luau", "local all = ops()\nreturn { n = #all, first = all[1].name, required = describe('add').input.required[1] }", json!({}), &Cancel::new())
        .unwrap();
    assert_eq!(report.value, json!({ "n": 5, "first": "notes.add", "required": "text" }));
}

#[test]
fn the_mcp_script_tool_runs_a_script_and_answers_a_fault_with_its_line() {
    use architect_mcp::Scripts;
    let (runtime, _) = runtime();
    let ran = Scripts::run(&runtime, "t", "print('hi') return notes.add{text='a'}", json!({})).unwrap();
    assert_eq!(ran, json!({ "value": 0, "printed": ["hi"], "calls": 1 }));
    let fault = Scripts::run(&runtime, "t", "\nnotes.remove{id=5}", json!({})).unwrap_err();
    assert_eq!((fault.class, fault.detail["line"].clone()), (Class::Refused, json!(2)));
}
