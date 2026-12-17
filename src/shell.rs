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

/// Tool-aware [`detaches`]: `Bash` uses POSIX only, `PowerShell` returns false
/// (handled separately via `Start-Process`/`Start-Job`), generic shells sniff.
pub fn detaches_for(tool: &str, cmd: &str) -> bool {
    if tool == "PowerShell" {
        return false;
    }
    if tool != "Bash" && crate::shell_ps::is_powershell_syntax(cmd) {
        return false;
    }
    let t = tokens(cmd);
    t.iter().enumerate().any(|(i, w)| {
        (w == "&" && i > 0 && !is_operator(&t[i - 1]) && t[i - 1] != "{" && t[i - 1] != "}")
            || w == "nohup"
            || w == "disown"
            || w == "setsid"
            // `2>&1 &` tokenises as `2`, `>&`, `1`, `&`; `cmd &` at the end too.
            || (w.ends_with('&') && w.len() > 1 && !w.ends_with("&&") && !w.ends_with(">&") && i + 1 == t.len() && w != "&&")
    })
}

/// The command starts a child it does not wait for: a POSIX background `&`
/// (never a PowerShell call operator `&` at the start of a statement), `nohup`,
/// `disown` or `setsid`.
pub fn detaches(cmd: &str) -> bool {
    detaches_for("", cmd)
}

/// The command's last step is a plain `sleep` after the others finished
/// (`make && sleep 300`, `x; sleep 9`), `#` comments left out. Not when the
/// sleep reads a pipe (`grep -r . | sleep 600`): the steps of a pipeline run
/// together, and the one before it is blocked, not finished (adversarial
/// run 2, 6 Dec).
pub fn ends_in_sleep(cmd: &str) -> bool {
    if crate::shell_ps::is_powershell_syntax(cmd) {
        return crate::shell_ps::ends_in_start_sleep(cmd);
    }
    let t = tokens(cmd);
    let prefix = |w: &str| {
        matches!(
            w,
            "do" | "then" | "else" | "!" | "{" | "time" | "nohup" | "exec" | "command" | "builtin"
        ) || w.contains('=')
    };
    let Some(i) = command_words(&t)
        .into_iter()
        .filter(|&i| !prefix(&t[i]))
        .last()
    else {
        return false;
    };
    if t[i] != "sleep" {
        return crate::shell_ps::ends_in_start_sleep(cmd);
    }
    let before = t[..i].iter().rev().find(|w| is_operator(w));
    !before.is_some_and(|op| op == "|" || op == "|&")
}

/// Folders the command changes into (`cd DIR`, `pushd DIR`, in command
/// position), as written: a child it detaches there runs in that folder, not
/// in the hook's `cwd` (adversarial run 2, 6 Dec:
/// `cd sample && nohup server & disown` was never registered).
pub fn cd_dirs(cmd: &str) -> Vec<String> {
    let t = tokens(cmd);
    let mut out = Vec::new();
    for i in command_words(&t) {
        if matches!(t[i].as_str(), "cd" | "pushd") {
            if let Some(d) = t.get(i + 1) {
                if !is_operator(d) && !d.starts_with('-') && !d.is_empty() {
                    out.push(d.clone());
                }
            }
        }
    }
    out.extend(crate::shell_ps::cd_dirs(cmd));
    out
}

/// The agent's own command inside Claude Code's Bash wrapper
/// (`zsh -c 'source <snapshot> ... && eval '<command>' < /dev/null && pwd -P >| ...'`),
/// from the wrapper's argv. Other argv is joined as it is.
pub fn unwrap_claude(argv: &[String]) -> String {
    // On Windows Claude Code hands the command to Git Bash on its standard
    // input and to PowerShell in its environment: the arguments hold only
    // Claude Code's own wrapper.
    if argv.len() >= 3
        && argv.iter().any(|a| {
            a.contains("__CLAUDE_MARK_PATH") || a.contains("CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT")
        })
    {
        return CLAUDE_SHELL.to_string();
    }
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

/// What stands in for the command of a Claude Code shell whose arguments do
/// not hold it (Windows).
pub const CLAUDE_SHELL: &str = "(Claude Code shell: its command is not in its arguments)";

/// The command runs `vigil watch` or its hook form `vigil hook watch`:
/// Vigil's own watcher, never a watched group.
pub fn runs_vigil_watch(cmd: &str) -> bool {
    let t = tokens(cmd);
    t.windows(2).enumerate().any(|(i, w)| {
        let prog = crate::paths::file_name(&w[0]);
        (prog == "vigil" || prog == "vigil.exe")
            && (w[1] == "watch" || (w[1] == "hook" && t.get(i + 2).is_some_and(|x| x == "watch")))
    })
}

/// The text of a script the command runs by absolute path (`bash /x/run.sh`,
/// `/x/run.sh`): a small regular file, read, never run. Agents write their
/// polls into scripts too (adversarial run 2, 6 Dec: `bash wait-for-done.sh`
/// polled at about 1 % of a core and read as busy).
fn script_text(cmd: &str, t: &[String], base: &str) -> Vec<String> {
    const MAX: u64 = 64 * 1024;
    let shells = ["sh", "bash", "zsh", "dash", "ksh"];
    let mut paths = Vec::new();
    for i in command_words(t) {
        let prog = crate::paths::file_name(&t[i]);
        let prog = if cfg!(windows) {
            prog.strip_suffix(".exe").unwrap_or(prog)
        } else {
            prog
        };
        if shells.contains(&prog) {
            if let Some(p) = t[i + 1..]
                .iter()
                .take_while(|w| !is_operator(w))
                .find(|w| !w.starts_with('-'))
            {
                if t[i + 1..].first().map(String::as_str) != Some("-c") {
                    paths.push(p.clone());
                }
            }
        } else if t[i].ends_with(".sh") {
            paths.push(t[i].clone());
        }
    }
    paths.extend(crate::shell_ps::script_paths(cmd));
    paths
        .into_iter()
        .filter_map(|p| {
            // A relative path is the folder's the command runs in (adversarial
            // run 3, 6 Dec: `cd w && bash ./poll.sh` was not read).
            if crate::paths::is_abs(&p) {
                Some(crate::paths::native(&p))
            } else if crate::paths::is_abs(base) && !p.contains('$') && !p.starts_with('~') {
                Some(crate::paths::join(base, &p))
            } else {
                None
            }
        })
        .filter_map(|p| {
            let m = std::fs::metadata(&p).ok()?;
            (m.is_file() && m.len() <= MAX)
                .then(|| std::fs::read_to_string(&p).ok())
                .flatten()
        })
        .collect()
}

/// The command, any script handed to a shell with `-c` inside it, and the
/// text of a script file it runs. `cwd` is the folder it runs in, if known:
/// with the `cd`s inside the command it places scripts named by a relative
/// path.
fn layers(cmd: &str, cwd: &str) -> Vec<String> {
    let mut out = Vec::new();
    layers_into(cmd, cwd, 0, &mut out);
    out
}

/// The folder a command's last `cd` leaves it in, from `cwd`; `cwd` when
/// there is none, empty when it cannot be known (`cd "$D"`).
pub fn folder_after_cds(cmd: &str, cwd: &str) -> String {
    let mut base = cwd.to_string();
    for d in cd_dirs(cmd) {
        if d.contains('$') || d.contains('`') || d == "-" {
            base.clear();
        } else if crate::paths::is_abs(&d) {
            base = crate::paths::native(&d);
        } else if let Some(rest) = d.strip_prefix("~/") {
            let h = crate::paths::home();
            base = if h.is_empty() {
                String::new()
            } else {
                crate::paths::join(&h, rest)
            };
        } else if crate::paths::is_abs(&base) {
            base = crate::paths::join(&base, &d);
        }
    }
    base
}

/// At most `MAX_LAYERS` texts, at most `MAX_DEPTH` deep: a script that runs
/// itself (or two that run each other) must end, and a stack overflow would
/// abort a hook, which no `catch_unwind` stops (fuzz, adversarial run 2).
const MAX_LAYERS: usize = 4;
const MAX_DEPTH: usize = 3;

fn layers_into(cmd: &str, cwd: &str, depth: usize, out: &mut Vec<String>) {
    if out.len() >= MAX_LAYERS {
        return;
    }
    out.push(cmd.to_string());
    if depth >= MAX_DEPTH {
        return;
    }
    let t = tokens(cmd);
    let base = folder_after_cds(cmd, cwd);
    for text in script_text(cmd, &t, &base) {
        layers_into(&text, &base, depth + 1, out);
    }
    for inner in crate::shell_ps::unwrap_commands(cmd) {
        layers_into(&inner, &base, depth + 1, out);
    }
    for (i, w) in t.iter().enumerate() {
        if w == "-c" && i > 0 && t[i - 1].ends_with("sh") {
            if let Some(inner) = t.get(i + 1) {
                layers_into(inner, cwd, depth + 1, out);
            }
        }
    }
}

/// A command that waits: an until-loop, a while-loop with sleep, `wait`,
/// `tail -f/-F`, `inotifywait` or `fswatch`, also inside `sh -c "..."`.
pub fn is_wait(cmd: &str) -> bool {
    is_wait_at(cmd, "")
}

/// `is_wait` for a command run in the folder `cwd`.
pub fn is_wait_at(cmd: &str, cwd: &str) -> bool {
    layers(cmd, cwd).iter().any(|c| is_wait_flat(c))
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

/// True when `cmd` is a wait under a specific shell tool (`Bash` uses POSIX
/// only; `PowerShell` uses PowerShell only; other tools auto-detect).
pub fn is_wait_for(tool: &str, cmd: &str, cwd: &str) -> bool {
    match tool {
        "Bash" => layers(cmd, cwd).iter().any(|c| is_wait_posix_flat(c)),
        "PowerShell" => layers(cmd, cwd)
            .iter()
            .any(|c| crate::shell_ps::is_wait_flat(c)),
        _ => is_wait_at(cmd, cwd),
    }
}

fn is_wait_posix_flat(cmd: &str) -> bool {
    let t = tokens(cmd);
    let pos = command_words(&t);
    let has = |w: &str| pos.iter().any(|&i| t[i] == w);
    has("until")
        || (has("while") && has("sleep"))
        // A `for` loop with a sleep is a poll only when it can end on a
        // condition; without `break` or `exit` it is a rate-limited batch
        // doing real work between sleeps (adversarial run 2, 6 Dec).
        || (has("for") && has("sleep") && (has("break") || has("exit") || has("return")))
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

fn is_wait_flat(cmd: &str) -> bool {
    if crate::shell_ps::is_powershell_syntax(cmd) {
        return crate::shell_ps::is_wait_flat(cmd);
    }
    is_wait_posix_flat(cmd) || crate::shell_ps::is_wait_flat(cmd)
}

/// The remote watcher the command runs, if any: `gh run watch` or `gh pr
/// checks ... --watch` (`gh.exe` too), in command position. They sleep
/// between network calls and print little, so they read idle while what
/// they wait for runs on another machine (10 Dec: both read as idle after
/// about a minute).
pub fn remote_watch(cmd: &str) -> Option<&'static str> {
    let t = tokens(cmd);
    for i in command_words(&t) {
        let prog = crate::paths::file_name(&t[i]);
        if prog != "gh" && prog != "gh.exe" {
            continue;
        }
        let args: Vec<&str> = t[i + 1..]
            .iter()
            .take_while(|w| !is_operator(w))
            .map(String::as_str)
            .collect();
        // The subcommand's words, wherever flags (`-R owner/repo`) put them.
        let words: Vec<&str> = args
            .iter()
            .copied()
            .filter(|w| !w.starts_with('-'))
            .collect();
        let has = |a: &str, b: &str| words.windows(2).any(|w| w[0] == a && w[1] == b);
        if has("run", "watch") {
            return Some("gh run watch");
        }
        if has("pr", "checks") && args.iter().any(|w| *w == "--watch") {
            return Some("gh pr checks --watch");
        }
    }
    None
}

/// Tool-aware [`is_timer`]: `Bash` runs POSIX `sleep` (plus `pwsh -c` unwraps)
/// without PowerShell syntax sniffing; `PowerShell` uses PowerShell only.
pub fn is_timer_for(tool: &str, cmd: &str) -> bool {
    if tool == "PowerShell" {
        return crate::shell_ps::is_timer(cmd);
    }
    if tool != "Bash" && crate::shell_ps::is_timer(cmd) {
        return true;
    }
    if crate::shell_ps::unwrap_commands(cmd)
        .iter()
        .any(|inner| crate::shell_ps::is_timer(inner))
    {
        return true;
    }
    if tool != "Bash" && crate::shell_ps::is_powershell_syntax(cmd) {
        return false;
    }
    let t = tokens(cmd);
    let Some(&i) = command_words(&t)
        .iter()
        .find(|&&i| !(t[i].contains('=') || matches!(t[i].as_str(), "time" | "command" | "exec")))
    else {
        return false;
    };
    if t[i] != "sleep" {
        return false;
    }
    let args: Vec<String> = t[i + 1..]
        .iter()
        .take_while(|w| !is_operator(w))
        .cloned()
        .collect();
    sleep_secs(&args).is_some_and(|s| s >= TIMER_SECS)
}

/// A timer: the command starts with `sleep` of at least `TIMER_SECS`
/// (`sleep 150 && gh pr checks 7`, `sleep 120; tail log`), in Bash, or
/// PowerShell's `Start-Sleep`. Run again and again it is polling.
pub fn is_timer(cmd: &str) -> bool {
    is_timer_for("", cmd)
}

/// The shortest `sleep` that makes a command a timer, seconds.
pub const TIMER_SECS: u64 = 10;

/// Tool-aware [`is_poll`]: respects `Bash` (POSIX) vs `PowerShell`.
pub fn is_poll_for(tool: &str, cmd: &str, cwd: &str) -> bool {
    !runs_vigil_watch(cmd)
        && (is_timer_for(tool, cmd) || remote_watch(cmd).is_some() || is_wait_for(tool, cmd, cwd))
}

/// A command an agent runs to pass the time until something happens: a wait
/// (`is_wait_at`), a timer (`is_timer`) or a remote watcher. A short one run
/// again and again is polling (SPEC.md section 17, 11 December).
pub fn is_poll(cmd: &str, cwd: &str) -> bool {
    !runs_vigil_watch(cmd) && (is_timer(cmd) || remote_watch(cmd).is_some() || is_wait_at(cmd, cwd))
}

/// The seconds a `sleep` with these arguments lasts (`900`, `1.5`, `5m`,
/// `2h`, `1d`, several summed, as GNU and BSD `sleep` take them). `None`
/// for anything else (`infinity`, a variable).
pub fn sleep_secs(args: &[String]) -> Option<u64> {
    if args.is_empty() {
        return None;
    }
    let mut total = 0f64;
    for a in args {
        let (num, mul) = match a.chars().last()? {
            's' => (&a[..a.len() - 1], 1.0),
            'm' => (&a[..a.len() - 1], 60.0),
            'h' => (&a[..a.len() - 1], 3600.0),
            'd' => (&a[..a.len() - 1], 86400.0),
            _ => (a.as_str(), 1.0),
        };
        let n: f64 = num.parse().ok()?;
        if !n.is_finite() || n < 0.0 {
            return None;
        }
        total += n * mul;
    }
    (total < 1e12).then(|| total.ceil() as u64)
}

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
    file_wait_at(cmd, "")
}

/// `file_wait` for a command run in the folder `cwd`.
pub fn file_wait_at(cmd: &str, cwd: &str) -> Option<FileWait> {
    layers(cmd, cwd)
        .iter()
        .find_map(|c| file_wait_flat(c, None))
}

/// Looks a variable up in the environment of the process that waits.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// `file_wait_at`, with `$NAME` and `${NAME}` in a grep wait's file names
/// read from `env` (8 Dec: `until grep -q X "$TEMP/out.log"` was never
/// judged, only reported as idle). A name the command itself sets or
/// mentions as a word, or one `env` does not have, leaves the wait unjudged
/// as before.
pub fn file_wait_env(cmd: &str, cwd: &str, env: Env) -> Option<FileWait> {
    layers(cmd, cwd)
        .iter()
        .find_map(|c| file_wait_flat(c, Some(env)))
}

/// `word` with its `$NAME` and `${NAME}` replaced from `env`, or `None`
/// when it holds anything else after a `$` (`$(...)`, `$1`, `${X:-y}`), a
/// name the command sets or uses as a word, or a name `env` lacks.
pub fn expand_vars(word: &str, cmd: &str, env: Env) -> Option<String> {
    let words = tokens(cmd);
    let mut out = String::new();
    let mut chars = word.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        let braced = chars.peek() == Some(&'{');
        if braced {
            chars.next();
        }
        let mut name = String::new();
        while let Some(&n) = chars.peek() {
            if n.is_ascii_alphanumeric() || n == '_' {
                name.push(n);
                chars.next();
            } else {
                break;
            }
        }
        if braced && chars.next() != Some('}') {
            return None;
        }
        if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let set = format!("{name}=");
        if words.iter().any(|w| *w == name || w.starts_with(&set)) {
            return None;
        }
        out.push_str(&env(&name)?);
    }
    Some(out)
}

fn file_wait_flat(cmd: &str, env: Option<Env>) -> Option<FileWait> {
    if crate::shell_ps::is_powershell_syntax(cmd) {
        return crate::shell_ps::file_wait_flat(cmd, env);
    }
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
        if files.is_empty() || files.iter().any(|f| f.contains('*')) {
            return None;
        }
        let mut named = Vec::new();
        for f in files {
            if f.contains('$') {
                named.push(expand_vars(&f, cmd, env?)?);
            } else {
                named.push(f);
            }
        }
        return Some(FileWait {
            pattern,
            files: named,
        });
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
    crate::shell_ps::file_wait_flat(cmd, env)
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
mod cd_tests {
    use super::cd_dirs;

    #[test]
    fn a_trailing_sleep_but_not_a_piped_one() {
        use super::ends_in_sleep;
        assert!(ends_in_sleep(
            "cd x && echo hi | wc -c && sleep 420 # 'a' `b`"
        ));
        assert!(ends_in_sleep("FOO=1 nohup sleep 9"));
        assert!(ends_in_sleep("sleep 9"));
        assert!(!ends_in_sleep("sleep 5; make"));
        assert!(!ends_in_sleep("grep -rh . docs | sleep 600"));
        assert!(!ends_in_sleep("echo sleep"));
    }

    #[test]
    fn cd_targets_in_command_position() {
        assert_eq!(
            cd_dirs("cd /a/b && nohup python3 -m http.server & disown"),
            ["/a/b"]
        );
        assert_eq!(
            cd_dirs("cd \"/x y/Chapter 01\" && make; pushd ../z"),
            ["/x y/Chapter 01", "../z"]
        );
        assert!(cd_dirs("echo cd /nope; cd -").is_empty());
        assert!(cd_dirs("grep cd file").is_empty());
    }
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
        assert!(!super::is_wait(
            "for i in $(seq 1 40); do find . -name '*.cpp' | xargs cat | shasum >/dev/null; sleep 20; done"
        ));
        assert!(super::is_wait("tail -F log > out.txt"));
        assert!(!super::detaches("clocks = <&clks 111>;"));
        assert!(super::detaches("sleep 5 &"));
        assert_eq!(super::tokens("a # b c\nd"), vec!["a", "\n", "d"]);
    }

    // Unix paths: scripts are read by absolute `/` path.
    #[cfg(unix)]
    #[test]
    fn a_script_is_read_not_run() {
        let dir = std::env::temp_dir().join(format!("vigil-script-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let poll = dir.join("poll.sh");
        std::fs::write(
            &poll,
            "rm -f /tmp/x.log\nuntil grep -q DONE /tmp/x.log 2>/dev/null; do sleep 2; done\n",
        )
        .unwrap();
        let batch = dir.join("batch.sh");
        std::fs::write(&batch, "for i in 1 2 3; do make; sleep 20; done\n").unwrap();
        let p = poll.display().to_string();
        assert!(super::is_wait(&format!("bash {p}")));
        assert!(super::is_wait(&format!("cd /x && /bin/sh -e {p}")));
        assert!(super::is_wait(&p));
        let fw = super::file_wait(&format!("bash {p}")).unwrap();
        assert_eq!(fw.pattern, "DONE");
        assert!(!super::is_wait(&format!("bash {}", batch.display())));
        assert!(!super::is_wait("bash missing/relative.sh"));
        // A relative path is placed by the folder and the command's `cd`s.
        let d = dir.display().to_string();
        assert!(super::is_wait_at("bash ./poll.sh", &d));
        assert!(super::is_wait_at("./poll.sh", &d));
        assert!(super::is_wait(&format!("cd {d} && bash ./poll.sh")));
        assert!(super::is_wait_at(
            &format!(
                "cd {} && sh poll.sh",
                dir.file_name().unwrap().to_string_lossy()
            ),
            &std::env::temp_dir().display().to_string()
        ));
        assert!(!super::is_wait_at("cd \"$D\" && bash ./poll.sh", &d));
        assert!(!super::is_wait("bash ./poll.sh"));
        // A script that runs itself ends.
        let me = dir.join("me.sh");
        std::fs::write(&me, format!("bash {}\n", me.display())).unwrap();
        assert!(!super::is_wait(&format!("bash {}", me.display())));
        let deep = "bash -c ".repeat(20_000);
        assert!(!super::is_wait(&deep));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sleep_lengths() {
        let v =
            |a: &[&str]| super::sleep_secs(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(v(&["900"]), Some(900));
        assert_eq!(v(&["1.5"]), Some(2));
        assert_eq!(v(&["5m", "30"]), Some(330));
        assert_eq!(v(&["2h"]), Some(7200));
        assert_eq!(v(&["1d"]), Some(86400));
        assert_eq!(v(&["infinity"]), None);
        assert_eq!(v(&["inf"]), None);
        assert_eq!(v(&["nan"]), None);
        assert_eq!(v(&["-5"]), None);
        assert_eq!(v(&["1e300"]), None);
        assert_eq!(v(&["$T"]), None);
        assert_eq!(v(&[""]), None);
        assert_eq!(v(&[]), None);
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
        // The hook form is Vigil's watcher too; other hooks are not.
        assert!(super::runs_vigil_watch("vigil hook watch --for 1h"));
        assert!(!super::runs_vigil_watch("vigil hook stop"));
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
        // With the waiting process's environment, a variable is read.
        let env = |n: &str| match n {
            "TEMP" => Some("/tmp/t".to_string()),
            "L" => Some("/var/l.log".to_string()),
            _ => None,
        };
        let files = |cmd: &str| file_wait_env(cmd, "", &env).map(|w| w.files);
        assert_eq!(
            files("until grep -q x \"$TEMP/a b.log\"; do sleep 1; done"),
            Some(vec!["/tmp/t/a b.log".to_string()])
        );
        assert_eq!(
            files("until grep -q x ${TEMP}/o.log; do sleep 1; done"),
            Some(vec!["/tmp/t/o.log".to_string()])
        );
        // Not in the environment, set by the command, or not a plain name.
        assert_eq!(files("until grep -q x $NOPE/o.log; do sleep 1; done"), None);
        assert_eq!(files("L=/x; until grep -q x $L; do sleep 1; done"), None);
        assert_eq!(
            files("for L in a b; do until grep -q x $L; do sleep 1; done; done"),
            None
        );
        assert_eq!(files("until grep -q x $(cat f); do sleep 1; done"), None);
        assert_eq!(
            files("until grep -q x ${TEMP:-/x}/o; do sleep 1; done"),
            None
        );
        assert_eq!(files("until grep -q x $1; do sleep 1; done"), None);
    }

    #[test]
    fn literal_patterns() {
        assert!(literal("INGEST DONE"));
        assert!(!literal("DONE|error"));
    }

    #[test]
    fn remote_watchers() {
        let yes = [
            ("gh run watch 123", "gh run watch"),
            ("gh run watch --interval 120 --exit-status", "gh run watch"),
            (
                "gh pr checks 7 --watch --interval 120",
                "gh pr checks --watch",
            ),
            ("cd repo && gh pr checks --watch", "gh pr checks --watch"),
            (
                "'C:/Program Files/GitHub CLI/gh.exe' run watch 5",
                "gh run watch",
            ),
            ("GH_PAGER= gh -R o/r run watch 5", "gh run watch"),
        ];
        for (c, w) in yes {
            assert_eq!(super::remote_watch(c), Some(w), "{c}");
        }
        for c in [
            "gh pr checks 7",
            "gh run view 5 --log",
            "echo gh run watch",
            "gh pr checks 7 | grep watch",
            "# gh run watch 5",
        ] {
            assert_eq!(super::remote_watch(c), None, "{c}");
        }
    }

    #[test]
    fn timers_and_polls() {
        for c in [
            "sleep 150 && gh pr checks 7",
            "sleep 2m; tail -n 5 build.log",
            "Start-Sleep -Seconds 120; Get-Content x.log",
        ] {
            assert!(super::is_timer(c), "{c}");
            assert!(super::is_poll(c, ""), "{c}");
        }
        for c in [
            "sleep 2 && curl localhost:5173",
            "cargo build && sleep 30",
            "ls",
        ] {
            assert!(!super::is_timer(c), "{c}");
        }
        assert!(super::is_poll(
            "until grep -q DONE x.log; do sleep 5; done",
            ""
        ));
        assert!(super::is_poll("gh run watch 5", ""));
        assert!(!super::is_poll("cargo test", ""));
        assert!(!super::is_poll("vigil watch --session s", ""));
    }

    #[test]
    fn powershell_waits_timers_and_file_waits() {
        // Wait-Process and Wait-Job.
        assert!(is_wait("Wait-Process -Id 1234"));
        assert!(is_wait("wait-process -Name cargo -Timeout 300"));
        assert!(is_wait("Get-Process node | Wait-Process"));
        assert!(is_wait("Wait-Job -Name build"));
        assert!(is_wait(
            "powershell -NoProfile -Command \"Wait-Process -Id 99\""
        ));

        // Start-Sleep polling loops and timers.
        assert!(is_wait(
            "while (-not (Test-Path dist/ready)) { Start-Sleep -Seconds 2 }"
        ));
        assert!(is_wait("while (!(Test-Path ready.flag)) { Start-Sleep 2 }"));
        assert!(is_wait("while(!Test-Path ready.flag){Start-Sleep 2}"));
        assert!(is_wait(
            "do { Start-Sleep -Seconds 2 } until (Test-Path out.txt)"
        ));
        assert!(is_wait(
            "for ($i = 0; $i -lt 60; $i++) { if (Test-Path ready) { break }; Start-Sleep -Seconds 2 }"
        ));
        assert!(is_wait(
            "1..60 | ForEach-Object { if (Select-String -Path out.log -Pattern DONE -Quiet) { break }; Start-Sleep 2 }"
        ));
        assert!(is_timer("Start-Sleep -Seconds 120; Get-Content x.log"));
        assert!(is_timer("Start-Sleep 30"));
        assert!(is_timer("start-sleep -s 15"));
        assert!(is_timer("Start-Sleep -Milliseconds 15000"));
        assert!(is_timer("pwsh -Command \"Start-Sleep -Seconds 60\""));
        assert!(!is_timer(
            "Start-Sleep -Seconds 2; Invoke-RestMethod http://localhost:5173"
        ));
        assert!(is_poll("Start-Sleep -Seconds 60; Get-Content out.log", ""));
        assert!(ends_in_sleep("cargo build; Start-Sleep -Seconds 300"));
        assert!(!ends_in_sleep("Get-Content x.log | Start-Sleep 30"));

        // Select-String polling loops and Get-Content -Wait.
        assert!(is_wait(
            "while (-not (Select-String -Path logs/ingest.log -Pattern 'INGEST DONE' -Quiet)) { Start-Sleep -Seconds 5 }"
        ));
        assert!(is_wait(
            "do { Start-Sleep 2 } until (Select-String -Pattern 'READY' -Path app.log -Quiet)"
        ));
        assert!(is_wait(
            "Get-Content -Path logs/app.log -Wait | Select-String 'DONE'"
        ));
        assert!(is_wait("gc logs/app.log -Tail 0 -Wait"));
        assert!(is_wait(
            "pwsh -c \"while (-not (Select-String -Path out.log -Pattern DONE -Quiet)) { Start-Sleep 2 }\""
        ));

        // FileWait extraction for Select-String and Test-Path loops.
        assert_eq!(
            file_wait("while (-not (Select-String -Path logs/ingest.log -Pattern 'INGEST DONE' -Quiet)) { Start-Sleep -Seconds 5 }"),
            Some(FileWait {
                pattern: "INGEST DONE".into(),
                files: vec!["logs/ingest.log".into()],
            })
        );
        assert_eq!(
            file_wait("Get-Content -Path logs/app.log -Wait | Select-String -Pattern 'READY'"),
            Some(FileWait {
                pattern: "READY".into(),
                files: vec!["logs/app.log".into()],
            })
        );
        assert_eq!(
            file_wait("while (!(Test-Path dist/ready)) { Start-Sleep 2 }"),
            Some(FileWait {
                pattern: String::new(),
                files: vec!["dist/ready".into()],
            })
        );
        assert_eq!(
            file_wait("do { Start-Sleep 2 } until (Test-Path out.txt)"),
            Some(FileWait {
                pattern: String::new(),
                files: vec!["out.txt".into()],
            })
        );
        // Negated / disappearance waits stay unjudged for cannot-arrive.
        assert_eq!(
            file_wait("while (Test-Path lock.pid) { Start-Sleep 1 }"),
            None
        );
        assert_eq!(
            file_wait("while (-not (Select-String -Path a.log -Pattern DONE -NotMatch -Quiet)) { Start-Sleep 1 }"),
            None
        );
        let env = |n: &str| match n {
            "TEMP" => Some(r"C:\Temp".to_string()),
            _ => None,
        };
        assert_eq!(
            file_wait_env(
                "while (-not (Select-String -Path \"$env:TEMP\\out.log\" -Pattern DONE -Quiet)) { Start-Sleep 2 }",
                "",
                &env
            ),
            Some(FileWait {
                pattern: "DONE".into(),
                files: vec![r"C:\Temp\out.log".into()],
            })
        );

        // Non-waits and comments must NOT trigger false positives.
        assert!(!is_wait("Select-String -Path src/lib.rs -Pattern fn"));
        assert!(!is_wait("Get-Content -Path build.log -Tail 20"));
        assert!(!is_wait("echo Wait-Process"));
        assert!(!is_wait("Write-Output 'Start-Sleep 60'"));
        assert!(!is_wait("# Wait-Process -Id 1234"));
        assert!(!is_wait(
            "for ($i = 0; $i -lt 10; $i++) { cargo build; Start-Sleep -Seconds 20 }"
        ));

        // PowerShell Set-Location and .ps1 script file reading.
        assert_eq!(
            cd_dirs("Set-Location -Path ./work; Wait-Process -Id 5"),
            vec!["./work"]
        );
        let dir = std::env::temp_dir().join(format!("vigil-ps1-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let script = dir.join("poll.ps1");
        std::fs::write(
            &script,
            "while (-not (Select-String -Path out.log -Pattern DONE -Quiet)) { Start-Sleep 2 }\n",
        )
        .unwrap();
        assert!(is_wait(&format!(
            "powershell -NoProfile -File \"{}\"",
            script.display()
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
