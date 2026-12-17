//! The command line (SPEC.md section 11). Exit codes: 0 done, 1 refused or
//! a kill that left survivors, 2 error.

use crate::json::Value;
use crate::ops::{self, Answer};
use crate::store::{self, Store};
use crate::{hook, mcp, scan, watch};
use std::io::Read;

pub const HELP: &str = "\
vigil: watch the background processes agents start, and tell the main agent
when one needs a decision. It measures and reports; the agent decides. std only.

Usage:
  vigil list [--all | --since DURATION] [--session ID] [--json]
                          watched groups: id, class, owner, age, idle, state, waiters;
                          --all adds those that ended in the last 24h, --since
                          those that ended within DURATION
  vigil stale [--session ID] [--json]
                          what needs a decision now, with evidence (changes nothing)
  vigil show ID [--json]  the full evidence block for one group
  vigil watch [--session ID] [--once]
                          run in the background: silent while busy or after a
                          clean finish, exits only with a check-in when one is due
                          (default session: $CLAUDE_CODE_SESSION_ID)
  vigil expect ID [+]DURATION [--by WHO]
                          how long it should take in all (from start), or +DURATION from now
  vigil keep ID [--until DURATION] [--by WHO]
                          leave it alone; nothing automatic touches it
  vigil snooze ID DURATION [--by WHO]   ask again later
  vigil release ID [--by WHO]           drop a keep mark or a snooze
  vigil kill ID [--reason TEXT] [--unowned] [--by WHO] [--json]
                          announce in its output, TERM, KILL after 2 s, prove gone
  vigil scan [--json]     register task shells, detached children and unmarked
                          leftovers the hooks did not (works without hooks)
  vigil hook EVENT        Claude Code / AGY hook input on stdin (session-start,
                          session-end, pre-tool, post-tool, stop, subagent-stop,
                          prompt-submit, pre-invocation); prints hook output or {}
  vigil hook watch [--for DURATION]
                          the watcher as an asyncRewake hook: exits 0 in silence
                          when all ended cleanly, 2 with the check-in when one is
                          due (runs at most DURATION, default 23h55m)
  vigil ready [--json]    readiness line for Mem-Harness
  vigil mcp               run the stdio MCP server (same as vigil-mcp)
  vigil help | --version

DURATION is 90s, 20m, 1h30m, 7d or plain seconds. WHO defaults to main inside
Claude Code, user elsewhere. State lives in $VIGIL_STATE_DIR, else
$XDG_STATE_HOME/vigil, else ~/.local/state/vigil (Windows: %LOCALAPPDATA%\\vigil).

Exit status: 0 done, 1 refused (or a kill left survivors), 2 error.
";

const OK: i32 = 0;
const REFUSED: i32 = 1;
const ERROR: i32 = 2;

/// Parsed arguments: positionals, flags with values, boolean switches.
struct Args {
    pos: Vec<String>,
    vals: Vec<(String, String)>,
    switches: Vec<String>,
}

impl Args {
    fn val(&self, k: &str) -> Option<&str> {
        self.vals
            .iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
    fn on(&self, k: &str) -> bool {
        self.switches.iter().any(|s| s == k)
    }
    fn by(&self) -> String {
        self.val("--by")
            .map(str::to_string)
            .unwrap_or_else(ops::default_by)
    }
}

fn parse(rest: &[String], valued: &[&str], switches: &[&str]) -> Result<Args, String> {
    let mut a = Args {
        pos: Vec::new(),
        vals: Vec::new(),
        switches: Vec::new(),
    };
    let mut it = rest.iter();
    let mut flags = true;
    while let Some(x) = it.next() {
        if flags && x == "--" {
            flags = false;
        } else if flags && x.starts_with("--") {
            let (name, inline) = match x.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (x.as_str(), None),
            };
            if valued.contains(&name) {
                let v = match inline {
                    Some(v) => v,
                    None => it
                        .next()
                        .cloned()
                        .ok_or_else(|| format!("{name} needs a value"))?,
                };
                a.vals.push((name.to_string(), v));
            } else if switches.contains(&name) && inline.is_none() {
                a.switches.push(name.to_string());
            } else {
                return Err(format!("unknown option {x}"));
            }
        } else {
            a.pos.push(x.clone());
        }
    }
    Ok(a)
}

fn want(a: &Args, n: usize, usage: &str) -> Result<(), String> {
    if a.pos.len() == n {
        Ok(())
    } else {
        Err(format!("usage: vigil {usage}"))
    }
}

fn print(a: &Args, ans: Answer) {
    if a.on("--json") {
        println!("{}", ans.json.to_json());
    } else {
        print!("{}", ans.text);
    }
}

pub fn main(args: Vec<String>) -> i32 {
    let Some((cmd, rest)) = args.split_first() else {
        eprint!("{HELP}");
        return ERROR;
    };
    let result = run(cmd, rest);
    result.unwrap_or_else(|e| {
        let e = e.strip_prefix("vigil: ").unwrap_or(&e).to_string();
        eprintln!("vigil: {e}");
        ERROR
    })
}

fn run(cmd: &str, rest: &[String]) -> Result<i32, String> {
    if matches!(
        cmd,
        "list"
            | "stale"
            | "show"
            | "watch"
            | "expect"
            | "keep"
            | "snooze"
            | "release"
            | "kill"
            | "scan"
            | "hook"
            | "ready"
            | "mcp"
    ) && rest
        .iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "--help" || a == "-h")
    {
        print!("{HELP}");
        return Ok(OK);
    }
    let st = Store::open();
    match cmd {
        "list" => {
            let a = parse(rest, &["--session", "--since"], &["--all", "--json"])?;
            want(
                &a,
                0,
                "list [--all | --since DURATION] [--session ID] [--json]",
            )?;
            let ended = ops::ended_choice(a.on("--all"), a.val("--since"))?;
            print(&a, ops::list(&st, ended, a.val("--session"))?);
            Ok(OK)
        }
        "stale" => {
            let a = parse(rest, &["--session"], &["--json"])?;
            want(&a, 0, "stale [--session ID] [--json]")?;
            print(&a, ops::stale(&st, a.val("--session"))?);
            Ok(OK)
        }
        "show" => {
            let a = parse(rest, &[], &["--json"])?;
            want(&a, 1, "show ID [--json]")?;
            print(&a, ops::show(&st, &a.pos[0])?);
            Ok(OK)
        }
        "watch" => {
            let a = parse(rest, &["--session"], &["--once"])?;
            want(&a, 0, "watch [--session ID] [--once]")?;
            let session = a
                .val("--session")
                .map(str::to_string)
                .or_else(|| std::env::var("CLAUDE_CODE_SESSION_ID").ok())
                .filter(|s| !s.is_empty());
            let o = watch::watch(
                &st,
                &watch::Options {
                    session,
                    once: a.on("--once"),
                    hook_budget: None,
                },
            );
            print!("{}", o.text);
            if !o.text.ends_with('\n') {
                println!();
            }
            Ok(o.code)
        }
        "expect" => {
            let a = parse(rest, &["--by"], &["--json"])?;
            want(&a, 2, "expect ID DURATION [--by WHO]")?;
            print(&a, ops::expect(&st, &a.pos[0], &a.pos[1], &a.by())?);
            Ok(OK)
        }
        "keep" => {
            let a = parse(rest, &["--by", "--until"], &["--json"])?;
            want(&a, 1, "keep ID [--until DURATION] [--by WHO]")?;
            print(&a, ops::keep(&st, &a.pos[0], a.val("--until"), &a.by())?);
            Ok(OK)
        }
        "snooze" => {
            let a = parse(rest, &["--by"], &["--json"])?;
            want(&a, 2, "snooze ID DURATION [--by WHO]")?;
            print(&a, ops::snooze(&st, &a.pos[0], &a.pos[1], &a.by())?);
            Ok(OK)
        }
        "release" => {
            let a = parse(rest, &["--by"], &["--json"])?;
            want(&a, 1, "release ID [--by WHO]")?;
            print(&a, ops::release(&st, &a.pos[0], &a.by())?);
            Ok(OK)
        }
        "kill" => {
            let a = parse(rest, &["--by", "--reason"], &["--unowned", "--json"])?;
            want(&a, 1, "kill ID [--reason TEXT] [--unowned] [--by WHO]")?;
            match ops::kill(
                &st,
                &a.pos[0],
                a.val("--reason"),
                a.on("--unowned"),
                &a.by(),
            ) {
                Ok((ans, failed)) => {
                    print(&a, ans);
                    Ok(if failed { REFUSED } else { OK })
                }
                Err(e) if e.starts_with("vigil: not killed") => {
                    eprintln!("{e}");
                    Ok(REFUSED)
                }
                Err(e) => Err(e),
            }
        }
        "scan" => {
            let a = parse(rest, &[], &["--json"])?;
            want(&a, 0, "scan [--json]")?;
            let r = scan::scan(&st, store::now())?;
            let mut text = if r.registered.is_empty() {
                "vigil: scan found nothing new.\n".to_string()
            } else {
                let mut t = format!("vigil: registered {}:\n", r.registered.len());
                for l in &r.registered {
                    t.push_str(&format!("  {l}\n"));
                }
                t
            };
            for n in &r.notes {
                text.push_str(&format!("note: {n}\n"));
            }
            print(
                &a,
                Answer {
                    text,
                    json: Value::obj(vec![
                        ("registered", store::str_array(&r.registered)),
                        ("notes", store::str_array(&r.notes)),
                    ]),
                },
            );
            Ok(OK)
        }
        "hook" => {
            let Some(event) = rest.first() else {
                return Err("usage: vigil hook EVENT < hook-input.json".into());
            };
            let read_input = || {
                let mut input = String::new();
                let _ = std::io::stdin()
                    .take(4 * 1024 * 1024)
                    .read_to_string(&mut input);
                input
            };
            if event == "watch" {
                // The hook form of the watcher (an `asyncRewake` hook): exit 2
                // with the check-in on stderr wakes the main agent; exit 0
                // says nothing.
                let a = parse(&rest[1..], &["--for"], &[])?;
                want(&a, 0, "hook watch [--for DURATION] < hook-input.json")?;
                let budget = match a.val("--for") {
                    Some(d) => crate::model::parse_duration(d)
                        .filter(|s| *s > 0)
                        .ok_or_else(|| format!("not a duration: {d:?}"))?,
                    None => hook::HOOK_WATCH_SECS,
                };
                let o = hook::watch_hook(&read_input(), budget);
                if !o.text.is_empty() {
                    eprint!("{}", o.text);
                    if !o.text.ends_with('\n') {
                        eprintln!();
                    }
                }
                return Ok(o.code);
            }
            println!("{}", hook::run(event, &read_input()));
            Ok(OK)
        }
        "ready" => {
            let a = parse(rest, &[], &["--json"])?;
            want(&a, 0, "ready [--json]")?;
            let r = crate::ready::report(&st);
            if a.on("--json") {
                println!("{}", r.to_json());
            } else {
                println!(
                    "vigil {}: {}",
                    env!("CARGO_PKG_VERSION"),
                    r.get("summary").and_then(Value::as_str).unwrap_or("")
                );
            }
            Ok(OK)
        }
        "mcp" if rest.is_empty() => Ok(mcp::serve(&mcp::server())),
        "mcp" => Err("mcp takes no arguments".into()),
        "help" | "--help" | "-h" => {
            print!("{HELP}");
            Ok(OK)
        }
        "--version" | "-V" | "version" => {
            println!("vigil {}", env!("CARGO_PKG_VERSION"));
            Ok(OK)
        }
        other => Err(format!("unknown command {other:?}; see vigil help")),
    }
}

#[cfg(test)]
mod tests {
    use super::parse;

    fn v(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_flags() {
        let a = parse(
            &v(&["b1", "--reason", "idle", "--unowned", "--by=agent-7"]),
            &["--reason", "--by"],
            &["--unowned"],
        )
        .unwrap();
        assert_eq!(a.pos, vec!["b1"]);
        assert_eq!(a.val("--reason"), Some("idle"));
        assert_eq!(a.val("--by"), Some("agent-7"));
        assert!(a.on("--unowned"));
        assert!(parse(&v(&["--nope"]), &[], &[]).is_err());
        assert!(parse(&v(&["--reason"]), &["--reason"], &[]).is_err());
        let b = parse(&v(&["--", "--x"]), &[], &[]).unwrap();
        assert_eq!(b.pos, vec!["--x"]);
    }
}
