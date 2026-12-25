//! A stdio MCP server: newline-delimited JSON-RPC 2.0.
//!
//! Hostile input never crashes it. Invalid UTF-8, malformed or deeply nested
//! JSON, oversized lines, and batches each get a JSON-RPC error and the loop
//! carries on. Unknown methods are errors. A failed tool call sets `isError`.

use crate::json::{self, Value};
use crate::tools::{self, Tool};
use std::io::{BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Longest accepted input line, in bytes.
pub const MAX_LINE: usize = 4 * 1024 * 1024;

/// Maximum prefix bytes kept while draining an oversized MCP line so a primitive
/// top-level `"id"` can still be echoed in the `-32600` error reply (`C2-CB-1`).
const MAX_ID_PREFIX_BYTES: usize = 8 * 1024;

const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub struct Server {
    pub name: &'static str,
    pub version: &'static str,
    pub instructions: &'static str,
    pub tools: &'static [Tool],
    /// Tools that change nothing, sent with `readOnlyHint` in `tools/list`.
    pub read_only: &'static [&'static str],
}

pub const INSTRUCTIONS: &str = "Vigil watches the background processes agents start and tells the main agent when one needs a decision: an idle process an agent waits on, a wait that cannot complete, a leftover, a sub-agent that polls. It measures and reports; you decide. \
vigil_stale lists what needs a decision now, each with evidence (signals, last output, who waits, a narrower rerun hint). \
Decide each: vigil_expect (whole length from start, or +<duration> from now; asked again only if idle past it), vigil_keep, vigil_snooze, or vigil_kill (announced in its output, TERM then KILL, proven gone). \
Respawn with your own shell tool so the host tracks the new task. For check-ins while you wait, run `vigil watch --session <id>` in the background; it is not an MCP tool.";

/// The Vigil server.
pub fn server() -> Server {
    Server {
        name: "vigil",
        version: env!("CARGO_PKG_VERSION"),
        instructions: INSTRUCTIONS,
        tools: tools::TOOLS,
        read_only: tools::READ_ONLY,
    }
}

enum Next {
    Eof,
    Data(Vec<u8>),
    TooLong(Option<Value>),
}

/// Extract a primitive top-level `"id"` (string or finite number, NEVER an
/// object/array/bool/null) from a truncated JSON-RPC prefix without recursion.
fn extract_top_level_primitive_id(raw: &[u8]) -> Option<Value> {
    let b = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    let skip_ws = |i: &mut usize| {
        while matches!(b.get(*i), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            *i += 1;
        }
    };
    let scan_str = |mut i: usize| -> Option<usize> {
        if b.get(i) != Some(&b'"') {
            return None;
        }
        i += 1;
        while i < b.len() {
            match b[i] {
                b'"' => return Some(i + 1),
                b'\\' => i += 2,
                _ => i += 1,
            }
        }
        None
    };

    let mut i = 0usize;
    skip_ws(&mut i);
    if b.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        skip_ws(&mut i);
        if b.get(i) != Some(&b'"') {
            return None;
        }
        let key_end = scan_str(i)?;
        let key_raw = &b[i..key_end];
        let is_id_key = key_raw == b"\"id\""
            || (key_raw.len() <= 64
                && key_raw.contains(&b'\\')
                && std::str::from_utf8(key_raw)
                    .ok()
                    .and_then(|s| json::parse(s).ok())
                    .is_some_and(|v| matches!(v, Value::String(ref k) if k == "id")));
        i = key_end;
        skip_ws(&mut i);
        if b.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        skip_ws(&mut i);
        let first = *b.get(i)?;
        if is_id_key {
            if first == b'"' {
                let end = scan_str(i)?;
                let mut after = end;
                skip_ws(&mut after);
                if after < b.len() && !matches!(b[after], b',' | b'}') {
                    return None;
                }
                let s = std::str::from_utf8(&b[i..end]).ok()?;
                let val = json::parse(s).ok()?;
                return matches!(val, Value::String(_)).then_some(val);
            }
            if first == b'-' || first.is_ascii_digit() {
                let start = i;
                while i < b.len()
                    && (b[i].is_ascii_digit() || matches!(b[i], b'-' | b'+' | b'.' | b'e' | b'E'))
                {
                    i += 1;
                }
                if i >= b.len() || !matches!(b[i], b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}') {
                    return None;
                }
                let s = std::str::from_utf8(&b[start..i]).ok()?;
                let val = json::parse(s).ok()?;
                return match val {
                    Value::Number(ref n) if n.parse::<f64>().is_ok_and(f64::is_finite) => Some(val),
                    _ => None,
                };
            }
            return None;
        }
        let mut depth = 0usize;
        loop {
            match *b.get(i)? {
                b'"' => i = scan_str(i)?,
                b'{' | b'[' => {
                    depth += 1;
                    i += 1;
                }
                b'}' | b']' if depth > 0 => {
                    depth -= 1;
                    i += 1;
                }
                b',' | b'}' if depth == 0 => break,
                b']' if depth == 0 => return None,
                _ => i += 1,
            }
        }
        if b[i] == b'}' {
            return None;
        }
        i += 1;
    }
}

fn read_line(r: &mut impl BufRead) -> std::io::Result<Next> {
    let mut buf: Vec<u8> = Vec::new();
    let mut prefix: Vec<u8> = Vec::new();
    let mut too_long = false;
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            return Ok(if buf.is_empty() && !too_long {
                Next::Eof
            } else if too_long {
                Next::TooLong(extract_top_level_primitive_id(&prefix))
            } else {
                Next::Data(buf)
            });
        }
        let nl = chunk.iter().position(|b| *b == b'\n');
        let (take, done) = match nl {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        let content_len = nl.unwrap_or(take);
        if !too_long {
            if buf.len() + take > MAX_LINE + 1 {
                too_long = true;
                let keep = buf.len().min(MAX_ID_PREFIX_BYTES);
                prefix.extend_from_slice(&buf[..keep]);
                if prefix.len() < MAX_ID_PREFIX_BYTES {
                    let need = (MAX_ID_PREFIX_BYTES - prefix.len()).min(content_len);
                    prefix.extend_from_slice(&chunk[..need]);
                }
                buf.clear();
            } else {
                buf.extend_from_slice(&chunk[..take]);
            }
        } else if prefix.len() < MAX_ID_PREFIX_BYTES {
            let need = (MAX_ID_PREFIX_BYTES - prefix.len()).min(content_len);
            prefix.extend_from_slice(&chunk[..need]);
        }
        r.consume(take);
        if done {
            if too_long {
                return Ok(Next::TooLong(extract_top_level_primitive_id(&prefix)));
            }
            while matches!(buf.last(), Some(b'\n' | b'\r')) {
                buf.pop();
            }
            return Ok(Next::Data(buf));
        }
    }
}

pub fn serve(server: &Server) -> i32 {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    loop {
        let reply = match read_line(&mut input) {
            Ok(Next::Eof) => return 0,
            Ok(Next::TooLong(id)) => Some(rpc_error(
                &id.unwrap_or(Value::Null),
                -32600,
                &format!("line longer than {MAX_LINE} bytes"),
            )),
            Ok(Next::Data(bytes)) if bytes.iter().all(u8::is_ascii_whitespace) => None,
            Ok(Next::Data(bytes)) => handle(server, &bytes),
            Err(e) => {
                eprintln!("{}: stdin error: {e}", server.name);
                return 1;
            }
        };
        if let Some(r) = reply {
            if writeln!(out, "{r}").and_then(|_| out.flush()).is_err() {
                return 0;
            }
        }
    }
}

/// Handle one raw line. `None` means no reply (a notification).
pub fn handle(server: &Server, bytes: &[u8]) -> Option<String> {
    let text = match std::str::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => {
            return Some(rpc_error(
                &Value::Null,
                -32700,
                "parse error: input is not valid UTF-8",
            ))
        }
    };
    let msg = match json::parse(text) {
        Ok(v) => v,
        Err(e) => {
            return Some(rpc_error(
                &Value::Null,
                -32700,
                &format!("parse error: {e}"),
            ))
        }
    };
    if !matches!(msg, Value::Object(_)) {
        let why = if matches!(msg, Value::Array(_)) {
            "batches are not supported"
        } else {
            "request must be an object"
        };
        return Some(rpc_error(&Value::Null, -32600, why));
    }
    let id = msg.get("id");
    let id_ok = matches!(
        id,
        None | Some(Value::Null | Value::String(_) | Value::Number(_))
    );
    if !id_ok {
        return Some(rpc_error(
            &Value::Null,
            -32600,
            "id must be a string, number or null",
        ));
    }
    let reply_id = id.cloned().unwrap_or(Value::Null);
    match msg.get("jsonrpc").and_then(Value::as_str) {
        Some("2.0") => {}
        _ => return Some(rpc_error(&reply_id, -32600, "jsonrpc must be \"2.0\"")),
    }
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        // A response from the client (`result` or `error` with an id) is
        // never answered: replying to a reply would loop. A message with an
        // id and neither a method nor a result is a bad request.
        let response = msg.get("result").is_some() || msg.get("error").is_some();
        return if id.is_some() && !response {
            Some(rpc_error(&reply_id, -32600, "missing method"))
        } else {
            None
        };
    };
    let params = msg.get("params");
    let is_notification = id.is_none();
    let result = match method {
        "initialize" => Ok(initialize(server, params)),
        "ping" => Ok(Value::obj(vec![])),
        "tools/list" => Ok(list(server)),
        "tools/call" => call(server, params),
        m if m.starts_with("notifications/") => return None,
        m => Err((-32601, format!("method not found: {m}"))),
    };
    if is_notification {
        return None;
    }
    Some(match result {
        Ok(v) => rpc_ok(&reply_id, v),
        Err((code, m)) => rpc_error(&reply_id, code, &m),
    })
}

fn initialize(server: &Server, params: Option<&Value>) -> Value {
    let asked = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = match asked {
        Some(v) if PROTOCOLS.contains(&v) => v,
        _ => PROTOCOLS[1],
    };
    Value::obj(vec![
        ("protocolVersion", Value::str(version)),
        (
            "capabilities",
            Value::obj(vec![(
                "tools",
                Value::obj(vec![("listChanged", Value::Bool(false))]),
            )]),
        ),
        (
            "serverInfo",
            Value::obj(vec![
                ("name", Value::str(server.name)),
                ("version", Value::str(server.version)),
            ]),
        ),
        ("instructions", Value::str(server.instructions)),
    ])
}

fn list(server: &Server) -> Value {
    let tools: Vec<Value> = server
        .tools
        .iter()
        .map(|t| {
            let mut pairs = vec![
                ("name", Value::str(t.name)),
                ("description", Value::str(t.description)),
                ("inputSchema", t.schema()),
            ];
            if server.read_only.contains(&t.name) {
                pairs.push((
                    "annotations",
                    Value::obj(vec![("readOnlyHint", Value::Bool(true))]),
                ));
            }
            Value::obj(pairs)
        })
        .collect();
    Value::obj(vec![("tools", Value::Array(tools))])
}

fn call(server: &Server, params: Option<&Value>) -> Result<Value, (i64, String)> {
    let Some(params) = params.filter(|p| matches!(p, Value::Object(_))) else {
        return Err((-32602, "params must be an object with a tool name".into()));
    };
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err((-32602, "params.name must be a string".into()));
    };
    let Some(tool) = server.tools.iter().find(|t| t.name == name) else {
        return Err((-32602, format!("unknown tool: {name}")));
    };
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let outcome = tool.validate(&args).and_then(|_| {
        match catch_unwind(AssertUnwindSafe(|| (tool.run)(&args))) {
            Ok(r) => r,
            Err(_) => Err("internal error: the tool panicked; nothing was reported as done".into()),
        }
    });
    let read_only = server.read_only.contains(&tool.name);
    Ok(tool_result(outcome, read_only))
}

/// Defang every string leaf in `v` before JSON serialization so `stored-data`
/// neutralizations (`stored\-data`) are properly JSON-escaped (`stored\\-data`)
/// and valid JSON syntax is preserved inside `<stored-data>` envelopes.
fn defang_value(v: Value) -> Value {
    match v {
        Value::String(s) => Value::String(crate::evidence::defang(&s)),
        Value::Array(items) => Value::Array(items.into_iter().map(defang_value).collect()),
        Value::Object(pairs) => Value::Object(
            pairs
                .into_iter()
                .map(|(k, val)| (k, defang_value(val)))
                .collect(),
        ),
        other => other,
    }
}

fn tool_result(outcome: Result<Value, String>, read_only: bool) -> Value {
    let (text, is_error) = match outcome {
        Ok(v) => {
            let serialized = defang_value(v).to_json();
            let text = if read_only {
                crate::velum::fence::fence_stored_data(
                    &crate::velum::fence::defang_prompt_sentinels(&serialized),
                )
            } else {
                serialized
            };
            (text, false)
        }
        Err(e) => (crate::evidence::defang(&e), true),
    };
    Value::obj(vec![
        (
            "content",
            Value::Array(vec![Value::obj(vec![
                ("type", Value::str("text")),
                ("text", Value::String(text)),
            ])]),
        ),
        ("isError", Value::Bool(is_error)),
    ])
}

fn rpc_ok(id: &Value, result: Value) -> String {
    Value::obj(vec![
        ("jsonrpc", Value::str("2.0")),
        ("id", id.clone()),
        ("result", result),
    ])
    .to_json()
}

fn rpc_error(id: &Value, code: i64, message: &str) -> String {
    Value::obj(vec![
        ("jsonrpc", Value::str("2.0")),
        ("id", id.clone()),
        (
            "error",
            Value::obj(vec![
                ("code", Value::int(code)),
                ("message", Value::str(message)),
            ]),
        ),
    ])
    .to_json()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn long_lines_are_skipped_not_buffered() {
        let mut data = vec![b'x'; MAX_LINE + 10];
        data.extend_from_slice(b"\n{}\n");
        let mut r = Cursor::new(data);
        assert!(matches!(read_line(&mut r).unwrap(), Next::TooLong(None)));
        assert!(matches!(read_line(&mut r).unwrap(), Next::Data(b) if b == b"{}"));
        assert!(matches!(read_line(&mut r).unwrap(), Next::Eof));
    }

    #[test]
    fn crlf_is_trimmed() {
        let mut r = Cursor::new(b"{}\r\n".to_vec());
        assert!(matches!(read_line(&mut r).unwrap(), Next::Data(b) if b == b"{}"));
    }
}
