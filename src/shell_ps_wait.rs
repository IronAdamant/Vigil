//! PowerShell `FileWait` extraction (`Select-String` and `Test-Path` wait loops)
//! and `$env:` variable expansion for [`crate::shell_ps`].

use crate::shell::{Env, FileWait};
use crate::shell_ps::{command_words, is_path_flag, is_sep_tok, is_wait_flat, tokens};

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
