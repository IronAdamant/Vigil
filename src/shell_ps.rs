//! PowerShell wait, timer and file-wait pattern recognition for [`crate::shell`].
//!
//! Recognises PowerShell cmdlets and loop idioms (`Wait-Process`, `Wait-Job`,
//! `Start-Sleep`, `Select-String` polling loops, `while (... Test-Path ...)`,
//! `Get-Content ... -Wait`, and `powershell`/`pwsh -Command` wrappers) without
//! executing anything.

use crate::shell::{Env, FileWait, TIMER_SECS};

fn is_sep_char(c: char) -> bool {
    matches!(
        c,
        ';' | '|' | '&' | '(' | ')' | '{' | '}' | '<' | '>' | '\n'
    )
}

fn is_sep_tok(t: &str) -> bool {
    !t.is_empty() && t.chars().all(is_sep_char)
}

fn is_stmt_end(t: &str) -> bool {
    matches!(t, ";" | "|" | "&&" | "||" | "\n" | "{" | "}" | "(" | ")")
}

fn is_path_flag(w: &str) -> bool {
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

/// Tokenise a PowerShell command line into words and structural separators.
///
/// Drops `#` comments outside quotes, preserves `${var}` as a single token,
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
fn command_words(t: &[String]) -> Vec<usize> {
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

/// Parse duration in seconds from `Start-Sleep` arguments.
pub(crate) fn start_sleep_secs(args: &[String]) -> Option<u64> {
    let (mut i, mut ms_mode, mut raw) = (0, false, None);
    while i < args.len() {
        let low = args[i].to_ascii_lowercase();
        if matches!(low.as_str(), "-seconds" | "-s") {
            raw = args.get(i + 1).map(String::as_str);
            break;
        }
        if matches!(low.as_str(), "-milliseconds" | "-ms" | "-m") {
            raw = args.get(i + 1).map(String::as_str);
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

/// True when the command starts with a PowerShell `Start-Sleep` lasting at
/// least [`TIMER_SECS`].
pub(crate) fn is_timer(cmd: &str) -> bool {
    let t = tokens(cmd);
    let Some(&first) = command_words(&t).first() else {
        return false;
    };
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

/// True when the command's last step is a non-piped `Start-Sleep`.
pub(crate) fn ends_in_start_sleep(cmd: &str) -> bool {
    let t = tokens(cmd);
    let Some(&i) = command_words(&t).last() else {
        return false;
    };
    if !t[i].eq_ignore_ascii_case("start-sleep") {
        return false;
    }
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
    let has_sleep = has("start-sleep") || has("sleep");
    let has_exit = has("break") || has("exit") || has("return");

    has("wait-process")
        || has("wait-job")
        || (has("do") && has("until"))
        || (has("while") && (has_sleep || has("test-path") || has("select-string")))
        || ((has("for") || has("foreach") || has("foreach-object")) && has_sleep && has_exit)
        || pos.iter().copied().any(|ci| {
            matches!(
                t[ci].to_ascii_lowercase().as_str(),
                "get-content" | "gc" | "cat"
            ) && t[ci + 1..]
                .iter()
                .take_while(|w| !is_sep_tok(w))
                .any(|w| w.eq_ignore_ascii_case("-wait"))
        })
}

fn expand_ps_env(word: &str, env: Option<Env>) -> Option<String> {
    if !word.contains('$') {
        return Some(word.to_string());
    }
    let env = env?;
    let mut out = String::new();
    let mut rest = word;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let (braced, after) = match after.strip_prefix('{') {
            Some(r) => (true, r),
            None => (false, after),
        };
        if after.len() < 4 || !after[..4].eq_ignore_ascii_case("env:") {
            return None;
        }
        let var_rest = &after[4..];
        let end = var_rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(var_rest.len());
        let name = &var_rest[..end];
        if name.is_empty() {
            return None;
        }
        let tail = &var_rest[end..];
        let tail = if braced {
            tail.strip_prefix('}')?
        } else {
            tail
        };
        out.push_str(&env(name)?);
        rest = tail;
    }
    out.push_str(rest);
    Some(out)
}

fn awaits_arrival(t: &[String], ci: usize, has_gc_wait: bool) -> bool {
    if has_gc_wait && t[..ci].iter().rev().any(|w| w == "|") {
        return true;
    }
    for k in (ci.saturating_sub(4)..ci).rev() {
        let w = t[k].as_str();
        if w == "!" || w.eq_ignore_ascii_case("-not") || w.eq_ignore_ascii_case("until") {
            return true;
        }
        if w.eq_ignore_ascii_case("if") {
            return t[ci..].iter().any(|x| {
                x.eq_ignore_ascii_case("break")
                    || x.eq_ignore_ascii_case("exit")
                    || x.eq_ignore_ascii_case("return")
            });
        }
        if w.eq_ignore_ascii_case("while") {
            return false;
        }
    }
    false
}

fn gc_wait_files(t: &[String], pos: &[usize]) -> Vec<String> {
    let mut files = Vec::new();
    for &ci in pos {
        if !matches!(
            t[ci].to_ascii_lowercase().as_str(),
            "get-content" | "gc" | "cat"
        ) {
            continue;
        }
        let slice: Vec<&str> = t[ci + 1..]
            .iter()
            .take_while(|w| !is_sep_tok(w))
            .map(String::as_str)
            .collect();
        if !slice.iter().any(|w| w.eq_ignore_ascii_case("-wait")) {
            continue;
        }
        let mut i = 0;
        while i < slice.len() {
            let w = slice[i];
            if is_path_flag(w) {
                if let Some(&f) = slice.get(i + 1) {
                    files.push(f.to_string());
                }
                i += 2;
            } else if matches!(
                w.to_ascii_lowercase().as_str(),
                "-tail" | "-totalcount" | "-encoding" | "-delimiter"
            ) {
                i += 2;
            } else {
                if !w.starts_with('-') {
                    files.push(w.to_string());
                }
                i += 1;
            }
        }
    }
    files
}

fn select_string_wait(
    t: &[String],
    si: usize,
    gc_files: Vec<String>,
    env: Option<Env>,
) -> Option<FileWait> {
    if !awaits_arrival(t, si, !gc_files.is_empty()) {
        return None;
    }
    let (mut pattern, mut files, mut i) = (None, Vec::new(), si + 1);
    while i < t.len() && !is_sep_tok(&t[i]) {
        let w = &t[i];
        let wl = w.to_ascii_lowercase();
        if wl == "-notmatch" {
            return None;
        }
        if wl == "-pattern" {
            pattern = t.get(i + 1).cloned();
            i += 2;
        } else if is_path_flag(w) {
            if let Some(f) = t.get(i + 1) {
                files.push(f.clone());
            }
            i += 2;
        } else if matches!(
            wl.as_str(),
            "-context" | "-encoding" | "-exclude" | "-include" | "-culture"
        ) {
            i += 2;
        } else {
            if !w.starts_with('-') {
                if pattern.is_none() {
                    pattern = Some(w.clone());
                } else {
                    files.push(w.clone());
                }
            }
            i += 1;
        }
    }
    if files.is_empty() {
        files = gc_files;
    }
    let pattern = pattern?;
    if files.is_empty() || files.iter().any(|f| f.contains('*')) {
        return None;
    }
    let named = files
        .iter()
        .map(|f| expand_ps_env(f, env))
        .collect::<Option<Vec<_>>>()?;
    Some(FileWait {
        pattern,
        files: named,
    })
}

fn test_path_wait(t: &[String], ti: usize, env: Option<Env>) -> Option<FileWait> {
    if !awaits_arrival(t, ti, false) {
        return None;
    }
    let (mut file, mut i) = (None, ti + 1);
    while i < t.len() && !is_sep_tok(&t[i]) {
        let w = &t[i];
        if is_path_flag(w) {
            file = t.get(i + 1).cloned();
            break;
        }
        if matches!(
            w.to_ascii_lowercase().as_str(),
            "-pathtype" | "-filter" | "-include" | "-exclude"
        ) {
            i += 2;
        } else if !w.starts_with('-') {
            file = Some(w.clone());
            break;
        } else {
            i += 1;
        }
    }
    let f = file.filter(|f| !f.contains('*'))?;
    Some(FileWait {
        pattern: String::new(),
        files: vec![expand_ps_env(&f, env)?],
    })
}

/// Extract the file and pattern from a PowerShell `Select-String` or
/// `Test-Path` wait loop.
pub(crate) fn file_wait_flat(cmd: &str, env: Option<Env>) -> Option<FileWait> {
    if !is_wait_flat(cmd) {
        return None;
    }
    let t = tokens(cmd);
    let pos = command_words(&t);
    if let Some(&si) = pos
        .iter()
        .find(|&&i| t[i].eq_ignore_ascii_case("select-string"))
    {
        return select_string_wait(&t, si, gc_wait_files(&t, &pos), env);
    }
    if let Some(&ti) = pos
        .iter()
        .find(|&&i| t[i].eq_ignore_ascii_case("test-path"))
    {
        return test_path_wait(&t, ti, env);
    }
    None
}
