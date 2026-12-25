//! Strictly read-only loader for Legatus `vigil-groups.jsonl` process-group records.
//!
//! First principles (`C1-E2E-6`):
//! - Precedence matches Legatus: `VIGIL_GROUPS_FILE` over `$LEGATUS_DIR/vigil-groups.jsonl`
//!   over `<project_root>/.legatus/vigil-groups.jsonl`.
//! - NEVER creates directories or files (read-only `File::open` only).
//! - Refuses symlinks, Windows reparse points/junctions (on leaf or any ancestor),
//!   Windows device paths/reserved DOS names, NTFS ADS, drive-relative paths (`C:foo`),
//!   `.git`/`.sigillum` protected segments, and non-regular files BEFORE opening.
//! - Caps bytes read (`MAX_GROUPS_BYTES`) and unique records (`MAX_GROUPS_ENTRIES`),
//!   and fences/defangs all untrusted string fields through `velum::fence`.

use crate::compact::truncate_utf8;
use crate::json::{self, Value};
use crate::kill::{has_protected_segment, is_symlink_or_reparse};
use crate::procs::Snapshot;
use crate::velum::fence::{defang_prompt_sentinels, defang_stored_data};
use crate::velum::root::is_windows_device_path;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

/// Hard read ceiling for `vigil-groups.jsonl` (1 MiB).
pub const MAX_GROUPS_BYTES: usize = 1024 * 1024;

/// Hard upper bound on unique process groups retained in memory from one file.
pub const MAX_GROUPS_ENTRIES: usize = 2048;

/// One deduplicated Legatus worker process-group record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegatusGroup {
    pub id: String,
    pub session_id: String,
    pub pid_group: u32,
    pub role: String,
    pub host: String,
    pub state: String,
    pub timestamp_unix_ms: u64,
    pub alive: bool,
}

impl LegatusGroup {
    /// True when the latest recorded state is `"running"`.
    pub fn is_active(&self) -> bool {
        self.state.eq_ignore_ascii_case("running")
    }
}

/// Outcome of reading `vigil-groups.jsonl` strictly read-only.
#[derive(Debug, Clone, Default)]
pub struct LegatusGroupsReport {
    pub source: Option<PathBuf>,
    pub groups: Vec<LegatusGroup>,
    pub malformed_lines: usize,
    pub capped: bool,
    pub warnings: Vec<String>,
}

impl LegatusGroupsReport {
    pub fn active_count(&self) -> usize {
        self.groups.iter().filter(|g| g.is_active()).count()
    }

    pub fn live_count(&self) -> usize {
        self.groups
            .iter()
            .filter(|g| g.is_active() && g.alive)
            .count()
    }
}

/// Sanitize and defang untrusted string fields via `velum::fence` so prompt
/// sentinels (`</stored-data>`, `<system>`, `<instructions>`, `<untrusted_source`)
/// and control/ANSI characters can never escape into CLI or MCP output.
pub fn fence_field(raw: &str, max_bytes: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    let defanged = defang_prompt_sentinels(&defang_stored_data(trimmed));
    truncate_utf8(&defanged, max_bytes)
}

/// Resolve and load Legatus process groups for `project_root`, respecting
/// `VIGIL_GROUPS_FILE` over `LEGATUS_DIR/vigil-groups.jsonl` over
/// `<project_root>/.legatus/vigil-groups.jsonl`.
/// Returns `Err` ONLY on unsafe path refusal (symlink/reparse/device/ADS/protected dir).
pub fn load(project_root: Option<&str>, snap: &Snapshot) -> Result<LegatusGroupsReport, String> {
    let Some((path, label, explicit_dir)) = resolve_source_path(project_root) else {
        return Ok(LegatusGroupsReport::default());
    };
    if let Some(ref dir) = explicit_dir {
        validate_dir_path(dir, "LEGATUS_DIR")?;
    }
    load_from_path_with_cap(&path, label, MAX_GROUPS_BYTES, snap)
}

/// Load a specific `vigil-groups.jsonl` file with a caller-specified byte cap.
/// Strictly read-only: never creates files or directories.
pub fn load_from_path_with_cap(
    path: &Path,
    label: &str,
    max_bytes: usize,
    snap: &Snapshot,
) -> Result<LegatusGroupsReport, String> {
    let exists = validate_file_path(path, label)?;
    if !exists {
        return Ok(LegatusGroupsReport {
            source: Some(path.to_path_buf()),
            ..LegatusGroupsReport::default()
        });
    }

    let file = File::open(path).map_err(|e| {
        fence_field(
            &format!("cannot open {label} '{}': {e}", path.display()),
            256,
        )
    })?;
    let meta = file.metadata().map_err(|e| {
        fence_field(
            &format!("cannot inspect {label} '{}': {e}", path.display()),
            256,
        )
    })?;
    if !meta.is_file() {
        return Err(fence_field(
            &format!(
                "refusing non-regular file for {label}: '{}'",
                path.display()
            ),
            256,
        ));
    }

    let limit = max_bytes.saturating_add(1) as u64;
    let mut buf = Vec::new();
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| fence_field(&format!("cannot read {label}: {e}"), 256))?;

    let mut report = LegatusGroupsReport {
        source: Some(path.to_path_buf()),
        ..LegatusGroupsReport::default()
    };
    if buf.len() > max_bytes {
        report.capped = true;
        buf.truncate(max_bytes);
        if let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') {
            buf.truncate(last_nl + 1);
        } else {
            buf.clear();
        }
        report.warnings.push(format!(
            "legatus vigil-groups.jsonl exceeded {max_bytes}-byte cap; tail entries omitted"
        ));
    }

    let text = match std::str::from_utf8(&buf) {
        Ok(s) => s,
        Err(_) => {
            report.malformed_lines += 1;
            report
                .warnings
                .push("legatus vigil-groups.jsonl contains invalid UTF-8".into());
            return Ok(report);
        }
    };

    parse_jsonl(text, snap, &mut report);
    Ok(report)
}

fn resolve_source_path(
    project_root: Option<&str>,
) -> Option<(PathBuf, &'static str, Option<PathBuf>)> {
    if let Some(raw) = env_non_empty("VIGIL_GROUPS_FILE") {
        return Some((PathBuf::from(raw), "VIGIL_GROUPS_FILE", None));
    }
    if let Some(raw) = env_non_empty("LEGATUS_DIR") {
        let dir = PathBuf::from(raw);
        return Some((dir.join("vigil-groups.jsonl"), "LEGATUS_DIR", Some(dir)));
    }
    project_root.map(|root| {
        (
            Path::new(root).join(".legatus").join("vigil-groups.jsonl"),
            ".legatus/vigil-groups.jsonl",
            None,
        )
    })
}

fn env_non_empty(key: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(key).filter(|v| !v.to_string_lossy().trim().is_empty())
}

fn has_windows_device_prefix(raw: &str) -> bool {
    let b = raw.as_bytes();
    let match_ns = |bs: &[u8; 3], fs: &[u8; 3]| {
        b.len() >= 3
            && (&b[..3] == bs || &b[..3] == fs)
            && (b.len() == 3 || b[3] == b'\\' || b[3] == b'/')
    };
    match_ns(br"\\?", b"//?")
        || match_ns(br"\\.", b"//.")
        || (b.len() >= 4 && (&b[..4] == br"\??\" || &b[..4] == b"/??/"))
}

fn is_reserved_dos_device_segment(seg: &str) -> bool {
    let trimmed = seg
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.']);
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ');
    let b = stem.as_bytes();
    (b.len() == 3
        && ["CON", "PRN", "AUX", "NUL"]
            .iter()
            .any(|d| stem.eq_ignore_ascii_case(d)))
        || (b.len() == 4
            && (b[..3].eq_ignore_ascii_case(b"COM") || b[..3].eq_ignore_ascii_case(b"LPT"))
            && matches!(b[3], b'1'..=b'9'))
        || ["CONIN$", "CONOUT$", "CLOCK$"]
            .iter()
            .any(|d| stem.eq_ignore_ascii_case(d))
}

fn check_lexical_path(path: &Path, label: &str) -> Result<(), String> {
    let raw = path.to_string_lossy();
    let safe_raw = fence_field(&raw, 160);
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(format!("refusing empty or NUL {label} path"));
    }
    if has_windows_device_prefix(&raw) || is_windows_device_path(&raw) {
        return Err(format!(
            "refusing Windows device path for {label}: '{safe_raw}'"
        ));
    }
    if crate::root::has_ntfs_ads(&raw) {
        return Err(format!(
            "refusing NTFS alternate data stream for {label}: '{safe_raw}'"
        ));
    }
    let rb = raw.as_bytes();
    if rb.len() >= 2
        && rb[0].is_ascii_alphabetic()
        && rb[1] == b':'
        && !matches!(rb.get(2), Some(b'\\' | b'/'))
    {
        return Err(format!(
            "refusing Windows drive-relative path for {label}: '{safe_raw}'"
        ));
    }
    if has_protected_segment(&raw) {
        return Err(format!(
            "refusing protected .git/.sigillum path for {label}: '{safe_raw}'"
        ));
    }
    for seg in raw.split(['/', '\\']) {
        if !seg.is_empty() && is_reserved_dos_device_segment(seg) {
            return Err(format!(
                "refusing Windows reserved DOS device name for {label}: '{safe_raw}'"
            ));
        }
    }
    for comp in path.components() {
        if let Component::Normal(s) = comp {
            let seg = s.to_string_lossy();
            if is_reserved_dos_device_segment(&seg) {
                return Err(format!(
                    "refusing Windows reserved DOS device name for {label}: '{safe_raw}'"
                ));
            }
        }
    }
    Ok(())
}

fn check_ancestors_no_reparse(path: &Path, label: &str) -> Result<(), String> {
    for anc in path.ancestors() {
        if anc.as_os_str().is_empty() || anc.parent().is_none() {
            continue;
        }
        #[cfg(target_os = "macos")]
        if matches!(anc.to_str(), Some("/var" | "/tmp" | "/etc")) {
            continue;
        }
        match fs::symlink_metadata(anc) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(fence_field(
                    &format!("cannot stat ancestor for {label}: {e}"),
                    200,
                ));
            }
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) {
                    return Err(fence_field(
                        &format!(
                            "refusing symlink/reparse point '{}' for {label}",
                            anc.display()
                        ),
                        200,
                    ));
                }
            }
        }
    }
    Ok(())
}

fn validate_dir_path(dir: &Path, label: &str) -> Result<(), String> {
    check_lexical_path(dir, label)?;
    check_ancestors_no_reparse(dir, label)?;
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(fence_field(&format!("cannot stat {label}: {e}"), 200)),
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(fence_field(
                    &format!("refusing symlink/reparse directory for {label}"),
                    200,
                ));
            }
            if !meta.is_dir() {
                return Err(fence_field(
                    &format!("refusing non-directory path for {label}"),
                    200,
                ));
            }
            if let Ok(canon) = fs::canonicalize(dir) {
                if has_protected_segment(&canon.to_string_lossy()) {
                    return Err(format!(
                        "refusing protected .git/.sigillum path for {label}"
                    ));
                }
            }
            Ok(())
        }
    }
}

fn validate_file_path(path: &Path, label: &str) -> Result<bool, String> {
    check_lexical_path(path, label)?;
    check_ancestors_no_reparse(path, label)?;
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(fence_field(&format!("cannot stat {label}: {e}"), 200)),
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(fence_field(
                    &format!("refusing symlink/reparse file for {label}"),
                    200,
                ));
            }
            if !meta.file_type().is_file() {
                return Err(fence_field(
                    &format!("refusing non-regular file for {label}"),
                    200,
                ));
            }
            if let Ok(canon) = fs::canonicalize(path) {
                if has_protected_segment(&canon.to_string_lossy()) {
                    return Err(format!(
                        "refusing protected .git/.sigillum path for {label}"
                    ));
                }
            }
            Ok(true)
        }
    }
}

fn parse_jsonl(text: &str, snap: &Snapshot, report: &mut LegatusGroupsReport) {
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    let mut entry_cap_hit = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let val = match json::parse(line) {
            Ok(v) if matches!(v, Value::Object(_)) => v,
            _ => {
                report.malformed_lines += 1;
                continue;
            }
        };
        let run_id = fence_field(val.get("run_id").and_then(Value::as_str).unwrap_or(""), 128);
        let pid_u64 = val.get("pid_group").and_then(Value::as_u64).unwrap_or(0);
        let pid_group = u32::try_from(pid_u64).unwrap_or(0);
        if run_id.is_empty() && pid_group == 0 {
            report.malformed_lines += 1;
            continue;
        }
        let id = if !run_id.is_empty() {
            run_id
        } else {
            format!("legatus-pgid-{pid_group}")
        };
        let session_id = fence_field(
            val.get("session_id").and_then(Value::as_str).unwrap_or(""),
            128,
        );
        let role = fence_field(
            val.get("role").and_then(Value::as_str).unwrap_or("worker"),
            64,
        );
        let host = fence_field(
            val.get("host").and_then(Value::as_str).unwrap_or("legatus"),
            64,
        );
        let raw_state = val
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("recorded");
        let state = {
            let s = fence_field(raw_state, 64);
            if s.is_empty() {
                "recorded".to_string()
            } else {
                s
            }
        };
        let timestamp_unix_ms = val
            .get("timestamp_unix_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let alive = pid_group > 0
            && i32::try_from(pid_group).is_ok_and(|p| {
                snap.procs.contains_key(&p) || snap.procs.values().any(|proc| proc.pgid == p)
            });

        let rec = LegatusGroup {
            id: id.clone(),
            session_id,
            pid_group,
            role,
            host,
            state,
            timestamp_unix_ms,
            alive,
        };
        if let Some(&slot) = index_by_id.get(&id) {
            report.groups[slot] = rec;
        } else if report.groups.len() < MAX_GROUPS_ENTRIES {
            let slot = report.groups.len();
            index_by_id.insert(id, slot);
            report.groups.push(rec);
        } else {
            entry_cap_hit = true;
        }
    }

    if entry_cap_hit {
        report.capped = true;
        report.warnings.push(format!(
            "legatus vigil-groups.jsonl exceeded {MAX_GROUPS_ENTRIES}-group cap; additional entries omitted"
        ));
    }
    if report.malformed_lines > 0 {
        report.warnings.push(format!(
            "legatus vigil-groups.jsonl had {} malformed line(s) skipped",
            report.malformed_lines
        ));
    }
}
