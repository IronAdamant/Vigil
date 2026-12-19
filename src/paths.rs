//! Paths as agents write them and as the OS reports them.
//!
//! On macOS and Linux both are the same `/` paths and every function here is
//! the plain string test it replaced. On Windows the OS reports
//! `C:\Users\me\x`, a hook's `cwd` is the same, and a command run by Git Bash
//! names files the MSYS way (`/c/Users/me/x`, `/tmp/x.log`, `C:/Users/me/x`):
//! `native` turns those into the form Windows reports, and comparisons
//! ignore case and the direction of the separators.

/// An absolute path, in any form an agent or the OS writes on this system.
pub fn is_abs(p: &str) -> bool {
    if cfg!(windows) {
        let b = p.as_bytes();
        p.starts_with('/')
            || p.starts_with('\\')
            || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && is_sep(b[2] as char))
    } else {
        p.starts_with('/')
    }
}

fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// The path in the form this system reports paths. Unchanged on Unix. On
/// Windows: `/c/x` and `/cygdrive/c/x` are drive `C:`, `/tmp` is the
/// temporary folder (as Git Bash mounts it), `/` becomes `\`, and a
/// trailing separator goes. Other MSYS paths (`/usr/bin/x`, `/dev/null`)
/// have no Windows form and are returned as they are.
pub fn native(p: &str) -> String {
    if !cfg!(windows) {
        return p.to_string();
    }
    let p = strip_verbatim(p);
    let back = |s: &str| s.replace('/', "\\");
    let trim = |mut s: String| {
        while s.len() > 3 && s.ends_with('\\') {
            s.pop();
        }
        s
    };
    if let Some(rest) = p.strip_prefix('/') {
        let rest = rest.strip_prefix("cygdrive/").unwrap_or(rest);
        let (first, tail) = match rest.split_once('/') {
            Some((a, b)) => (a, b),
            None => (rest, ""),
        };
        if first.len() == 1 && first.as_bytes()[0].is_ascii_alphabetic() {
            return trim(format!("{}:\\{}", first.to_ascii_uppercase(), back(tail)));
        }
        if first == "tmp" {
            let t = std::env::temp_dir().to_string_lossy().into_owned();
            return trim(format!("{}\\{}", t.trim_end_matches('\\'), back(tail)));
        }
        return p.to_string();
    }
    let mut s = back(p);
    // An upper-case drive letter, as Windows reports it.
    if s.len() >= 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
        let d = s[..1].to_ascii_uppercase();
        s.replace_range(..1, &d);
    }
    trim(s)
}

/// Without the `\\?\` prefix `std::fs::canonicalize` adds on Windows.
fn strip_verbatim(p: &str) -> &str {
    if !cfg!(windows) {
        return p;
    }
    match p.strip_prefix(r"\\?\") {
        Some(rest) if rest.starts_with("UNC\\") => p,
        Some(rest) => rest,
        None => p,
    }
}

/// `base` then `rel`, in this system's form.
pub fn join(base: &str, rel: &str) -> String {
    if cfg!(windows) {
        let b = native(base);
        format!("{}\\{}", b.trim_end_matches('\\'), rel.replace('/', "\\"))
    } else {
        format!("{}/{rel}", base.trim_end_matches('/'))
    }
}

/// The path with links resolved when it exists, else through the nearest
/// ancestor folder that exists; in this system's form. On Windows a short
/// name on the way (`RUNNER~1` for `runneradmin`) becomes the name the OS
/// reports; on macOS `/tmp/...` and `/var/...` become `/private/tmp/...`
/// and `/private/var/...` even before the leaf file exists.
pub fn real(p: &str) -> String {
    let n = native(p);
    let full = std::path::Path::new(&n);
    let mut at = full;
    loop {
        if let Ok(c) = std::fs::canonicalize(at) {
            return match full.strip_prefix(at) {
                Ok(rest) if !rest.as_os_str().is_empty() => native(&c.join(rest).to_string_lossy()),
                _ => native(&c.to_string_lossy()),
            };
        }
        match at.parent() {
            Some(up) if !up.as_os_str().is_empty() => at = up,
            _ => return n,
        }
    }
}

fn trim_unix(s: &str) -> &str {
    let t = s.trim_end_matches('/');
    if t.is_empty() && s.starts_with('/') {
        "/"
    } else {
        t
    }
}

/// The same file or folder name (on Windows: whatever the case and the
/// separators; on Unix: ignoring redundant trailing `/`).
pub fn same(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        native(a).eq_ignore_ascii_case(&native(b))
    } else {
        trim_unix(a) == trim_unix(b)
    }
}

/// `p` is `dir` or lies inside it.
pub fn within(p: &str, dir: &str) -> bool {
    if cfg!(windows) {
        let (p, d) = (
            native(p).to_ascii_lowercase(),
            native(dir).to_ascii_lowercase(),
        );
        let d = d.trim_end_matches('\\');
        !d.is_empty() && (p == d || p.starts_with(&format!("{d}\\")))
    } else {
        let (p, d) = (trim_unix(p), trim_unix(dir));
        if d.is_empty() {
            return false;
        }
        if d == "/" {
            return p.starts_with('/');
        }
        p == d || p.starts_with(&format!("{d}/"))
    }
}

/// The last part of a path: a program's name from its path.
pub fn file_name(p: &str) -> &str {
    p.rsplit(is_sep).next().unwrap_or("")
}

/// The user's home folder: `HOME`, on Windows else `USERPROFILE`. Empty when
/// neither is set.
pub fn home() -> String {
    let h = std::env::var("HOME").unwrap_or_default();
    if h.is_empty() && cfg!(windows) {
        return std::env::var("USERPROFILE").unwrap_or_default();
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_missing_file_is_resolved_through_its_folder() {
        let dir = std::env::temp_dir();
        let dir = dir.to_string_lossy();
        let missing = join(&dir, r"vigil-no-such-folder\out.log");
        assert_eq!(
            real(&missing),
            join(&real(&dir), r"vigil-no-such-folder\out.log")
        );
        assert_eq!(real(r"Q:\nowhere\x"), r"Q:\nowhere\x");
    }

    #[cfg(unix)]
    #[test]
    fn unix_paths_are_left_alone() {
        assert!(is_abs("/a/b") && !is_abs("a/b") && !is_abs("C:/x"));
        assert_eq!(native("/tmp/x.log"), "/tmp/x.log");
        assert_eq!(join("/a/b/", "c/d"), "/a/b/c/d");
        assert!(same("/a/b", "/a/b") && same("/a/b/", "/a/b") && !same("/a/b", "/A/b"));
        assert!(within("/a/b/c", "/a/b") && within("/a/b", "/a/b") && !within("/a/bc", "/a/b"));
        assert!(within("/var/folders/x/T/sub", "/var/folders/x/T/"));
        assert!(within("/var/folders/x/T", "/var/folders/x/T/"));
        assert!(!within("/var/folders/x/T2", "/var/folders/x/T/"));
        assert!(within("/a/b", "/") && within("/", "/") && !within("rel", "/"));
        assert!(!within("/a", ""));
        assert_eq!(file_name("/usr/local/bin/vigil"), "vigil");
    }

    #[cfg(unix)]
    #[test]
    fn unix_missing_file_resolves_symlinked_ancestor() {
        let dir = std::env::temp_dir().join(format!("vigil-real-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("real_dir");
        let link = dir.join("link_dir");
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let missing = link.join("missing_sub").join("out.log");
        let expected = std::fs::canonicalize(&target)
            .unwrap()
            .join("missing_sub")
            .join("out.log");
        assert_eq!(
            real(&missing.to_string_lossy()),
            expected.to_string_lossy().as_ref()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_forms_meet() {
        assert!(is_abs(r"C:\x") && is_abs("d:/x") && is_abs("/c/x") && !is_abs("x/y"));
        assert_eq!(
            native("/d/Coding Projects/Vigil/"),
            r"D:\Coding Projects\Vigil"
        );
        assert_eq!(native("d:/a/b"), r"D:\a\b");
        assert_eq!(native(r"\\?\C:\a\b"), r"C:\a\b");
        assert_eq!(native("/cygdrive/c/a"), r"C:\a");
        assert_eq!(native("/c"), "C:\\");
        assert_eq!(native("/dev/null"), "/dev/null");
        let tmp = std::env::temp_dir().to_string_lossy().into_owned();
        assert_eq!(
            native("/tmp/x.log"),
            format!("{}\\x.log", tmp.trim_end_matches('\\'))
        );
        assert_eq!(join(r"C:\a", "logs/x.log"), r"C:\a\logs\x.log");
        assert!(same(r"C:\Users\Me\x", "/c/users/me/x/"));
        assert!(within(r"C:\a\b\c.txt", "c:/a/b") && !within(r"C:\a\bc", r"C:\a\b"));
        assert_eq!(file_name(r"C:\tools\vigil.exe"), "vigil.exe");
        assert_eq!(file_name("/usr/bin/bash"), "bash");
    }
}
