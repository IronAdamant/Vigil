//! Combined Suite #2 regression tests for `Vigil`:
//! - `C2-CB-1`: Oversized (`>4 MiB`) MCP lines preserve primitive top-level `"id"`
//!   (integer/string) in `-32600` responses while returning `"id": null` for
//!   non-primitive `id` (`{"obj":1}`, arrays, booleans, non-finite numbers) and
//!   non-JSON garbage, without breaking subsequent valid requests.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use vigil::json::{parse, Value};

const VIGIL_MCP: &str = env!("CARGO_BIN_EXE_vigil-mcp");

fn mcp_exchange(lines: &[&[u8]]) -> Vec<Value> {
    let mut child = Command::new(VIGIL_MCP)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn vigil-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let owned: Vec<Vec<u8>> = lines.iter().map(|l| l.to_vec()).collect();
    let writer = std::thread::spawn(move || {
        for chunk in owned {
            let _ = stdin.write_all(&chunk);
            let _ = stdin.flush();
        }
    });
    let mut replies = Vec::new();
    for line in BufReader::new(stdout).lines() {
        let line = line.expect("stdout line");
        if line.trim().is_empty() {
            continue;
        }
        replies.push(parse(&line).unwrap_or_else(|e| panic!("bad json ({e}): {line}")));
    }
    let _ = writer.join();
    let status = child.wait().expect("wait vigil-mcp");
    assert!(status.success(), "vigil-mcp exited non-zero: {status:?}");
    replies
}

fn err_code(v: &Value) -> Option<&str> {
    match v.get("error").and_then(|e| e.get("code")) {
        Some(Value::Number(n)) => Some(n.as_str()),
        _ => None,
    }
}

#[test]
fn c2_cb1_oversized_mcp_lines_echo_primitive_id_and_reject_non_primitive_id() {
    let pad = "A".repeat(vigil::mcp::MAX_LINE + 512);
    let oversized_int = format!(
        r#"{{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{{"name":"vigil_list","arguments":{{"session":"{pad}"}}}}}}"#
    );
    let oversized_str = format!(
        r#"{{"jsonrpc":"2.0","id":"req-vigil-7","method":"tools/call","params":{{"name":"vigil_list","arguments":{{"session":"{pad}"}}}}}}"#
    );
    let oversized_obj = format!(
        r#"{{"jsonrpc":"2.0","id":{{"obj":1}},"method":"tools/call","params":{{"name":"vigil_list","arguments":{{"session":"{pad}"}}}}}}"#
    );
    let oversized_arr = format!(
        r#"{{"jsonrpc":"2.0","id":[1,2],"method":"tools/call","params":{{"name":"vigil_list","arguments":{{"session":"{pad}"}}}}}}"#
    );
    let oversized_inf = format!(
        r#"{{"jsonrpc":"2.0","id":1e309,"method":"tools/call","params":{{"name":"vigil_list","arguments":{{"session":"{pad}"}}}}}}"#
    );
    let oversized_nested_only =
        format!(r#"{{"jsonrpc":"2.0","params":{{"nested":{{"id":999}},"blob":"{pad}"}}}}"#);
    let normal_bad_obj = r#"{"jsonrpc":"2.0","id":{"obj":1},"method":"tools/list","params":{}}"#;
    let ping = r#"{"jsonrpc":"2.0","id":11,"method":"ping"}"#;

    let lines: Vec<Vec<u8>> = [
        oversized_int.as_str(),
        oversized_str.as_str(),
        oversized_obj.as_str(),
        oversized_arr.as_str(),
        oversized_inf.as_str(),
        oversized_nested_only.as_str(),
        normal_bad_obj,
        ping,
    ]
    .iter()
    .map(|s| format!("{s}\n").into_bytes())
    .collect();
    let refs: Vec<&[u8]> = lines.iter().map(Vec::as_slice).collect();
    let replies = mcp_exchange(&refs);
    assert_eq!(replies.len(), 8, "replies={replies:?}");

    // Primitive integer id preserved on oversized line.
    assert_eq!(err_code(&replies[0]), Some("-32600"));
    assert_eq!(replies[0].get("id"), Some(&Value::Number("42".into())));

    // Primitive string id preserved on oversized line.
    assert_eq!(err_code(&replies[1]), Some("-32600"));
    assert_eq!(
        replies[1].get("id"),
        Some(&Value::String("req-vigil-7".into()))
    );

    // Non-primitive / non-finite / nested-only ids yield id: null on oversized lines.
    for idx in [2usize, 3, 4, 5] {
        assert_eq!(
            err_code(&replies[idx]),
            Some("-32600"),
            "{:?}",
            replies[idx]
        );
        assert_eq!(
            replies[idx].get("id"),
            Some(&Value::Null),
            "{:?}",
            replies[idx]
        );
    }

    // Normal request with object id continues to fail with -32600 + id: null.
    assert_eq!(err_code(&replies[6]), Some("-32600"));
    assert_eq!(replies[6].get("id"), Some(&Value::Null));

    // Stream remains synchronized and healthy for subsequent requests.
    assert_eq!(replies[7].get("id"), Some(&Value::Number("11".into())));
    assert!(replies[7].get("result").is_some());
}
