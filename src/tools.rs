//! The MCP tools (SPEC.md section 11). Each tool lists its parameters once,
//! so the schema and the unknown-argument check come from the same table.
//! `watch` is not a tool: it has to run as a background task.

use crate::json::Value;
use crate::ops::{self, Answer};
use crate::store::Store;

pub struct Param {
    pub name: &'static str,
    pub kind: &'static str,
    pub description: &'static str,
    pub required: bool,
}

pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub params: &'static [Param],
    pub run: fn(&Value) -> Result<Value, String>,
}

const ID: Param = Param {
    name: "id",
    kind: "string",
    description: "The group id, as vigil_list or a check-in gives it (a Claude Code task id such as b2fiz7q0l, or g<pgid>-<start>).",
    required: true,
};
const SESSION: Param = Param {
    name: "session",
    kind: "string",
    description: "Only this Claude Code session's groups. Default: every session.",
    required: false,
};
const ALL: Param = Param {
    name: "all",
    kind: "boolean",
    description:
        "Also list groups that ended (gone or finished) in the last 24 hours. Default false.",
    required: false,
};
const SINCE: Param = Param {
    name: "since",
    kind: "string",
    description: "Also list groups that ended within this long (2h, 7d); overrides all.",
    required: false,
};
const DURATION: Param = Param {
    name: "duration",
    kind: "string",
    description: "A duration: 90s, 20m, 1h30m, or plain seconds. For vigil_expect, plain duration is the run's whole length from its start; +duration (e.g. +12m) means from now.",
    required: true,
};
const UNTIL: Param = Param {
    name: "until",
    kind: "string",
    description: "Keep only for this long (20m, 2h). Default: until released.",
    required: false,
};
const BY: Param = Param {
    name: "by",
    kind: "string",
    description:
        "Who decides: main (the default), a sub-agent id, or user. Recorded with the decision.",
    required: false,
};
const REASON: Param = Param {
    name: "reason",
    kind: "string",
    description: "Why, in a few words; written into the process's output with the kill. Default: how long it has been idle.",
    required: false,
};
const UNOWNED: Param = Param {
    name: "unowned",
    kind: "boolean",
    description: "Allow killing a group no session owns (class unmarked). Default false.",
    required: false,
};

pub static TOOLS: &[Tool] = &[
    Tool {
        name: "vigil_list",
        description: "List the watched process groups: id, class, owner, age, idle time, state (busy, idle, cannot-arrive, server, kept, snoozed; 'busy, beside <id>' is a wait counted busy while its owner's task <id> runs, 'busy, remote watcher (...)' a gh watcher inside its limit, 'shell exited <code>' a task whose shell has ended) and who waits on each.",
        params: &[SESSION, ALL, SINCE],
        run: run_list,
    },
    Tool {
        name: "vigil_stale",
        description: "What needs a decision now: idle groups, waits that cannot complete, leftovers, earlier sessions' processes and sub-agents found polling (short waits again and again), each with its evidence block (signals, last output, waiters, a narrower rerun hint). Changes nothing.",
        params: &[SESSION],
        run: run_stale,
    },
    Tool {
        name: "vigil_show",
        description: "The full evidence block for one group, with its decision log.",
        params: &[ID],
        run: run_show,
    },
    Tool {
        name: "vigil_expect",
        description: "Say how long a group should take in all (from its start), or pass +<duration> (e.g. +12m) for time from now. Prints the new clock-time deadline; Vigil asks again only if it is still idle past that.",
        params: &[ID, DURATION, BY],
        run: run_expect,
    },
    Tool {
        name: "vigil_keep",
        description: "Leave a group alone: no check-in and no automatic step touches it (the session-ended rule included) until released or the time given passes.",
        params: &[ID, UNTIL, BY],
        run: run_keep,
    },
    Tool {
        name: "vigil_snooze",
        description: "Ask again about a group after this long, if it is still idle.",
        params: &[ID, DURATION, BY],
        run: run_snooze,
    },
    Tool {
        name: "vigil_release",
        description: "Drop a keep mark or a snooze; the group is watched as usual again.",
        params: &[ID, BY],
        run: run_release,
    },
    Tool {
        name: "vigil_kill",
        description: "Kill a group: re-check its identity, write the reason into its output, TERM the process group, KILL what is left after 2 s, and prove it is gone. Refuses Claude Code, Vigil, other users' processes, and unmarked groups unless unowned is true. Respawn with your own Bash tool.",
        params: &[ID, REASON, UNOWNED, BY],
        run: run_kill,
    },
];

pub const READ_ONLY: &[&str] = &["vigil_list", "vigil_stale", "vigil_show"];

impl Tool {
    pub fn schema(&self) -> Value {
        let props = self
            .params
            .iter()
            .map(|p| {
                (
                    p.name,
                    Value::obj(vec![
                        ("type", Value::str(p.kind)),
                        ("description", Value::str(p.description)),
                    ]),
                )
            })
            .collect();
        let required: Vec<Value> = self
            .params
            .iter()
            .filter(|p| p.required)
            .map(|p| Value::str(p.name))
            .collect();
        Value::obj(vec![
            ("type", Value::str("object")),
            ("properties", Value::obj(props)),
            ("required", Value::Array(required)),
            ("additionalProperties", Value::Bool(false)),
        ])
    }

    /// Check names, types and required parameters against the table.
    pub fn validate(&self, args: &Value) -> Result<(), String> {
        let empty = Vec::new();
        let pairs = match args {
            Value::Null => &empty,
            Value::Object(p) => p,
            other => {
                return Err(format!(
                    "arguments must be an object, not {}",
                    other.type_name()
                ))
            }
        };
        for (k, v) in pairs {
            let Some(p) = self.params.iter().find(|p| p.name == k) else {
                let names: Vec<&str> = self.params.iter().map(|p| p.name).collect();
                return Err(format!(
                    "unknown argument {k:?}; {} takes {}",
                    self.name,
                    names.join(", ")
                ));
            };
            let ok = match p.kind {
                "string" => matches!(v, Value::String(_)),
                "boolean" => matches!(v, Value::Bool(_)),
                _ => true,
            };
            if !ok {
                return Err(format!("{k} must be a {}, not {}", p.kind, v.type_name()));
            }
        }
        for p in self.params.iter().filter(|p| p.required) {
            if !pairs.iter().any(|(k, _)| k == p.name) {
                return Err(format!("{} needs {}", self.name, p.name));
            }
        }
        Ok(())
    }
}

fn text<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k).and_then(Value::as_str)
}

fn flag(args: &Value, k: &str) -> bool {
    args.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn by(args: &Value) -> String {
    text(args, "by")
        .filter(|b| !b.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "main".into())
}

fn json(a: Result<Answer, String>) -> Result<Value, String> {
    a.map(|a| a.json)
}

fn run_list(args: &Value) -> Result<Value, String> {
    let ended = ops::ended_choice(flag(args, "all"), text(args, "since"))?;
    json(ops::list(&Store::open(), ended, text(args, "session")))
}

fn run_stale(args: &Value) -> Result<Value, String> {
    json(ops::stale(&Store::open(), text(args, "session")))
}

fn run_show(args: &Value) -> Result<Value, String> {
    json(ops::show(&Store::open(), text(args, "id").unwrap_or("")))
}

fn run_expect(args: &Value) -> Result<Value, String> {
    json(ops::expect(
        &Store::open(),
        text(args, "id").unwrap_or(""),
        text(args, "duration").unwrap_or(""),
        &by(args),
    ))
}

fn run_keep(args: &Value) -> Result<Value, String> {
    json(ops::keep(
        &Store::open(),
        text(args, "id").unwrap_or(""),
        text(args, "until"),
        &by(args),
    ))
}

fn run_snooze(args: &Value) -> Result<Value, String> {
    json(ops::snooze(
        &Store::open(),
        text(args, "id").unwrap_or(""),
        text(args, "duration").unwrap_or(""),
        &by(args),
    ))
}

fn run_release(args: &Value) -> Result<Value, String> {
    json(ops::release(
        &Store::open(),
        text(args, "id").unwrap_or(""),
        &by(args),
    ))
}

fn run_kill(args: &Value) -> Result<Value, String> {
    let (a, failed) = ops::kill(
        &Store::open(),
        text(args, "id").unwrap_or(""),
        text(args, "reason"),
        flag(args, "unowned"),
        &by(args),
    )?;
    if failed {
        return Err(a.text);
    }
    Ok(a.json)
}
