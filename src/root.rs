//! Dynamic project-root resolution, Windows device-path refusal, and `$HOME` /
//! filesystem-root guard, wired to the embedded Velum 0.3.4 `velum::root` core.
//!
//! Why this exists: multi-workspace hosts (such as Antigravity) frequently put
//! `$HOME` at `workspacePaths[0]` and the actual repository at `[1]`. Anchoring
//! a tool to `$HOME` or a filesystem root causes wrong scoping, while Windows
//! device paths (`CONIN$`, `\\.\NUL`, `\\?\CON`) can hang or bypass guards if
//! not rejected before `$HOME`/root or `exists()` checks.

use crate::velum::root::{self as vroot, RootError};
use std::path::{Path, PathBuf};

/// True when `path` targets a Windows device namespace (`\\.\...`, non-drive
/// `\\?\...` like `\\?\CON`) or reserved DOS device name (`CONIN$`, `CONOUT$`,
/// `CLOCK$`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`).
pub fn is_windows_device_path(path: &str) -> bool {
    vroot::is_windows_device_path(path)
}

/// Strip Windows verbatim prefixes (`\\?\C:\...`, `\\?\UNC\server\share\...`)
/// while leaving device namespace paths (`\\.\...`, `\\?\CON`) intact.
pub fn strip_verbatim(path: &str) -> String {
    vroot::strip_verbatim_prefix(Path::new(path))
        .to_string_lossy()
        .into_owned()
}

/// Detect Windows NTFS Alternate Data Streams (`file:stream`), rejecting any
/// colon outside a Windows drive prefix (`C:...`).
pub fn has_ntfs_ads(path: &str) -> bool {
    let plain = strip_verbatim(path);
    let bytes = plain.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let is_win = cfg!(windows) || has_drive || plain.starts_with(r"\\") || plain.contains('\\');
    is_win && vroot::has_ntfs_ads(Path::new(path))
}

fn collapse_segments<'a>(segs: impl Iterator<Item = &'a str>, is_abs: bool) -> Vec<&'a str> {
    let mut out: Vec<&'a str> = Vec::new();
    for seg in segs {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if out.last().is_some_and(|last| *last != "..") {
                out.pop();
            } else if !is_abs {
                out.push("..");
            }
        } else {
            out.push(seg);
        }
    }
    out
}

fn sanitize_ntfs_segment(seg: &str) -> &str {
    if seg == "." || seg == ".." {
        return seg;
    }
    seg.trim_end_matches(['.', ' '])
}

/// Normalize a path string for guard checks across Windows and POSIX forms,
/// preserving Windows device paths and drive-relative paths (`C:foo`) verbatim
/// (never rewriting `C:foo` into `C:\foo`), while stripping NTFS trailing
/// dots/spaces and collapsing lexical `.`/`..` on rooted paths.
pub fn normalize_for_guard(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_windows_device_path(trimmed) {
        return trimmed.to_string();
    }
    let plain = strip_verbatim(trimmed);
    let native = crate::paths::native(&plain);
    let bytes = native.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let is_win_style = cfg!(windows) || has_drive || native.starts_with(r"\\");
    if !is_win_style {
        if native.starts_with('/') {
            let parts = collapse_segments(native.split('/'), true);
            return if parts.is_empty() {
                "/".to_string()
            } else {
                format!("/{}", parts.join("/"))
            };
        }
        let mut s = native;
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        return s;
    }
    let back = native.replace('/', "\\");
    if let Some(unc) = back.strip_prefix(r"\\") {
        let parts = collapse_segments(unc.split('\\').map(sanitize_ntfs_segment), true);
        return if parts.is_empty() {
            r"\\".to_string()
        } else {
            format!(r"\\{}", parts.join("\\"))
        };
    }
    let b = back.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let drive = (b[0] as char).to_ascii_uppercase();
        let rest = &back[2..];
        let is_abs = rest.starts_with('\\');
        if rest.is_empty() {
            return format!("{drive}:");
        }
        let parts = collapse_segments(rest.split('\\').map(sanitize_ntfs_segment), is_abs);
        return if is_abs {
            if parts.is_empty() {
                format!("{drive}:\\")
            } else {
                format!("{drive}:\\{}", parts.join("\\"))
            }
        } else {
            format!("{drive}:{}", parts.join("\\"))
        };
    }
    if let Some(rooted) = back.strip_prefix('\\') {
        let parts = collapse_segments(rooted.split('\\').map(sanitize_ntfs_segment), true);
        return if parts.is_empty() {
            "\\".to_string()
        } else {
            format!("\\{}", parts.join("\\"))
        };
    }
    let mut s = back;
    while s.len() > 1 && s.ends_with('\\') {
        s.pop();
    }
    s
}

/// True when `norm` is a filesystem root (`/`, `C:\`, `C:`, or UNC share root
/// `\\server\share`). Always `false` for Windows device paths so they fail with
/// device refusal rather than a misleading root error.
pub fn is_filesystem_root(norm: &str) -> bool {
    let trimmed = norm.trim();
    if trimmed.is_empty() {
        return true;
    }
    if is_windows_device_path(trimmed) {
        return false;
    }
    if vroot::is_filesystem_root(Path::new(trimmed)) {
        return true;
    }
    let n = normalize_for_guard(trimmed);
    n == "/" || n == "\\" || n == r"\\" || vroot::is_filesystem_root(Path::new(&n))
}

/// True for parent user-home container directories (`C:\Users`, `/Users`, `/home`)
/// in addition to Velum's per-user `$HOME` / `C:\Users\<user>` checks.
fn is_home_container(norm: &str) -> bool {
    let slash = norm.replace('\\', "/");
    let b = slash.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let rest = &slash[2..];
        if !rest.starts_with('/') {
            return false;
        }
        let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        return segs.len() == 1 && segs[0].eq_ignore_ascii_case("users");
    }
    if slash.starts_with('/') {
        let segs: Vec<&str> = slash.split('/').filter(|s| !s.is_empty()).collect();
        return segs.len() == 1 && (segs[0].eq_ignore_ascii_case("users") || segs[0] == "home");
    }
    false
}

/// True when `norm` names the current user's `$HOME` / `USERPROFILE` or a
/// standard home-directory root (`C:\Users`, `C:\Users\<user>`, `/Users`,
/// `/Users/<user>`, `/home`, `/home/<user>`, `/root`).
pub fn is_home_root(norm: &str) -> bool {
    let trimmed = norm.trim();
    if trimmed.is_empty() || is_windows_device_path(trimmed) {
        return false;
    }
    if vroot::is_home_dir(Path::new(trimmed)) {
        return true;
    }
    let n = normalize_for_guard(trimmed);
    vroot::is_home_dir(Path::new(&n)) || is_home_container(&n)
}

/// True when `path` is refused unless `allow_home_root` is explicitly set.
pub fn is_disallowed_root(path: &str) -> bool {
    is_filesystem_root(path) || is_home_root(path)
}

/// Walk upward from `start` to find the nearest git repository root (either a
/// `.git` directory or a `.git` worktree file with a valid `gitdir:` header),
/// refusing to adopt a `.git` located directly at `$HOME` or a filesystem root
/// unless `allow_home_root`.
pub fn find_git_root(start: &Path, allow_home_root: bool) -> Option<PathBuf> {
    let found = vroot::discover_git_root(start, allow_home_root).ok()?;
    let norm = normalize_for_guard(&found.to_string_lossy());
    if !allow_home_root && is_disallowed_root(&norm) {
        return None;
    }
    Some(found)
}

fn fmt_root_err(raw: &str, err: RootError) -> String {
    match err {
        RootError::UnsafePath(msg) => format!("vigil: project_root rejected ({msg}): {raw:?}"),
        RootError::InvalidPath(msg) => format!("vigil: project_root invalid ({msg}): {raw:?}"),
        RootError::HomeDirRefused(_) | RootError::FilesystemRootRefused(_) => format!(
            "vigil: refusing project_root {raw:?}: $HOME and filesystem roots are disallowed (pass allow_home_root=true / --allow-home-root to override)"
        ),
        other => format!("vigil: project_root rejected ({other}): {raw:?}"),
    }
}

/// Validate and resolve an explicit `project_root` parameter from CLI or MCP:
/// - Unconditionally rejects empty paths, NUL bytes, Windows device paths
///   (`CONIN$`, `CONOUT$`, `CLOCK$`, `NUL`, `\\?\CON`, `\\.\NUL`, etc.), and
///   NTFS alternate data streams BEFORE `$HOME`/root or `exists()` checks
///   (even when `allow_home_root == true`).
/// - Refuses `$HOME` and filesystem roots unless `allow_home_root` is true.
/// - Resolves symlinks / Windows 8.3 short names and walks up to the nearest
///   `.git` root (directory or worktree file) when inside a repository.
pub fn resolve_project_root(raw: &str, allow_home_root: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("vigil: project_root must not be empty".into());
    }
    vroot::validate_root_path(Path::new(trimmed), allow_home_root)
        .map_err(|e| fmt_root_err(raw, e))?;
    let norm = normalize_for_guard(trimmed);
    vroot::validate_root_path(Path::new(&norm), allow_home_root)
        .map_err(|e| fmt_root_err(raw, e))?;
    if !allow_home_root && is_disallowed_root(&norm) {
        return Err(format!(
            "vigil: refusing project_root {raw:?}: $HOME and filesystem roots are disallowed (pass allow_home_root=true / --allow-home-root to override)"
        ));
    }
    let real = normalize_for_guard(&crate::paths::real(&norm));
    vroot::validate_root_path(Path::new(&real), allow_home_root)
        .map_err(|e| fmt_root_err(raw, e))?;
    if !allow_home_root && is_disallowed_root(&real) {
        return Err(format!(
            "vigil: refusing project_root {raw:?} (resolves to {real:?}): $HOME and filesystem roots are disallowed (pass allow_home_root=true / --allow-home-root to override)"
        ));
    }
    let p = Path::new(&real);
    if !p.exists() {
        return Err(format!("vigil: project_root does not exist: {raw:?}"));
    }
    match vroot::discover_git_root(p, allow_home_root) {
        Ok(git_root) => {
            let out = normalize_for_guard(&crate::paths::real(&git_root.to_string_lossy()));
            if !allow_home_root && is_disallowed_root(&out) {
                return Err(format!(
                    "vigil: refusing git root {out:?}: $HOME and filesystem roots are disallowed"
                ));
            }
            return Ok(out);
        }
        Err(RootError::NotGitRepo(_)) => {}
        Err(e) => return Err(fmt_root_err(raw, e)),
    }
    let dir = if p.is_file() {
        p.parent()
            .map(|up| normalize_for_guard(&crate::paths::real(&up.to_string_lossy())))
            .unwrap_or_else(|| real.clone())
    } else {
        real
    };
    if !allow_home_root && is_disallowed_root(&dir) {
        return Err(format!(
            "vigil: refusing project_root {dir:?}: $HOME and filesystem roots are disallowed (pass allow_home_root=true / --allow-home-root to override)"
        ));
    }
    Ok(dir)
}

/// Select the best repository root from a hook's `cwd` and `workspacePaths[]`:
/// skips Windows device paths, NTFS ADS, `$HOME`, and filesystem roots unless
/// `allow_home_root`, prefers the deepest valid git repository root via
/// `velum::root::select_workspace_root`, and falls back to the first safe
/// non-`$HOME` directory when no candidate is inside a git repository.
pub fn select_workspace_root(
    cwd: &str,
    workspace_paths: &[String],
    allow_home_root: bool,
) -> String {
    let mut safe_cands: Vec<PathBuf> = Vec::new();
    for raw in std::iter::once(cwd)
        .chain(workspace_paths.iter().map(String::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if vroot::validate_root_path(Path::new(raw), allow_home_root).is_err() {
            continue;
        }
        let norm = normalize_for_guard(raw);
        if !allow_home_root && is_disallowed_root(&norm) {
            continue;
        }
        let real = normalize_for_guard(&crate::paths::real(&norm));
        if vroot::validate_root_path(Path::new(&real), allow_home_root).is_err() {
            continue;
        }
        if !allow_home_root && is_disallowed_root(&real) {
            continue;
        }
        safe_cands.push(PathBuf::from(real));
    }
    if let Ok(git_root) = vroot::select_workspace_root(None, &safe_cands, allow_home_root) {
        let out = normalize_for_guard(&crate::paths::real(&git_root.to_string_lossy()));
        if allow_home_root || !is_disallowed_root(&out) {
            return out;
        }
    }
    safe_cands
        .into_iter()
        .next()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_home_and_filesystem_roots_including_windows_aliases() {
        for bad in [
            "/",
            r"C:\",
            "C:",
            r"D:\",
            r"\\server\share",
            r"C:\Users\alice",
            r"C:\Users\alice\",
            r"C:\Users\alice.",
            r"C:\Users\alice ",
            r"\\?\C:\Users\alice",
            r"C:\Users",
            "/Users/alice",
            "/Users",
            "/home/bob",
            "/home",
            "/root",
        ] {
            assert!(is_disallowed_root(bad), "expected disallowed: {bad}");
            assert!(
                resolve_project_root(bad, false).is_err(),
                "expected resolve refusal: {bad}"
            );
        }
        assert!(has_ntfs_ads(r"C:\Users\alice:stream"));
        assert!(resolve_project_root(r"C:\repo\dir:ads", true).is_err());
        assert!(!is_disallowed_root(r"C:\Users\alice\projects\vigil"));
        assert!(!is_disallowed_root("/home/bob/work/vigil"));
    }

    #[test]
    fn refuses_windows_device_paths_unconditionally_and_preserves_drive_relative() {
        for dev in [r"\\?\CON", "//?/CON", r"\\.\NUL", "//./NUL"] {
            assert!(is_windows_device_path(dev), "expected device: {dev}");
            assert!(
                !is_filesystem_root(dev),
                "must not look like fs root: {dev}"
            );
            for allow in [false, true] {
                let err = resolve_project_root(dev, allow).unwrap_err();
                assert!(
                    err.contains("Windows device path"),
                    "allow={allow} dev={dev}: {err}"
                );
            }
        }
        if cfg!(windows) {
            for dev in ["CONIN$", "CONOUT$", "CLOCK$", "NUL", "COM1", "LPT1"] {
                assert!(is_windows_device_path(dev), "expected device: {dev}");
                for allow in [false, true] {
                    let err = resolve_project_root(dev, allow).unwrap_err();
                    assert!(
                        err.contains("Windows device path"),
                        "allow={allow} dev={dev}: {err}"
                    );
                }
            }
        }
        assert_eq!(normalize_for_guard("C:foo"), "C:foo");
        assert_eq!(normalize_for_guard("c:foo/bar"), r"C:foo\bar");
        assert_eq!(normalize_for_guard("C:.."), "C:..");
    }

    #[test]
    fn resolves_git_dir_and_worktree_file_and_multi_workspace() {
        let base = std::env::temp_dir().join(format!("vigil-root-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let sub = repo.join("crates").join("core");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        let wt = base.join("worktree");
        let wt_sub = wt.join("src");
        std::fs::create_dir_all(&wt_sub).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();

        let resolved = resolve_project_root(&sub.to_string_lossy(), false).unwrap();
        let want_repo = normalize_for_guard(&crate::paths::real(&repo.to_string_lossy()));
        assert!(
            crate::paths::same(&resolved, &want_repo),
            "{resolved} vs {want_repo}"
        );

        let resolved_wt = resolve_project_root(&wt_sub.to_string_lossy(), false).unwrap();
        let want_wt = normalize_for_guard(&crate::paths::real(&wt.to_string_lossy()));
        assert!(
            crate::paths::same(&resolved_wt, &want_wt),
            "{resolved_wt} vs {want_wt}"
        );

        for (name, bytes) in [
            ("empty", &b""[..]),
            ("bogus", &b"not a gitdir pointer\n"[..]),
            ("blank-dir", &b"gitdir:   \n"[..]),
            ("nul", &b"gitdir: ../repo\0extra\n"[..]),
        ] {
            let fake = base.join(format!("fake-{name}"));
            let sub_f = fake.join("nested");
            std::fs::create_dir_all(&sub_f).unwrap();
            std::fs::write(fake.join(".git"), bytes).unwrap();
            assert_eq!(
                find_git_root(&sub_f, false),
                None,
                "accepted bogus .git ({name})"
            );
        }

        let picked = select_workspace_root(
            r"C:\Users\alice",
            &[r"C:\Users\alice".into(), sub.to_string_lossy().into_owned()],
            false,
        );
        assert!(crate::paths::same(&picked, &want_repo), "picked {picked}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
