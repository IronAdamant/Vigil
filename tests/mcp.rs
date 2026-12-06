//! The MCP server answers the protocol and its tools check their arguments.

use vigil::json::{parse, Value};
use vigil::mcp::{handle, server};

fn ask(line: &str) -> Value {
    parse(&handle(&server(), line.as_bytes()).expect("a reply")).unwrap()
}

#[test]
fn lists_the_eight_tools() {
    let r = ask(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
    let tools = r
        .get("result")
        .unwrap()
        .get("tools")
        .unwrap()
        .as_array()
        .unwrap();
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t.get("name").unwrap().as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "vigil_list",
            "vigil_stale",
            "vigil_show",
            "vigil_expect",
            "vigil_keep",
            "vigil_snooze",
            "vigil_release",
            "vigil_kill"
        ]
    );
    assert!(!names.contains(&"vigil_watch"), "watch is not a tool");
}

#[test]
fn initialize_names_vigil() {
    let r = ask(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
    );
    let info = r.get("result").unwrap().get("serverInfo").unwrap();
    assert_eq!(info.get("name").unwrap().as_str(), Some("vigil"));
}

#[test]
fn bad_arguments_are_tool_errors() {
    for (args, want) in [
        (
            r#"{"name":"vigil_kill","arguments":{}}"#,
            "vigil_kill needs id",
        ),
        (
            r#"{"name":"vigil_kill","arguments":{"id":"x","force":true}}"#,
            "unknown argument",
        ),
        (
            r#"{"name":"vigil_expect","arguments":{"id":7,"duration":"5m"}}"#,
            "id must be a string",
        ),
        (
            r#"{"name":"vigil_show","arguments":{"id":"../etc"}}"#,
            "not a group id",
        ),
    ] {
        let r = ask(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{args}}}"#
        ));
        let res = r.get("result").unwrap();
        assert_eq!(res.get("isError").unwrap().as_bool(), Some(true), "{args}");
        let text = res.get("content").unwrap().as_array().unwrap()[0]
            .get("text")
            .unwrap()
            .as_str()
            .unwrap();
        assert!(text.contains(want), "{args}: {text}");
    }
}
