//! Just enough shell reading to recognise the waits agents write
//! (investigation, field data): until-loops, `wait`, `sleep` loops,
//! `tail -F | grep`, and children detached with `&`, `nohup` or `disown`.
//! It never runs anything.

/// Words and operator runs (`&&`, `|`, `;`, `>&`, a lone `&`), quotes removed.
pub fn tokens(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = cmd.chars().peekable();
    let is_op = |c: char| matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '\n');
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                quoted = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    cur.push(q);
                }
            }
            '"' => {
                quoted = true;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' => {
                            if let Some(n) = chars.next() {
                                cur.push(n);
                            }
                        }
                        _ => cur.push(q),
                    }
                }
            }
            '\\' => {
                if let Some(n) = chars.next() {
                    if n != '\n' {
                        cur.push(n);
                    }
                }
            }
            // A comment: `#` starting a word runs to the end of the line.
            '#' if cur.is_empty() && !quoted => {
                while chars.peek().is_some_and(|&n| n != '\n') {
                    chars.next();
                }
            }
            c if c.is_whitespace() && c != '\n' => {
                if !cur.is_empty() || quoted {
                    out.push(std::mem::take(&mut cur));
                    quoted = false;
                }
            }
            c if is_op(c) => {
                if !cur.is_empty() || quoted {
                    out.push(std::mem::take(&mut cur));
                    quoted = false;
                }
                // A digit right before a redirection is its fd (`2>`), not a word.
                if (c == '>' || c == '<')
                    && out.last().is_some_and(|w: &String| {
                        !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit())
                    })
                    && !cmd.contains(&format!("{} {c}", out.last().unwrap()))
                {
                    out.pop();
                }
                let mut op = String::from(c);
                if let Some(&n) = chars.peek() {
                    let pair = [c, n];
                    if matches!(
                        pair,
                        ['&', '&']
                            | ['|', '|']
                            | ['>', '>']
                            | ['>', '&']
                            | ['&', '>']
                            | ['|', '&']
                            | ['<', '<']
                            | ['<', '&']
                    ) {
                        op.push(n);
                        chars.next();
                    }
                }
                out.push(op);
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() || quoted {
        out.push(cur);
    }
    out
}

fn is_operator(t: &str) -> bool {
    !t.is_empty()
        && t.chars()
            .all(|c| matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '\n'))
}

/// The command starts a child it does not wait for: a lone `&`, `nohup`,
/// `disown` or `setsid`.
pub fn detaches(cmd: &str) -> bool {
    let t = tokens(cmd);
    t.iter().enumerate().any(|(i, w)| {
        w == "&"
            || w == "nohup"
            || w == "disown"
            || w == "setsid"
            // `2>&1 &` tokenises as `2`, `>&`, `1`, `&`; `cmd &` at the end too.
            || (w.ends_with('&') && w.len() > 1 && !w.ends_with("&&") && !w.ends_with(">&") && i + 1 == t.len() && w != "&&")
    })
}

/// The agent's own command inside Claude Code's Bash wrapper
/// (`zsh -c 'source <snapshot> ... && eval '<command>' < /dev/null && pwd -P >| ...'`),
/// from the wrapper's argv. Other argv is joined as it is.
pub fn unwrap_claude(argv: &[String]) -> String {
    if argv.len() >= 3 && argv[1] == "-c" && argv[2].contains("shell-snapshots/snapshot-") {
        let t = tokens(&argv[2]);
        if let Some(i) = t.iter().position(|w| w == "eval") {
            if let Some(cmd) = t.get(i + 1) {
                return cmd.clone();
            }
        }
    }
    argv.join(" ")
}

/// The command runs `vigil watch`: Vigil's own watcher, never a watched group.
pub fn runs_vigil_watch(cmd: &str) -> bool {
    let t = tokens(cmd);
    t.windows(2).any(|w| {
        let prog = w[0].rsplit('/').next().unwrap_or("");
        (prog == "vigil" || prog == "vigil.exe") && w[1] == "watch"
    })
}

/// The command and any script handed to a shell with `-c` inside it.
fn layers(cmd: &str) -> Vec<String> {
    let mut out = vec![cmd.to_string()];
    let t = tokens(cmd);
    for (i, w) in t.iter().enumerate() {
        if w == "-c" && i > 0 && t[i - 1].ends_with("sh") {
            if let Some(inner) = t.get(i + 1) {
                if out.len() < 4 {
                    out.extend(layers(inner));
                }
            }
        }
    }
    out
}

/// A command that waits: an until-loop, a while-loop with sleep, `wait`,
/// `tail -f/-F`, `inotifywait` or `fswatch`, also inside `sh -c "..."`.
pub fn is_wait(cmd: &str) -> bool {
    layers(cmd).iter().any(|c| is_wait_flat(c))
}

/// Indices of the words in command position: first in a simple command,
/// after `do`, `then`, `!`, `time`, `nohup` and `VAR=value` prefixes, never a
/// redirection target. `echo wait` and `# until ...` are not waits.
fn command_words(t: &[String]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut start = true;
    let mut redirect_target = false;
    for (i, w) in t.iter().enumerate() {
        if redirect_target {
            redirect_target = false;
            continue;
        }
        if is_operator(w) {
            if w.contains('<') || w.contains('>') {
                if !w.ends_with('&') || w == ">&" || w == "<&" {
                    redirect_target = true;
                }
            } else {
                start = true;
            }
            continue;
        }
        if start {
            let prefix = matches!(
                w.as_str(),
                "do" | "then"
                    | "else"
                    | "!"
                    | "{"
                    | "time"
                    | "nohup"
                    | "exec"
                    | "command"
                    | "builtin"
            ) || (w.contains('=') && !w.starts_with('=') && !w.starts_with('-'));
            out.push(i);
            if !prefix {
                start = false;
            }
        }
    }
    out
}

fn is_wait_flat(cmd: &str) -> bool {
    let t = tokens(cmd);
    let pos = command_words(&t);
    let has = |w: &str| pos.iter().any(|&i| t[i] == w);
    has("until")
        || ((has("while") || has("for")) && has("sleep"))
        || has("wait")
        || has("inotifywait")
        || has("fswatch")
        || pos
            .iter()
            .copied()
            .find(|&i| t[i] == "tail")
            .is_some_and(|ti| {
                t[ti + 1..].iter().take_while(|w| !is_operator(w)).any(|w| {
                    w.starts_with('-')
                        && !w.starts_with("--")
                        && (w.contains('f') || w.contains('F'))
                        || w == "--follow"
                })
            })
}

/// What a file wait is waiting for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWait {
    /// The text a grep waits for; empty for "the file exists".
    pub pattern: String,
    pub files: Vec<String>,
}

/// The file and pattern of a `grep` wait (`until grep -q X f`,
/// `tail -F f | grep X`), or of a file-exists wait (`until [ -f f ]`).
/// Negated waits (`until ! grep`, `[ -z ... ]`) return `None`: their event
/// cannot be judged from the file.
pub fn file_wait(cmd: &str) -> Option<FileWait> {
    layers(cmd).iter().find_map(|c| file_wait_flat(c))
}

fn file_wait_flat(cmd: &str) -> Option<FileWait> {
    let t = tokens(cmd);
    if !is_wait_flat(cmd) {
        return None;
    }
    if let Some(gi) = t
        .iter()
        .position(|w| w == "grep" || w == "egrep" || w == "fgrep")
    {
        if gi > 0 && t[gi - 1] == "!" {
            return None;
        }
        let mut pattern = None;
        let mut files = Vec::new();
        let mut i = gi + 1;
        while i < t.len() && !is_operator(&t[i]) {
            let w = &t[i];
            if w == "-e" || w == "--regexp" {
                pattern = t.get(i + 1).cloned();
                i += 2;
                continue;
            }
            if w.starts_with('-') && w.len() > 1 {
                i += 1;
                continue;
            }
            if pattern.is_none() {
                pattern = Some(w.clone());
            } else {
                files.push(w.clone());
            }
            i += 1;
        }
        if files.is_empty() {
            // `tail -F a b | grep X`: the files are tail's.
            if let Some(ti) = t.iter().position(|w| w == "tail") {
                let mut j = ti + 1;
                while j < t.len() && !is_operator(&t[j]) {
                    let w = &t[j];
                    if w == "-n" || w == "-c" {
                        j += 2;
                        continue;
                    }
                    if !w.starts_with('-') && !w.starts_with('+') {
                        files.push(w.clone());
                    }
                    j += 1;
                }
            }
        }
        let pattern = pattern?;
        if files.is_empty() || files.iter().any(|f| f.contains('$') || f.contains('*')) {
            return None;
        }
        return Some(FileWait { pattern, files });
    }
    // `until [ -f path ]` / `until test -f path`.
    for (i, w) in t.iter().enumerate() {
        if (w == "-f" || w == "-e" || w == "-s") && i > 0 && (t[i - 1] == "[" || t[i - 1] == "test")
        {
            if i >= 2 && t[i - 2] == "!" {
                return None;
            }
            let f = t.get(i + 1)?;
            if f.contains('$') {
                return None;
            }
            return Some(FileWait {
                pattern: String::new(),
                files: vec![f.clone()],
            });
        }
    }
    None
}

/// Whether a basic-regex pattern is plain text (then a substring search is
/// the same as grep's match).
pub fn literal(pattern: &str) -> bool {
    !pattern.chars().any(|c| {
        matches!(
            c,
            '.' | '*' | '[' | ']' | '^' | '$' | '\\' | '|' | '+' | '?' | '(' | ')' | '{' | '}'
        )
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn words_and_comments_are_not_waits() {
        assert!(!super::is_wait(
            ":  # no-op until cache structures are re-introduced"
        ));
        assert!(!super::is_wait("echo please wait"));
        assert!(!super::is_wait("cargo build  # wait for it"));
        assert!(!super::is_wait("grep -r until src"));
        assert!(super::is_wait("sleep 1; wait $pid"));
        assert!(super::is_wait("FOO=1 until [ -f x ]; do sleep 1; done"));
        assert!(super::is_wait("make & wait"));
        assert!(super::is_wait("x=1; while true; do sleep 5; done"));
        assert!(super::is_wait(
            "for i in $(seq 1 240); do if curl -s -m 1 http://localhost:5173; then break; fi; sleep 1; done"
        ));
        assert!(!super::is_wait("for f in *.rs; do wc -l $f; done"));
        assert!(super::is_wait("tail -F log > out.txt"));
        assert!(!super::detaches("clocks = <&clks 111>;"));
        assert!(super::detaches("sleep 5 &"));
        assert_eq!(super::tokens("a # b c\nd"), vec!["a", "\n", "d"]);
    }

    #[test]
    fn unwraps_claude_bash() {
        let argv: Vec<String> = [
            "/bin/zsh",
            "-c",
            "source /Users/x/.claude/shell-snapshots/snapshot-zsh-1-a.sh 2>/dev/null || true && { \\builtin unalias -- 'which'; } >/dev/null 2>&1 || true && eval 'echo started; sleep 400' < /dev/null && pwd -P >| /tmp/claude-d164-cwd",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(super::unwrap_claude(&argv), "echo started; sleep 400");
        let plain = vec!["sleep".to_string(), "5".to_string()];
        assert_eq!(super::unwrap_claude(&plain), "sleep 5");
    }

    #[test]
    fn vigil_watch_is_recognised() {
        assert!(super::runs_vigil_watch("vigil watch --session abc"));
        assert!(super::runs_vigil_watch("/usr/local/bin/vigil watch"));
        assert!(!super::runs_vigil_watch("vigil list"));
        assert!(!super::runs_vigil_watch("echo vigil; watch ls"));
    }

    use super::*;

    #[test]
    fn detach_markers() {
        assert!(detaches("./server.sh &\nsleep 3; cat server.log"));
        assert!(detaches("nohup ./build.sh > log 2>&1 &"));
        assert!(detaches(
            "(nohup ./tools/serve > s.log 2>&1 & echo $! > pid)"
        ));
        assert!(detaches("cmd & disown"));
        assert!(!detaches("make && make test"));
        assert!(!detaches("cargo test 2>&1 | tail -3"));
        assert!(!detaches("echo a &> f"));
    }

    #[test]
    fn waits() {
        assert!(is_wait(
            "until grep -q 'INGEST DONE' logs/ingest.log; do sleep 5; done"
        ));
        assert!(is_wait("./worker.sh & wait"));
        assert!(is_wait(
            "tail -n0 -F a.log b.log | grep -E --line-buffered 'DONE|error'"
        ));
        assert!(is_wait("while true; do sleep 30; done"));
        assert!(!is_wait("cargo build --release"));
        assert!(!is_wait("tail -n 20 build.log"));
    }

    #[test]
    fn file_waits() {
        assert_eq!(
            file_wait("until grep -q 'INGEST DONE' logs/ingest.log 2>/dev/null; do sleep 5; done; echo FOUND"),
            Some(FileWait { pattern: "INGEST DONE".into(), files: vec!["logs/ingest.log".into()] })
        );
        assert_eq!(
            file_wait("timeout 590 bash -c \"until grep -q 'INGEST DONE' logs/ingest.log 2>/dev/null; do sleep 2; done\""),
            Some(FileWait { pattern: "INGEST DONE".into(), files: vec!["logs/ingest.log".into()] }),
            "a wait inside bash -c is read too (i2)"
        );
        assert_eq!(
            file_wait("tail -n0 -F a.log b.log | grep -E --line-buffered 'DONE'"),
            Some(FileWait {
                pattern: "DONE".into(),
                files: vec!["a.log".into(), "b.log".into()]
            })
        );
        assert_eq!(
            file_wait("until [ -f dist/ready ]; do sleep 1; done"),
            Some(FileWait {
                pattern: String::new(),
                files: vec!["dist/ready".into()]
            })
        );
        assert_eq!(file_wait("until ! grep -q x f; do sleep 1; done"), None);
        assert_eq!(file_wait("until grep -q x $L; do sleep 1; done"), None);
    }

    #[test]
    fn literal_patterns() {
        assert!(literal("INGEST DONE"));
        assert!(!literal("DONE|error"));
    }
}
