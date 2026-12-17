//! PowerShell wait, timer and file-wait pattern recognition for [`crate::shell`].
//!
//! Recognises PowerShell cmdlets and loop idioms (`Wait-Process`, `Wait-Job`,
//! `Start-Sleep`, `Select-String` polling loops, `while (... Test-Path ...)`,
//! `Get-Content ... -Wait`, and `powershell`/`pwsh -Command` wrappers) without
//! executing anything.

use crate::shell::TIMER_SECS;

pub(crate) use crate::shell_ps_wait::file_wait_flat;

fn is_sep_char(c: char) -> bool {
    matches!(
        c,
        ';' | '|' | '&' | '(' | ')' | '{' | '}' | '<' | '>' | '\n'
    )
}

pub(crate) fn is_sep_tok(t: &str) -> bool {
    !t.is_empty() && t.chars().all(is_sep_char)
}

fn is_stmt_end(t: &str) -> bool {
    matches!(t, ";" | "|" | "&&" | "||" | "\n" | "{" | "}" | "(" | ")")
}

pub(crate) fn is_path_flag(w: &str) -> bool {
    w.eq_ignore_ascii_case("-path") || w.eq_ignore_ascii_case("-literalpath")
}

fn is_ps_valued_flag(low: &str) -> bool {
    matches!(
        low,
        "-executionpolicy" | "-ep" | "-inputformat" | "-outputformat" | "-windowstyle"
    )
}

fn is_ps_exe(word: &str) -> bool {
    matches!(
        crate::paths::file_name(word).to_ascii_lowercase().as_str(),
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe"
    )
}

/// Consume a PowerShell here-string (`@'\n...\n'@` or `@"\n...\n"@`).
fn take_here_string(
    chars: &mut std::iter::Peekable<std::str::Chars>,
    q: char,
    cur: &mut String,
) -> bool {
    let mut probe = chars.clone();
    if probe.next() != Some(q) {
        return false;
    }
    loop {
        match probe.next() {
            Some(' ' | '\t' | '\r') => continue,
            Some('\n') => break,
            _ => return false,
        }
    }
    *chars = probe;
    let mut line_start = true;
    while let Some(c) = chars.next() {
        if line_start && c == q && chars.peek() == Some(&'@') {
            chars.next();
            break;
        }
        line_start = c == '\n';
        cur.push(c);
    }
    true
}

/// True when `cmd` uses PowerShell-specific syntax (`<# ... #>` block comments,
/// `@'...'@`/`@"..."@` here-strings, or `do { ... } until (...)`) that must not
/// be fed to the POSIX bash tokeniser.
pub(crate) fn is_powershell_syntax(cmd: &str) -> bool {
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                while let Some(q) = chars.next() {
                    if q == '\'' && chars.peek() == Some(&'\'') {
                        chars.next();
                    } else if q == '\'' {
                        break;
                    }
                }
            }
            '"' => {
                while let Some(q) = chars.next() {
                    if q == '"' {
                        break;
                    }
                    if q == '`' {
                        chars.next();
                    }
                }
            }
            '#' => {
                while chars.peek().is_some_and(|&n| n != '\n') {
                    chars.next();
                }
            }
            '<' if chars.peek() == Some(&'#') => {
                chars.next();
                while let Some(b) = chars.next() {
                    if b == '#' && chars.peek() == Some(&'>') {
                        return true;
                    }
                }
            }
            '@' if matches!(chars.peek(), Some('\'' | '"')) => {
                let mut probe = chars.clone();
                let _q = probe.next();
                loop {
                    match probe.next() {
                        Some(' ' | '\t' | '\r') => continue,
                        Some('\n') => return true,
                        _ => break,
                    }
                }
            }
            _ => {}
        }
    }
    let t = tokens(cmd);
    let has_do_brace = t
        .windows(2)
        .any(|w| w[0].eq_ignore_ascii_case("do") && w[1] == "{");
    let has_until_paren = t
        .windows(2)
        .any(|w| w[0].eq_ignore_ascii_case("until") && w[1] == "(");
    has_do_brace && has_until_paren
}

/// Tokenise a PowerShell command line into words and structural separators.
///
/// Drops `#` line comments and `<# ... #>` block comments outside quotes,
/// respects `@'...'@`/`@"..."@` here-strings, preserves `${var}` as one token,
/// treats `{`, `}`, `(`, `)`, `;`, `|`, `&`, `<`, `>`, `\n` as separators,
/// and splits a leading unary `!` off `!(...)` or `!Test-Path`.
pub(crate) fn tokens(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = cmd.chars().peekable();
    let flush = |cur: &mut String, quoted: &mut bool, out: &mut Vec<String>| {
        if !cur.is_empty() || *quoted {
            out.push(std::mem::take(cur));
            *quoted = false;
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '@' if !quoted && matches!(chars.peek(), Some('\'' | '"')) => {
                let q = *chars.peek().unwrap();
                if take_here_string(&mut chars, q, &mut cur) {
                    quoted = true;
                } else {
                    cur.push('@');
                }
            }
            '<' if !quoted && chars.peek() == Some(&'#') => {
                flush(&mut cur, &mut quoted, &mut out);
                chars.next();
                while let Some(b) = chars.next() {
                    if b == '#' && chars.peek() == Some(&'>') {
                        chars.next();
                        break;
                    }
                }
            }
            '\'' => {
                quoted = true;
                while let Some(q) = chars.next() {
                    if q == '\'' && chars.peek() == Some(&'\'') {
                        chars.next();
                        cur.push('\'');
                    } else if q == '\'' {
                        break;
                    } else {
                        cur.push(q);
                    }
                }
            }
            '"' => {
                quoted = true;
                while let Some(q) = chars.next() {
                    if q == '"' {
                        break;
                    }
                    if q == '`' {
                        if let Some(n) = chars.next() {
                            cur.push(n);
                        }
                    } else {
                        cur.push(q);
                    }
                }
            }
            '`' => {
                if let Some(n) = chars.next().filter(|&n| n != '\n' && n != '\r') {
                    cur.push(n);
                }
            }
            '#' if cur.is_empty() && !quoted => {
                while chars.peek().is_some_and(|&n| n != '\n') {
                    chars.next();
                }
            }
            '$' if chars.peek() == Some(&'{') => {
                cur.push('$');
                for b in chars.by_ref() {
                    cur.push(b);
                    if b == '}' {
                        break;
                    }
                }
            }
            '!' if cur.is_empty() && !quoted => out.push("!".to_string()),
            c if c.is_whitespace() && c != '\n' => flush(&mut cur, &mut quoted, &mut out),
            c if is_sep_char(c) => {
                flush(&mut cur, &mut quoted, &mut out);
                let mut op = String::from(c);
                if let Some(&n) = chars.peek() {
                    if matches!(
                        [c, n],
                        ['&', '&'] | ['|', '|'] | ['>', '>'] | ['>', '&'] | ['&', '>'] | ['<', '<']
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
    flush(&mut cur, &mut quoted, &mut out);
    out
}

/// Indices of tokens in PowerShell command position.
pub(crate) fn command_words(t: &[String]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut start = true;
    let mut redirect_target = false;
    for (i, w) in t.iter().enumerate() {
        if redirect_target {
            redirect_target = false;
            continue;
        }
        if is_sep_tok(w) {
            if w.contains('<') || w.contains('>') {
                redirect_target = !w.ends_with('&') || w == ">&";
            } else {
                start = true;
            }
            continue;
        }
        if start {
            out.push(i);
            let low = w.to_ascii_lowercase();
            if !matches!(
                low.as_str(),
                "do" | "else" | "try" | "finally" | "!" | "-not" | "&" | "."
            ) {
                start = false;
            }
        }
    }
    out
}

/// Extract inline script text from `powershell -Command "..."` / `pwsh -c "..."`.
pub(crate) fn unwrap_commands(cmd: &str) -> Vec<String> {
    let t = tokens(cmd);
    let mut out = Vec::new();
    for i in command_words(&t).into_iter().filter(|&i| is_ps_exe(&t[i])) {
        let mut j = i + 1;
        while j < t.len() && !is_stmt_end(&t[j]) {
            let low = t[j].to_ascii_lowercase();
            if matches!(low.as_str(), "-command" | "-c") {
                let rest: Vec<&str> = t[j + 1..]
                    .iter()
                    .take_while(|w| !is_stmt_end(w))
                    .map(String::as_str)
                    .collect();
                if !rest.is_empty() {
                    out.push(rest.join(" "));
                }
                break;
            }
            j += if is_ps_valued_flag(&low) { 2 } else { 1 };
        }
    }
    out
}

/// Extract `.ps1` script paths invoked by `powershell`/`pwsh` or directly.
pub(crate) fn script_paths(cmd: &str) -> Vec<String> {
    let t = tokens(cmd);
    let mut paths = Vec::new();
    for i in command_words(&t) {
        if !is_ps_exe(&t[i]) {
            if t[i].to_ascii_lowercase().ends_with(".ps1") {
                paths.push(t[i].clone());
            }
            continue;
        }
        let mut j = i + 1;
        while j < t.len() && !is_stmt_end(&t[j]) {
            let low = t[j].to_ascii_lowercase();
            if matches!(low.as_str(), "-command" | "-c") {
                break;
            }
            if matches!(low.as_str(), "-file" | "-f") {
                if let Some(p) = t.get(j + 1).filter(|p| !is_sep_tok(p)) {
                    paths.push(p.clone());
                }
                break;
            }
            if !t[j].starts_with('-') && low.ends_with(".ps1") {
                paths.push(t[j].clone());
                break;
            }
            j += if is_ps_valued_flag(&low) { 2 } else { 1 };
        }
    }
    paths
}

/// Parse duration in seconds from `Start-Sleep` arguments, supporting
/// unambiguous PowerShell parameter prefixes (`-Milli`, `-Ms`, `-Sec`, `:val`).
pub(crate) fn start_sleep_secs(args: &[String]) -> Option<u64> {
    let (mut i, mut ms_mode, mut raw) = (0, false, None);
    while i < args.len() {
        let (flag, inline) = match args[i].split_once(':') {
            Some((f, v)) if f.starts_with('-') => (f, Some(v)),
            _ => (args[i].as_str(), None),
        };
        let low = flag.to_ascii_lowercase();
        if low.len() >= 2 && "-seconds".starts_with(&low) {
            raw = inline.or_else(|| args.get(i + 1).map(String::as_str));
            break;
        }
        if low.len() >= 2 && ("-milliseconds".starts_with(&low) || low == "-ms") {
            raw = inline.or_else(|| args.get(i + 1).map(String::as_str));
            ms_mode = true;
            break;
        }
        if !args[i].starts_with('-') {
            raw = Some(args[i].as_str());
            break;
        }
        i += 1;
    }
    let val: f64 = raw?.parse().ok()?;
    let secs = if ms_mode { val / 1000.0 } else { val };
    (val.is_finite() && val >= 0.0 && secs < 1e12).then(|| secs.ceil() as u64)
}

fn is_thread_sleep(tok: &str) -> bool {
    matches!(
        tok.to_ascii_lowercase().as_str(),
        "[threading.thread]::sleep" | "[system.threading.thread]::sleep"
    )
}

fn thread_sleep_secs(t: &[String], i: usize) -> Option<u64> {
    if t.get(i + 1).map(String::as_str) != Some("(") {
        return None;
    }
    let val: f64 = t.get(i + 2)?.parse().ok()?;
    let secs = val / 1000.0;
    (val.is_finite() && val >= 0.0 && secs < 1e12).then(|| secs.ceil() as u64)
}

/// True when the command starts with a PowerShell `Start-Sleep` or
/// `[Threading.Thread]::Sleep(...)` lasting at least [`TIMER_SECS`].
pub(crate) fn is_timer(cmd: &str) -> bool {
    let t = tokens(cmd);
    let Some(&first) = command_words(&t).first() else {
        return false;
    };
    if is_thread_sleep(&t[first]) {
        return thread_sleep_secs(&t, first).is_some_and(|s| s >= TIMER_SECS);
    }
    if !t[first].eq_ignore_ascii_case("start-sleep") {
        return false;
    }
    let args: Vec<String> = t[first + 1..]
        .iter()
        .take_while(|w| !is_sep_tok(w))
        .cloned()
        .collect();
    start_sleep_secs(&args).is_some_and(|s| s >= TIMER_SECS)
}

/// True when the command's last step is a non-piped `Start-Sleep` or
/// `[Threading.Thread]::Sleep(...)`.
pub(crate) fn ends_in_start_sleep(cmd: &str) -> bool {
    let t = tokens(cmd);
    let pos = command_words(&t);
    let Some(&last) = pos.last() else {
        return false;
    };
    let i = if t[last].eq_ignore_ascii_case("start-sleep") || is_thread_sleep(&t[last]) {
        last
    } else if pos.len() >= 2
        && is_thread_sleep(&t[pos[pos.len() - 2]])
        && t.get(pos[pos.len() - 2] + 1).map(String::as_str) == Some("(")
        && last == pos[pos.len() - 2] + 2
    {
        pos[pos.len() - 2]
    } else {
        return false;
    };
    t[..i]
        .iter()
        .rev()
        .find(|w| is_sep_tok(w))
        .is_none_or(|op| op != "|")
}

/// PowerShell `Set-Location` / `sl` targets in command position.
pub(crate) fn cd_dirs(cmd: &str) -> Vec<String> {
    let t = tokens(cmd);
    let mut out = Vec::new();
    for i in command_words(&t) {
        if t[i].eq_ignore_ascii_case("set-location") || t[i].eq_ignore_ascii_case("sl") {
            let j = i + 1 + usize::from(t.get(i + 1).is_some_and(|w| is_path_flag(w)));
            if let Some(d) = t.get(j) {
                if !is_sep_tok(d) && !d.starts_with('-') && !d.is_empty() {
                    out.push(d.clone());
                }
            }
        }
    }
    out
}

/// True when `cmd` is a PowerShell wait: `Wait-Process`, `Wait-Job`,
/// `Get-Content ... -Wait`, `do ... until`, `while` with `Start-Sleep`/
/// `Test-Path`/`Select-String`, or `for`/`foreach`/`ForEach-Object` with
/// `Start-Sleep` and a termination branch (`break`/`exit`/`return`).
pub(crate) fn is_wait_flat(cmd: &str) -> bool {
    let t = tokens(cmd);
    let pos = command_words(&t);
    let has = |name: &str| pos.iter().any(|&i| t[i].eq_ignore_ascii_case(name));
    let has_sleep =
        has("start-sleep") || has("sleep") || pos.iter().any(|&i| is_thread_sleep(&t[i]));
    let has_exit = has("break") || has("exit") || has("return");
    let has_poll_cond = has_sleep || has("test-path") || has("select-string");
    let has_wait_flag = |ci: usize| {
        t[ci + 1..].iter().take_while(|w| !is_sep_tok(w)).any(|w| {
            let low = w.to_ascii_lowercase();
            low == "-wait" || low == "-wai" || low == "-wa"
        })
    };

    has("wait-process")
        || has("wait-job")
        || (has("do") && has("until") && has_poll_cond)
        || (has("while") && has_poll_cond)
        || ((has("for") || has("foreach") || has("foreach-object")) && has_sleep && has_exit)
        || pos.iter().copied().any(|ci| {
            matches!(
                t[ci].to_ascii_lowercase().as_str(),
                "get-content" | "gc" | "cat" | "receive-job" | "rcjb"
            ) && has_wait_flag(ci)
        })
}
