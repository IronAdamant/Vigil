//! Vigil's state: small JSON files outside any repository (SPEC.md section
//! 13). Each kind of file has one writer, so no locks are needed:
//!
//! - `groups/<id>.json`     the watched group (hooks and scans write it)
//! - `decisions/<id>.json`  the main agent's decisions (CLI and MCP write it)
//! - `activity/<id>.json`   the idle clock and what was told (the sampler)
//! - `agents/<session>/<agent>.json`  who waits on what (hooks)
//! - `sessions/<session>.json`        session life (hooks, sampler)
//! - `watch/<session>.lock`           the running `vigil watch`
//!
//! Writes go to a temporary file and are renamed into place.

use crate::json::{self, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch. `VIGIL_NOW` overrides it (tests).
pub fn now() -> u64 {
    if let Some(n) = std::env::var("VIGIL_NOW").ok().and_then(|s| s.parse().ok()) {
        return n;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The state folder: `VIGIL_STATE_DIR`, else `$XDG_STATE_HOME/vigil`, else
/// `~/.local/state/vigil` (on Windows `%LOCALAPPDATA%\vigil`: `HOME` is set
/// in Git Bash and not in PowerShell, and both must find the same folder).
pub fn state_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("VIGIL_STATE_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    if let Some(d) = std::env::var_os("XDG_STATE_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(d).join("vigil");
    }
    if let Some(d) = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(d).join("vigil");
    }
    if cfg!(windows) {
        if let Some(d) = std::env::var_os("LOCALAPPDATA").filter(|d| !d.is_empty()) {
            return PathBuf::from(d).join("vigil");
        }
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".local/state/vigil")
}

#[derive(Debug, Clone)]
pub struct Store {
    pub root: PathBuf,
}

/// File names may only hold these characters, so an id from hook input can
/// never reach outside the state folder.
pub fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        && !s.starts_with('.')
}

impl Store {
    pub fn open() -> Store {
        Store { root: state_dir() }
    }

    pub fn at(root: impl Into<PathBuf>) -> Store {
        Store { root: root.into() }
    }

    fn path(&self, dir: &str, name: &str) -> io::Result<PathBuf> {
        if !safe_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a safe record name: {name:?}"),
            ));
        }
        Ok(self.root.join(dir).join(format!("{name}.json")))
    }

    /// Read and parse `dir/<name>.json`, distinguishing a missing file
    /// (`Ok(None)`) from I/O, UTF-8, or JSON parse errors (`Err(msg)`).
    pub fn read_checked(&self, dir: &str, name: &str) -> Result<Option<Value>, String> {
        let p = self
            .path(dir, name)
            .map_err(|e| format!("{dir}/{name}.json: {e}"))?;
        let mut last_err = None;
        for _ in 0..10 {
            match fs::read_to_string(&p) {
                Ok(s) => {
                    return json::parse(&s)
                        .map(Some)
                        .map_err(|e| format!("{dir}/{name}.json: corrupt JSON ({e})"));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) if matches!(e.raw_os_error(), Some(5 | 32)) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(e) => return Err(format!("{dir}/{name}.json: {e}")),
            }
        }
        Err(format!(
            "{dir}/{name}.json: {}",
            last_err.map_or_else(|| "read failed".to_string(), |e| e.to_string())
        ))
    }

    pub fn read(&self, dir: &str, name: &str) -> Option<Value> {
        self.read_checked(dir, name).ok().flatten()
    }

    pub fn write(&self, dir: &str, name: &str, v: &Value) -> io::Result<()> {
        let p = self.path(dir, name)?;
        write_atomic(&p, v.to_json().as_bytes())
    }

    /// Write the record atomically only if there is none yet: `Ok(true)` when
    /// this call made it, `Ok(false)` when it was already there. Uses the
    /// per-record lock plus temp-file rename so concurrent readers never
    /// observe a partial or truncated JSON file and racing writers get one
    /// `true` between them.
    pub fn create(&self, dir: &str, name: &str, v: &Value) -> io::Result<bool> {
        let p = self.path(dir, name)?;
        let bytes = v.to_json().into_bytes();
        self.with_lock(dir, name, || match fs::symlink_metadata(&p) {
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                write_atomic(&p, &bytes)?;
                Ok(true)
            }
            Err(e) => Err(e),
        })?
    }

    pub fn remove(&self, dir: &str, name: &str) {
        let Ok(p) = self.path(dir, name) else {
            return;
        };
        for _ in 0..10 {
            match fs::remove_file(&p) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) if matches!(e.raw_os_error(), Some(5 | 32)) => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    }

    /// Names (without `.json`) of the records in `dir`.
    pub fn list(&self, dir: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(self.root.join(dir)) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if let Some(stem) = n.strip_suffix(".json") {
                    if safe_name(stem) {
                        out.push(stem.to_string());
                    }
                }
            }
        }
        out.sort();
        out
    }

    pub fn file(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// Run `f` while holding an exclusive per-record lock file so concurrent
    /// read-modify-write calls do not lose updates. Reclaims locks older than
    /// 10 seconds so a crashed caller never deadlocks. Returns
    /// `Err(TimedOut)` if the lock cannot be acquired, never running `f`
    /// unlocked.
    pub fn with_lock<T>(&self, dir: &str, name: &str, f: impl FnOnce() -> T) -> io::Result<T> {
        self.with_lock_timeout(dir, name, std::time::Duration::from_secs(10), f)
    }

    /// Like [`Store::with_lock`] with a caller-specified acquisition deadline.
    pub fn with_lock_timeout<T>(
        &self,
        dir: &str,
        name: &str,
        timeout: std::time::Duration,
        f: impl FnOnce() -> T,
    ) -> io::Result<T> {
        let base = self.path(dir, name)?;
        if let Some(parent) = base.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock_path = base.with_extension("lock");
        let stale_age = std::time::Duration::from_secs(10);
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(file) => {
                    drop(file);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if fs::metadata(&lock_path)
                        .and_then(|m| m.modified())
                        .and_then(|t| t.elapsed().map_err(io::Error::other))
                        .is_ok_and(|age| age > stale_age)
                    {
                        let _ = fs::remove_file(&lock_path);
                        continue;
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("timed out waiting for lock {}", lock_path.display()),
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(e) if matches!(e.raw_os_error(), Some(5 | 32)) => {
                    // Windows returns ERROR_ACCESS_DENIED (5) while a just-unlinked
                    // lock file is still delete-pending in NTFS.
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("timed out waiting for lock {}", lock_path.display()),
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(e) => return Err(e),
            }
        }
        struct Guard(PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                for _ in 0..20 {
                    match fs::remove_file(&self.0) {
                        Ok(()) => break,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                        Err(e) if matches!(e.raw_os_error(), Some(5 | 32)) => {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        let _guard = Guard(lock_path);
        Ok(f())
    }
}

pub fn write_atomic(p: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir)?;
    }
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = p.with_extension(format!("tmp{}-{n}", std::process::id()));
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    let mut last_err = None;
    for attempt in 0..10u64 {
        match fs::rename(&tmp, p) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let transient = matches!(e.raw_os_error(), Some(5 | 32));
                last_err = Some(e);
                if !transient {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5 * (attempt + 1)));
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| io::Error::other("atomic rename failed")))
}

// Small readers for records.

pub fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

pub fn u(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

pub fn opt_u(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

pub fn b(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}

pub fn i(v: &Value, k: &str) -> i64 {
    match v.get(k) {
        Some(Value::Number(n)) => n.parse().unwrap_or(0),
        _ => 0,
    }
}

pub fn strs(v: &Value, k: &str) -> Vec<String> {
    v.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

pub fn str_array(items: &[String]) -> Value {
    Value::Array(items.iter().map(|x| Value::str(x.clone())).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_escape() {
        assert!(safe_name("b2fiz7q0l"));
        assert!(safe_name("g4012-1796521505"));
        assert!(!safe_name("../x"));
        assert!(!safe_name("a/b"));
        assert!(!safe_name(".hidden"));
        assert!(!safe_name(""));
    }

    #[test]
    fn write_read_list_remove() {
        let dir = std::env::temp_dir().join(format!("vigil-store-{}", std::process::id()));
        let st = Store::at(&dir);
        st.write(
            "groups",
            "abc",
            &Value::obj(vec![("id", Value::str("abc"))]),
        )
        .unwrap();
        assert_eq!(s(&st.read("groups", "abc").unwrap(), "id"), "abc");
        assert_eq!(st.list("groups"), vec!["abc"]);
        st.remove("groups", "abc");
        assert!(st.list("groups").is_empty());
        assert!(st.write("groups", "../x", &Value::Null).is_err());
        // Only the first of two creates makes the record.
        assert!(st.create("told", "k", &Value::Null).unwrap());
        assert!(!st.create("told", "k", &Value::Null).unwrap());
        fs::remove_dir_all(dir).ok();
    }
}
