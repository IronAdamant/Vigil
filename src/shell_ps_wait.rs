//! PowerShell `FileWait` extraction (`Select-String` and `Test-Path` wait loops)
//! and `$env:` variable expansion for [`crate::shell_ps`].

use crate::shell::{Env, FileWait};
use crate::shell_ps::{command_words, is_path_flag, is_sep_char, is_sep_tok, is_wait_flat, tokens};

/// Skip a POSIX heredoc (`<<'EOF'`, `<<\EOF`, `<<-EOF`, etc.) in `chars`
/// if `chars` sits right after `<<`. Returns whether a heredoc was consumed
/// so `<#` or `@'` inside a Bash heredoc body are never misread.
fn skip_bash_heredoc(chars: &mut std::iter::Peekable<std::str::Chars>) -> bool {
    let mut probe = chars.clone();
    if probe.peek() == Some(&'-') {
        probe.next();
    }
    while matches!(probe.peek(), Some(' ' | '\t')) {
        probe.next();
    }
    let mut quote: Option<char> = None;
    let mut delim = String::new();
    while let Some(&c) = probe.peek() {
        if quote.is_none() && (c.is_whitespace() || is_sep_char(c)) {
            break;
        }
        if quote == Some(c) {
            probe.next();
            quote = None;
        } else if quote.is_none() && (c == '\'' || c == '"') {
            probe.next();
            quote = Some(c);
        } else if quote.is_none() && c == '\\' {
            probe.next();
            if let Some(esc) = probe.next() {
                delim.push(esc);
            }
        } else {
            delim.push(c);
            probe.next();
        }
    }
    if delim.is_empty() {
        return false;
    }
    for c in probe.by_ref() {
        if c == '\n' {
            break;
        }
    }
    let mut line = String::new();
    for c in probe.by_ref() {
        if c == '\n' {
            if line.trim_end_matches('\r').trim_start_matches('\t') == delim {
                *chars = probe;
                return true;
            }
            line.clear();
        } else {
            line.push(c);
        }
    }
    if line.trim_end_matches('\r').trim_start_matches('\t') == delim {
        *chars = probe;
        return true;
    }
    false
}

/// Scan `cmd` for PowerShell-specific syntax outside quotes (`<# ... #>` block
/// comments, `@'...'@`/`@"..."@` here-strings, or unnested backtick-escaped
/// double quotes `` `" ``). Returns `(found_ps_syntax, quotes_balanced)`.
fn scan_ps_syntax(cmd: &str, backslash_escapes: bool) -> (bool, bool) {
    let mut found = false;
    let mut balanced = true;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                let mut closed = false;
                while let Some(q) = chars.next() {
                    if q == '\'' && chars.peek() == Some(&'\'') {
                        chars.next();
                    } else if q == '\'' {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    balanced = false;
                }
            }
            '"' => {
                let mut closed = false;
                let mut in_backtick = false;
                while let Some(q) = chars.next() {
                    if q == '"' {
                        closed = true;
                        break;
                    }
                    if backslash_escapes && q == '\\' {
                        chars.next();
                    } else if q == '`' {
                        if chars.peek() == Some(&'"') {
                            if !in_backtick {
                                found = true;
                                chars.next();
                            } else {
                                // Closing backtick of a Bash `cmd` substitution.
                                in_backtick = false;
                            }
                        } else if !in_backtick {
                            let mut look = chars.clone();
                            let first = look.next();
                            let second = look.peek().copied();
                            let is_ps_esc = matches!(
                                first,
                                Some(
                                    'n' | 'r'
                                        | 't'
                                        | '0'
                                        | 'a'
                                        | 'b'
                                        | 'f'
                                        | 'v'
                                        | '`'
                                        | '$'
                                        | '\''
                                )
                            ) && !second.is_some_and(char::is_alphanumeric);
                            if is_ps_esc {
                                chars.next();
                            } else {
                                in_backtick = true;
                            }
                        } else {
                            in_backtick = false;
                        }
                    }
                }
                if !closed {
                    balanced = false;
                }
            }
            '#' => {
                while chars.peek().is_some_and(|&n| n != '\n') {
                    chars.next();
                }
            }
            '<' if chars.peek() == Some(&'<') => {
                chars.next();
                if chars.peek() != Some(&'<') {
                    skip_bash_heredoc(&mut chars);
                }
            }
            '<' if chars.peek() == Some(&'#') => {
                chars.next();
                while let Some(b) = chars.next() {
                    if b == '#' && chars.peek() == Some(&'>') {
                        chars.next();
                        found = true;
                        break;
                    }
                }
            }
            '@' if matches!(chars.peek(), Some('\'' | '"')) => {
                let mut probe = chars.clone();
                let q = probe.next().unwrap();
                let mut nl = false;
                loop {
                    match probe.next() {
                        Some(' ' | '\t' | '\r') => continue,
                        Some('\n') => {
                            nl = true;
                            break;
                        }
                        _ => break,
                    }
                }
                if nl {
                    found = true;
                    chars = probe;
                    let mut line_start = true;
                    while let Some(b) = chars.next() {
                        if line_start && b == q && chars.peek() == Some(&'@') {
                            chars.next();
                            break;
                        }
                        line_start = b == '\n';
                    }
                }
            }
            _ => {}
        }
    }
    (found, balanced)
}

/// True when `cmd` uses PowerShell-specific syntax (`<# ... #>` block comments,
/// `@'...'@`/`@"..."@` here-strings, backtick-escaped `"..."` quotes `` `" ``,
/// or command-position `do { ... } until (...)` incl. Allman newlines) that
/// must not be fed to the POSIX bash tokeniser. Respects Bash `\"` escapes,
/// `` `cmd` `` substitutions, and heredocs so Bash commands stay on POSIX.
pub(crate) fn is_powershell_syntax(cmd: &str) -> bool {
    let (ps_bash, balanced_bash) = scan_ps_syntax(cmd, true);
    if ps_bash {
        return true;
    }
    // If Bash `\"` escaping left quotes unbalanced (e.g. Windows path `"C:\work\"`
    // before `<# ... #>`), re-scan with PowerShell quoting where `\` is literal.
    if !balanced_bash {
        let (ps_ps, balanced_ps) = scan_ps_syntax(cmd, false);
        if ps_ps && balanced_ps {
            return true;
        }
    }
    let t = tokens(cmd);
    let pos = command_words(&t);
    let next_non_nl = |idx: usize| -> Option<&str> {
        t[idx + 1..].iter().map(String::as_str).find(|&w| w != "\n")
    };
    let has_do_brace = pos
        .iter()
        .copied()
        .any(|i| t[i].eq_ignore_ascii_case("do") && next_non_nl(i) == Some("{"));
    let has_until_paren = pos
        .iter()
        .copied()
        .any(|i| t[i].eq_ignore_ascii_case("until") && next_non_nl(i) == Some("("));
    has_do_brace && has_until_paren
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
        if !after
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case("env:"))
        {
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
