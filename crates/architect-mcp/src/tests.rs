use std::sync::Arc;

use architect_surface::{Fault, Surface, Value, testing::Notes};
use serde_json::json;

use crate::{Alias, HttpRequest, Prompt, Scripts, Server, Session, ToolSet};

fn server() -> (Server, Arc<Notes>) {
    let notes = Arc::new(Notes::new());
    let server = Server::new("Notes", "0.1", notes.clone())
        .with_sets(vec![ToolSet::new("notes", "Adding and listing notes.", ["notes"]), ToolSet::new("undo", "Undo.", ["history.undo"])])
        .with_default_sets(["notes"])
        .with_aliases(vec![Alias { name: "note_add".into(), op: "notes.add".into(), args: json!({}) }])
        .with_prompts(vec![Prompt {
            name: "tidy".into(),
            description: "Tidy the notes.".into(),
            arguments: vec![("keep".into(), "How many to keep.".into(), true)],
            text: "Remove all but {{keep}} notes.".into(),
        }]);
    (server, notes)
}

fn ask(server: &Server, session: &mut Session, method: &str, params: Value) -> Value {
    let mut replies = server.handle(session, json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }));
    replies.remove(0)
}

fn call(server: &Server, session: &mut Session, tool: &str, args: Value) -> Value {
    ask(server, session, "tools/call", json!({ "name": tool, "arguments": args }))["result"].clone()
}

fn names(tools: &Value) -> Vec<String> {
    tools["result"]["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn initialize_answers_a_version_it_speaks_and_its_capabilities() {
    let (server, _) = server();
    let mut session = Session::default();
    let reply = ask(&server, &mut session, "initialize", json!({ "protocolVersion": "2025-03-26", "clientInfo": { "name": "t" } }));
    assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(reply["result"]["capabilities"]["tools"]["listChanged"], true);
    let reply = ask(&server, &mut session, "initialize", json!({ "protocolVersion": "1999-01-01" }));
    assert_eq!(reply["result"]["protocolVersion"], crate::PROTOCOL_VERSIONS[0]);
    assert!(server.handle(&mut session, json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).is_empty());
    let reply = ask(&server, &mut session, "nope/nothing", json!({}));
    assert_eq!(reply["error"]["code"], -32601);
}

#[test]
fn the_default_set_is_the_generic_tools_and_its_ops_and_switching_says_the_list_changed() {
    let (server, _) = server();
    let mut session = Session::default();
    let tools = ask(&server, &mut session, "tools/list", json!({}));
    assert_eq!(names(&tools), ["actions", "describe", "run", "batch", "watch", "tools", "notes_add", "notes_remove", "notes_list", "notes_count"]);
    let tool = &tools["result"]["tools"][7];
    assert_eq!((tool["annotations"]["destructiveHint"].clone(), tool["title"].clone()), (json!(true), json!("notes.remove")));
    let replies = server.handle(&mut session, json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "tools", "arguments": { "sets": ["undo", "aliases"] } } }));
    assert_eq!(replies[1]["method"], "notifications/tools/list_changed");
    let tools = ask(&server, &mut session, "tools/list", json!({}));
    assert_eq!(names(&tools)[6..], ["history_undo", "note_add"]);
    let refused = call(&server, &mut session, "tools", json!({ "sets": ["nope"] }));
    assert_eq!(refused["isError"], true);
}

#[test]
fn every_op_is_reachable_as_a_tool_in_the_set_all_and_by_run() {
    let (server, notes) = server();
    let mut session = Session::with_sets(["all"]);
    let tools = names(&ask(&server, &mut session, "tools/list", json!({})));
    for op in notes.ops() {
        assert!(tools.contains(&crate::tool_name(&op.name)), "{} is a tool", op.name);
    }
    assert_eq!(call(&server, &mut session, "notes_add", json!({ "text": "a" }))["structuredContent"], json!({ "result": 0 }));
    assert_eq!(call(&server, &mut session, "run", json!({ "name": "count" }))["structuredContent"], json!({ "result": 1 }));
    assert_eq!(call(&server, &mut session, "note_add", json!({ "text": "b" }))["isError"], false);
}

#[test]
fn a_refusal_is_structured_and_says_what_to_read() {
    let (server, _) = server();
    let mut session = Session::default();
    let refused = call(&server, &mut session, "notes_remove", json!({ "id": 3 }));
    assert_eq!(refused["isError"], true);
    assert_eq!(refused["structuredContent"]["class"], "refused");
    assert_eq!(refused["structuredContent"]["detail"]["error"], "no_such_note");
    assert!(refused["content"][0]["text"].as_str().unwrap().contains("see: notes.list"));
    let unknown = call(&server, &mut session, "notes_add", json!({ "text": "a", "colour": "red" }));
    assert_eq!(unknown["structuredContent"]["class"], "bad_call");
    assert!(unknown["content"][0]["text"].as_str().unwrap().contains("`colour`"));
    let nothing = call(&server, &mut session, "run", json!({ "name": "notes.ad" }));
    assert_eq!(nothing["structuredContent"]["class"], "not_found");
}

#[test]
fn a_batch_is_one_undo_step_and_a_refused_one_names_its_step_and_leaves_nothing() {
    let (server, notes) = server();
    let mut session = Session::default();
    let done = call(&server, &mut session, "batch", json!({ "calls": [{ "name": "add", "args": { "text": "a" } }, { "name": "add", "args": { "text": "b" } }] }));
    assert_eq!(done["structuredContent"]["answers"], json!([0, 1]));
    assert_eq!(notes.steps(), 1);
    // A tool's name is as good as its op's.
    let by_tool = call(&server, &mut session, "batch", json!({ "calls": [{ "name": "notes_add", "args": { "text": "t" } }] }));
    assert_eq!(by_tool["isError"], false, "{by_tool}");
    assert_eq!(call(&server, &mut session, "run", json!({ "name": "notes_count" }))["isError"], false);
    let generic = call(&server, &mut session, "run", json!({ "name": "actions" }));
    assert!(generic["structuredContent"]["message"].as_str().unwrap_or_default().contains("is a tool of its own"), "{generic}");
    let refused = call(&server, &mut session, "batch", json!({ "calls": [{ "name": "add", "args": { "text": "c" } }, { "name": "remove", "args": { "id": 9 } }] }));
    assert_eq!(refused["structuredContent"]["detail"]["step"], 1);
    assert_eq!(notes.texts(), ["a", "b", "t"]);
}

#[test]
fn search_and_describe_answer_from_the_ops() {
    let (server, _) = server();
    let mut session = Session::default();
    let found = call(&server, &mut session, "actions", json!({ "effect": "destroys" }));
    assert_eq!(found["structuredContent"]["items"][0]["name"], "notes.remove");
    let described = call(&server, &mut session, "describe", json!({ "name": "notes.add" }));
    assert_eq!(described["structuredContent"]["input"]["required"], json!(["text"]));
}

#[test]
fn reads_with_no_arguments_are_resources_and_one_reads_as_its_op_answers() {
    let (server, notes) = server();
    let mut session = Session::default();
    notes.call("notes.add", json!({ "text": "a" })).unwrap();
    let listed = ask(&server, &mut session, "resources/list", json!({}));
    let uris: Vec<&str> = listed["result"]["resources"].as_array().unwrap().iter().map(|r| r["uri"].as_str().unwrap()).collect();
    assert_eq!(uris, ["notes://ops", "notes://notes.list", "notes://notes.count"]);
    assert!(crate::takes_nothing(&json!({ "type": "object", "properties": {} })));
    assert!(!crate::takes_nothing(&json!({ "type": "object", "properties": { "at": { "type": "number" } } })), "an optional argument is still an argument");
    assert!(!crate::takes_nothing(&json!({ "type": "object", "allOf": [{ "$ref": "#/$defs/Ask" }] })));
    let read = ask(&server, &mut session, "resources/read", json!({ "uri": "notes://notes.list" }));
    let text = read["result"]["contents"][0]["text"].as_str().unwrap();
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), notes.call("notes.list", json!({})).unwrap());
    assert_eq!(ask(&server, &mut session, "resources/read", json!({ "uri": "notes://nothing" }))["error"]["code"], -32002);
}

#[test]
fn a_prompt_lists_its_arguments_and_renders_with_them() {
    let (server, _) = server();
    let mut session = Session::default();
    let listed = ask(&server, &mut session, "prompts/list", json!({}));
    assert_eq!(listed["result"]["prompts"][0]["arguments"][0]["name"], "keep");
    let got = ask(&server, &mut session, "prompts/get", json!({ "name": "tidy", "arguments": { "keep": "3" } }));
    assert_eq!(got["result"]["messages"][0]["content"]["text"], "Remove all but 3 notes.");
    assert!(ask(&server, &mut session, "prompts/get", json!({ "name": "tidy" }))["error"].is_object());
}

#[test]
fn watch_gathers_the_events_of_a_subscription() {
    let (server, notes) = server();
    let mut session = Session::default();
    let server = Arc::new(server);
    let watching = {
        let server = server.clone();
        std::thread::spawn(move || call(&server, &mut Session::default(), "watch", json!({ "name": "notes.added", "max": 2, "within_ms": 5000 })))
    };
    // Add until the watcher has had two (it may subscribe after the first add).
    let mut added = 0;
    while !watching.is_finished() && added < 1000 {
        notes.call("notes.add", json!({ "text": "x" })).unwrap();
        added += 1;
        std::thread::yield_now();
    }
    let seen = watching.join().unwrap();
    assert_eq!(seen["structuredContent"]["events"].as_array().unwrap().len(), 2);
    assert_eq!(call(&server, &mut session, "watch", json!({ "name": "notes.count" }))["isError"], true);
}

#[test]
fn stdio_answers_each_line_and_a_line_that_is_not_json_with_a_parse_error() {
    let (server, _) = server();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\nnot json\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"notes_add","arguments":{"text":"a"}}}"#,
        "\n"
    );
    let mut output = Vec::new();
    server.serve_stdio(input.as_bytes(), &mut output, &mut Session::default()).unwrap();
    let lines: Vec<Value> = String::from_utf8(output).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[1]["error"]["code"], -32700);
    assert_eq!(lines[2]["result"]["isError"], false);
}

#[test]
fn http_refuses_a_web_page_and_a_missing_token_and_keeps_sessions() {
    let (server, _) = server();
    let server = server.with_token("secret");
    let post = |headers: Vec<(&str, &str)>, body: Value| {
        server.handle_http(HttpRequest {
            method: "POST".into(),
            headers: headers.into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect(),
            body: body.to_string().into_bytes(),
        })
    };
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} });
    assert_eq!(post(vec![("authorization", "Bearer secret"), ("origin", "https://evil.example")], init.clone()).status, 403);
    assert_eq!(post(vec![], init.clone()).status, 401);
    let opened = post(vec![("authorization", "Bearer secret"), ("origin", "http://localhost:3000")], init);
    assert_eq!(opened.status, 200);
    let id = opened.headers.iter().find(|(k, _)| k == "mcp-session-id").unwrap().1.clone();
    let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    assert_eq!(post(vec![("authorization", "Bearer secret")], list.clone()).status, 400);
    assert_eq!(post(vec![("authorization", "Bearer secret"), ("mcp-session-id", "gone")], list.clone()).status, 404);
    let listed = post(vec![("authorization", "Bearer secret"), ("mcp-session-id", &id)], list);
    assert_eq!(listed.status, 200);
}

#[test]
fn the_script_tool_is_there_only_with_a_runner_and_runs_through_it() {
    struct Echo;
    impl Scripts for Echo {
        fn run(&self, name: &str, source: &str, args: Value) -> Result<Value, Fault> {
            Ok(json!({ "name": name, "source": source, "args": args }))
        }
    }
    let (server, _) = server();
    let mut session = Session::default();
    assert!(!names(&ask(&server, &mut session, "tools/list", json!({}))).contains(&"script".to_owned()));
    let server = server.with_scripts(Arc::new(Echo));
    assert!(names(&ask(&server, &mut session, "tools/list", json!({}))).contains(&"script".to_owned()));
    let ran = call(&server, &mut session, "script", json!({ "source": "return 1" }));
    assert_eq!(ran["structuredContent"]["source"], "return 1");
}

#[test]
fn resource_templates_carry_query_arguments() {
    assert_eq!(crate::query_args("id=3&text=a%20b+c"), json!({ "id": 3, "text": "a b c" }));
}

#[test]
fn an_answer_s_pictures_are_image_content_and_not_in_its_text() {
    let result = crate::tool_result(Ok(json!({ "width": 2, "_images": [{ "data": "iVBOR", "mimeType": "image/png" }] })));
    assert_eq!(result["content"][1], json!({ "type": "image", "data": "iVBOR", "mimeType": "image/png" }));
    assert_eq!(result["structuredContent"], json!({ "width": 2 }));
    assert!(!result["content"][0]["text"].as_str().unwrap().contains("iVBOR"));
}

#[test]
fn a_generic_tool_refuses_an_argument_it_does_not_take() {
    let (server, _) = server();
    let mut session = Session::default();
    let refused = call(&server, &mut session, "actions", json!({ "query": "note" }));
    assert_eq!(refused["isError"], true);
    assert!(refused["content"][0]["text"].as_str().unwrap().contains("`query`; it takes: "), "{refused}");
    assert_eq!(call(&server, &mut session, "actions", json!({ "like": "note" }))["isError"], false);
}
