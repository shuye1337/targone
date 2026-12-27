use crate::lock::WorkerLockGuard;
use crate::model::{system_time_to_ns, system_time_to_unix_secs};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

const COMPACT_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub ts: i64,
    pub rustc_id: String,
    pub profile_id: String,
    pub unit_dir: Option<PathBuf>,
    pub pkg_name: String,
    pub crate_name: String,
    pub target_kind: String,
    pub is_primary: bool,
    pub incremental_dir: Option<PathBuf>,
    #[serde(default)]
    pub extern_paths: Vec<PathBuf>,
    #[serde(default)]
    pub extra_live_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct RustcCacheKey {
    canonical_path: String,
    size: u64,
    mtime_ns: i128,
    rustup_toolchain: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RustcCacheFile {
    entries: Vec<(RustcCacheKey, String)>,
}

pub fn targone_dir(target_dir: &Path) -> PathBuf {
    target_dir.join(".targone")
}

pub fn ledger_path(target_dir: &Path) -> PathBuf {
    targone_dir(target_dir).join("ledger.jsonl")
}

pub fn ledger_lock_path(target_dir: &Path) -> PathBuf {
    targone_dir(target_dir).join("ledger.lock")
}

pub fn last_auto_run_path(target_dir: &Path) -> PathBuf {
    targone_dir(target_dir).join("last-auto-run")
}

pub fn rustc_cache_path(target_dir: &Path) -> PathBuf {
    targone_dir(target_dir).join("rustc-cache.json")
}

pub fn rustc_cache_lock_path(target_dir: &Path) -> PathBuf {
    targone_dir(target_dir).join("rustc-cache.lock")
}

fn open_lock_file(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

fn create_unique_temp(target: &Path) -> std::io::Result<(PathBuf, File)> {
    let dir = target.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path has no parent directory: {}", target.display()),
        )
    })?;
    let base = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("targone");
    std::fs::create_dir_all(dir)?;
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!("{base}.tmp.{pid}.{seq}"));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("failed to create unique temp file for {}", target.display()),
    ))
}

fn atomic_write_with<F>(target: &Path, write_fn: F) -> std::io::Result<()>
where
    F: FnOnce(&mut BufWriter<File>) -> std::io::Result<()>,
{
    let (tmp, file) = create_unique_temp(target)?;
    let write_res = (|| -> std::io::Result<()> {
        let mut out = BufWriter::new(file);
        write_fn(&mut out)?;
        out.flush()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub fn append_entry(target_dir: &Path, entry: &LedgerEntry) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(entry)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push(b'\n');

    let lock = open_lock_file(&ledger_lock_path(target_dir))?;
    lock.lock()?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(ledger_path(target_dir))?;
    file.write_all(&line)?;
    Ok(())
}

/// Reads all valid entries from `ledger.jsonl`, skipping corrupted lines.
/// Returns `None` if no ledger exists.
pub fn load_entries(target_dir: &Path) -> Option<Vec<LedgerEntry>> {
    let path = ledger_path(target_dir);
    let file = File::open(&path).ok()?;
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for line in reader.lines() {
        let Ok(line) = line else { continue };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<LedgerEntry>(trimmed) {
            out.push(entry);
        }
    }
    Some(out)
}

/// Strict loader for compaction: skips invalid UTF-8 (`InvalidData`) and malformed JSON lines,
/// but propagates real I/O errors so compaction never silently truncates `ledger.jsonl`.
fn load_entries_strict(path: &Path) -> std::io::Result<Option<Vec<LedgerEntry>>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(e) => return Err(e),
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<LedgerEntry>(trimmed) {
            out.push(entry);
        }
    }
    Ok(Some(out))
}

pub fn read_last_auto_run(target_dir: &Path) -> Option<i64> {
    let text = std::fs::read_to_string(last_auto_run_path(target_dir)).ok()?;
    text.trim().parse::<i64>().ok()
}

pub fn write_last_auto_run_atomic(target_dir: &Path, ts: i64) -> std::io::Result<()> {
    let target = last_auto_run_path(target_dir);
    let content = format!("{ts}\n");
    atomic_write_with(&target, |out| out.write_all(content.as_bytes()))
}

fn ledger_exceeds_threshold(path: &Path, threshold: u64) -> std::io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len() > threshold),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn compact_if_over(target_dir: &Path, threshold: u64) -> std::io::Result<bool> {
    compact_if_over_with_worker_guard(target_dir, threshold, None)
}

pub(crate) fn compact_if_over_with_worker_guard(
    target_dir: &Path,
    threshold: u64,
    worker_guard: Option<&WorkerLockGuard>,
) -> std::io::Result<bool> {
    let path = ledger_path(target_dir);
    if !ledger_exceeds_threshold(&path, threshold)? {
        return Ok(false);
    }
    let _owned_guard = match worker_guard {
        Some(_) => None,
        None => match WorkerLockGuard::try_acquire(target_dir)? {
            Some(g) => Some(g),
            None => return Ok(false),
        },
    };
    if !ledger_exceeds_threshold(&path, threshold)? {
        return Ok(false);
    }
    let ledger_lock = open_lock_file(&ledger_lock_path(target_dir))?;
    match ledger_lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(false),
        Err(TryLockError::Error(e)) => return Err(e),
    }
    if !ledger_exceeds_threshold(&path, threshold)? {
        return Ok(false);
    }
    let Some(entries) = load_entries_strict(&path)? else {
        return Ok(false);
    };
    let mut dedup: HashMap<
        (String, String, Option<PathBuf>, String, String, String),
        LedgerEntry,
    > = HashMap::new();
    for e in entries {
        let key = (
            e.profile_id.clone(),
            e.rustc_id.clone(),
            e.unit_dir.clone(),
            e.pkg_name.clone(),
            e.crate_name.clone(),
            e.target_kind.clone(),
        );
        match dedup.get(&key) {
            Some(prev) if prev.ts > e.ts => {}
            _ => {
                dedup.insert(key, e);
            }
        }
    }
    let mut kept: Vec<LedgerEntry> = dedup.into_values().collect();
    kept.sort_by_key(|e| e.ts);
    atomic_write_with(&path, |out| {
        for e in &kept {
            serde_json::to_writer(&mut *out, e)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            out.write_all(b"\n")?;
        }
        Ok(())
    })?;
    Ok(true)
}

pub fn compact_if_needed(target_dir: &Path) -> std::io::Result<bool> {
    compact_if_over(target_dir, COMPACT_THRESHOLD_BYTES)
}

pub(crate) fn compact_if_needed_with_worker_guard(
    target_dir: &Path,
    worker_guard: Option<&WorkerLockGuard>,
) -> std::io::Result<bool> {
    compact_if_over_with_worker_guard(target_dir, COMPACT_THRESHOLD_BYTES, worker_guard)
}

pub fn parse_rustc_vv(stdout: &str) -> String {
    let mut release = "";
    let mut commit = "";
    let mut host = "";
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("release: ") {
            release = v.trim();
        } else if let Some(v) = line.strip_prefix("commit-hash: ") {
            commit = v.trim();
        } else if let Some(v) = line.strip_prefix("host: ") {
            host = v.trim();
        }
    }
    if release.is_empty() && commit.is_empty() && host.is_empty() {
        stdout.lines().next().unwrap_or("unknown").trim().to_string()
    } else {
        format!("{release}|{commit}|{host}")
    }
}

fn normalize_path_str(p: &Path) -> String {
    let s = p.to_string_lossy();
    #[cfg(windows)]
    {
        let s = s.replace('/', "\\");
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

fn confirmed_non_proxy_canonical(rustc: &Path, cargo_home: Option<&Path>) -> Option<PathBuf> {
    let home = cargo_home?;
    let bin_canon = std::fs::canonicalize(home.join("bin")).ok()?;
    let rustc_canon = std::fs::canonicalize(rustc).ok()?;
    let bin_dir = normalize_path_str(&bin_canon);
    let rustc_norm = normalize_path_str(&rustc_canon);
    if Path::new(&rustc_norm).starts_with(Path::new(&bin_dir)) {
        None
    } else {
        Some(rustc_canon)
    }
}

pub fn is_likely_rustup_proxy(rustc: &Path, cargo_home: Option<&Path>) -> bool {
    confirmed_non_proxy_canonical(rustc, cargo_home).is_none()
}

pub fn query_rustc_id(rustc: &Path, extra_plus: Option<&str>) -> std::io::Result<String> {
    let mut cmd = Command::new(rustc);
    if let Some(tc) = extra_plus {
        cmd.arg(format!("+{tc}"));
    }
    let out = cmd.arg("-vV").output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stderr = stderr.trim();
        let msg = if stderr.is_empty() {
            format!("{} -vV exited with {}", rustc.display(), out.status)
        } else {
            format!(
                "{} -vV exited with {}: {}",
                rustc.display(),
                out.status,
                stderr
            )
        };
        return Err(std::io::Error::new(std::io::ErrorKind::Other, msg));
    }
    Ok(parse_rustc_vv(&String::from_utf8_lossy(&out.stdout)))
}

/// Resolves real `rustc_id`. Caches in `target/.targone/rustc-cache.json` ONLY when
/// `rustc` is confirmed outside `CARGO_HOME/bin` (not a rustup proxy).
pub fn resolve_rustc_id_cached(
    target_dir: &Path,
    rustc: &Path,
    cargo_home: Option<&Path>,
    rustup_toolchain: &str,
) -> std::io::Result<String> {
    let Some(rustc_canon) = confirmed_non_proxy_canonical(rustc, cargo_home) else {
        return query_rustc_id(rustc, None);
    };
    let Ok(meta) = std::fs::metadata(&rustc_canon) else {
        return query_rustc_id(rustc, None);
    };
    let Ok(mtime) = meta.modified() else {
        return query_rustc_id(rustc, None);
    };
    let key = RustcCacheKey {
        canonical_path: normalize_path_str(&rustc_canon),
        size: meta.len(),
        mtime_ns: system_time_to_ns(mtime),
        rustup_toolchain: rustup_toolchain.to_string(),
    };
    let cache_file = rustc_cache_path(target_dir);
    let read_cache = || {
        std::fs::read_to_string(&cache_file)
            .ok()
            .and_then(|s| serde_json::from_str::<RustcCacheFile>(&s).ok())
            .unwrap_or_default()
    };
    if let Some((_, id)) = read_cache().entries.iter().find(|(k, _)| k == &key) {
        return Ok(id.clone());
    }
    // Query outside the cache lock so slow `rustc -vV` invocations do not serialize.
    let id = query_rustc_id(rustc, None)?;

    if let Ok(lock) = open_lock_file(&rustc_cache_lock_path(target_dir)) {
        if lock.lock().is_ok() {
            let mut cache = read_cache();
            cache.entries.retain(|(k, _)| {
                k.canonical_path != key.canonical_path || k.rustup_toolchain != key.rustup_toolchain
            });
            cache.entries.push((key, id.clone()));
            if let Ok(bytes) = serde_json::to_vec(&cache) {
                let _ = atomic_write_with(&cache_file, |out| out.write_all(&bytes));
            }
        }
    }
    Ok(id)
}

pub fn now_unix_secs() -> i64 {
    system_time_to_unix_secs(SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(ts: i64, unit: Option<&str>, pkg: &str, crate_name: &str) -> LedgerEntry {
        LedgerEntry {
            ts,
            rustc_id: "1.101.0|4fe83d837|x86_64-pc-windows-msvc".to_string(),
            profile_id: "debug".to_string(),
            unit_dir: unit.map(PathBuf::from),
            pkg_name: pkg.to_string(),
            crate_name: crate_name.to_string(),
            target_kind: "bin".to_string(),
            is_primary: true,
            incremental_dir: None,
            extern_paths: vec![],
            extra_live_dirs: vec![],
        }
    }

    fn has_temp_files(dir: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."))
    }

    #[test]
    fn append_and_load_skips_corrupt_lines() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load_entries(tmp.path()), None);
        append_entry(tmp.path(), &sample_entry(100, Some("u1"), "demo", "demo")).unwrap();
        OpenOptions::new()
            .append(true)
            .open(ledger_path(tmp.path()))
            .unwrap()
            .write_all(b"{not-json}\n")
            .unwrap();
        append_entry(tmp.path(), &sample_entry(200, Some("u2"), "demo", "demo")).unwrap();

        let loaded = load_entries(tmp.path()).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].ts, 100);
        assert_eq!(loaded[1].ts, 200);
    }

    #[test]
    fn parse_rustc_vv_extracts_tuple() {
        let sample = "rustc 1.101.0 (4fe83d837 2026-12-22)\nbinary: rustc\ncommit-hash: 4fe83d837abc\nhost: x86_64-pc-windows-msvc\nrelease: 1.101.0\n";
        assert_eq!(
            parse_rustc_vv(sample),
            "1.101.0|4fe83d837abc|x86_64-pc-windows-msvc"
        );
    }

    #[test]
    fn proxy_detection_matches_cargo_home_bin() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_home = tmp.path().join(".cargo");
        let proxy = cargo_home.join("bin").join("rustc.exe");
        let real = tmp
            .path()
            .join(".rustup")
            .join("toolchains")
            .join("stable")
            .join("bin")
            .join("rustc.exe");
        std::fs::create_dir_all(proxy.parent().unwrap()).unwrap();
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&proxy, b"").unwrap();
        std::fs::write(&real, b"").unwrap();
        assert!(is_likely_rustup_proxy(&proxy, Some(&cargo_home)));
        assert!(!is_likely_rustup_proxy(&real, Some(&cargo_home)));
    }

    #[test]
    fn proxy_detection_ignores_bin_prefix_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_home = tmp.path().join(".cargo");
        let bin_dir = cargo_home.join("bin");
        let sibling = cargo_home.join("bin2").join("rustc.exe");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(sibling.parent().unwrap()).unwrap();
        std::fs::write(&sibling, b"").unwrap();
        assert!(!is_likely_rustup_proxy(&sibling, Some(&cargo_home)));
    }

    #[test]
    fn proxy_detection_fails_closed_when_unconfirmable() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_home = tmp.path().join(".cargo");
        let real = tmp
            .path()
            .join(".rustup")
            .join("toolchains")
            .join("stable")
            .join("bin")
            .join("rustc.exe");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, b"").unwrap();

        assert!(is_likely_rustup_proxy(&real, None));
        assert!(is_likely_rustup_proxy(&real, Some(&cargo_home)));
        std::fs::create_dir_all(cargo_home.join("bin")).unwrap();
        let missing = tmp.path().join("missing-rustc.exe");
        assert!(is_likely_rustup_proxy(&missing, Some(&cargo_home)));
        assert!(!is_likely_rustup_proxy(&real, Some(&cargo_home)));
    }

    #[test]
    fn last_auto_run_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_last_auto_run(tmp.path()), None);
        write_last_auto_run_atomic(tmp.path(), 1_700_000_000).unwrap();
        assert_eq!(read_last_auto_run(tmp.path()), Some(1_700_000_000));
        assert!(!has_temp_files(&targone_dir(tmp.path())));
    }

    #[test]
    fn compact_if_over_respects_threshold_and_locks() {
        let tmp = tempfile::tempdir().unwrap();
        append_entry(tmp.path(), &sample_entry(10, Some("u1"), "demo", "demo")).unwrap();
        let size = std::fs::metadata(ledger_path(tmp.path())).unwrap().len();

        // Below / equal threshold -> no-op
        assert!(!compact_if_over(tmp.path(), size).unwrap());

        // Worker lock held -> no-op
        let worker_guard = WorkerLockGuard::try_acquire(tmp.path()).unwrap().unwrap();
        assert!(!compact_if_over(tmp.path(), 0).unwrap());
        drop(worker_guard);

        // Ledger lock held -> no-op
        let ledger_lock = open_lock_file(&ledger_lock_path(tmp.path())).unwrap();
        ledger_lock.try_lock().unwrap();
        assert!(!compact_if_over(tmp.path(), 0).unwrap());
        drop(ledger_lock);

        // Unlocked and over threshold -> compacts
        assert!(compact_if_over(tmp.path(), 0).unwrap());
        assert!(!has_temp_files(&targone_dir(tmp.path())));
    }

    #[test]
    fn compact_if_needed_with_worker_guard_compacts_without_self_contention() {
        let tmp = tempfile::tempdir().unwrap();
        let entry_old = sample_entry(10, Some("u1"), "demo", "demo");
        let entry_new = sample_entry(20, Some("u1"), "demo", "demo");
        append_entry(tmp.path(), &entry_old).unwrap();
        append_entry(tmp.path(), &entry_new).unwrap();
        // Pad with blank lines so the file exceeds COMPACT_THRESHOLD_BYTES.
        let mut f = OpenOptions::new()
            .append(true)
            .open(ledger_path(tmp.path()))
            .unwrap();
        let pad = vec![b'\n'; (COMPACT_THRESHOLD_BYTES as usize) + 16];
        f.write_all(&pad).unwrap();
        drop(f);

        let worker_guard = WorkerLockGuard::try_acquire(tmp.path()).unwrap().unwrap();
        // Still respects an active ledger lock even when worker_guard is supplied.
        let ledger_lock = open_lock_file(&ledger_lock_path(tmp.path())).unwrap();
        ledger_lock.try_lock().unwrap();
        assert!(!compact_if_needed_with_worker_guard(tmp.path(), Some(&worker_guard)).unwrap());
        drop(ledger_lock);

        // With only worker_guard held by the caller, compaction proceeds.
        assert!(compact_if_needed_with_worker_guard(tmp.path(), Some(&worker_guard)).unwrap());
        let loaded = load_entries(tmp.path()).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].ts, 20);
        assert!(!has_temp_files(&targone_dir(tmp.path())));
    }

    #[test]
    fn compact_if_over_dedups_and_keeps_distinct_none_unit_crates() {
        let tmp = tempfile::tempdir().unwrap();
        append_entry(tmp.path(), &sample_entry(100, Some("u1"), "a", "a")).unwrap();
        append_entry(tmp.path(), &sample_entry(300, Some("u1"), "a", "a")).unwrap();
        append_entry(tmp.path(), &sample_entry(200, Some("u1"), "a", "a")).unwrap();
        // Distinct crates with unit_dir: None must NOT collapse into one another.
        append_entry(tmp.path(), &sample_entry(150, None, "pkg_x", "crate_x")).unwrap();
        append_entry(tmp.path(), &sample_entry(160, None, "pkg_y", "crate_y")).unwrap();
        append_entry(tmp.path(), &sample_entry(170, None, "pkg_x", "crate_x")).unwrap();
        // Inject invalid UTF-8 and malformed JSON lines; strict compaction skips them.
        OpenOptions::new()
            .append(true)
            .open(ledger_path(tmp.path()))
            .unwrap()
            .write_all(b"\xff\xfe\n{broken}\n")
            .unwrap();

        assert!(compact_if_over(tmp.path(), 0).unwrap());
        let loaded = load_entries(tmp.path()).unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].ts, 160);
        assert_eq!(loaded[0].pkg_name, "pkg_y");
        assert_eq!(loaded[1].ts, 170);
        assert_eq!(loaded[1].pkg_name, "pkg_x");
        assert_eq!(loaded[2].ts, 300);
        assert_eq!(loaded[2].unit_dir, Some(PathBuf::from("u1")));
        assert!(!has_temp_files(&targone_dir(tmp.path())));
    }

    #[test]
    fn resolve_rustc_id_cached_bypasses_proxy_and_caches_non_proxy() {
        let Some(rustc_os) = std::env::var_os("RUSTC") else {
            return;
        };
        let rustc = PathBuf::from(rustc_os);
        if !rustc.exists() {
            return;
        }
        let Some(bin_dir) = rustc.parent() else {
            return;
        };
        if bin_dir.file_name().and_then(|s| s.to_str()) != Some("bin") {
            return;
        }
        let Some(proxy_cargo_home) = bin_dir.parent() else {
            return;
        };

        // Proxy path (rustc inside cargo_home/bin) must NOT create rustc-cache.json.
        let tmp_proxy = tempfile::tempdir().unwrap();
        let id_proxy =
            resolve_rustc_id_cached(tmp_proxy.path(), &rustc, Some(proxy_cargo_home), "stable")
                .unwrap();
        assert!(!id_proxy.is_empty());
        assert!(!rustc_cache_path(tmp_proxy.path()).exists());

        // cargo_home == None must also fail closed and NOT create rustc-cache.json.
        let id_none = resolve_rustc_id_cached(tmp_proxy.path(), &rustc, None, "stable").unwrap();
        assert_eq!(id_none, id_proxy);
        assert!(!rustc_cache_path(tmp_proxy.path()).exists());

        // Confirmed non-proxy path writes rustc-cache.json and hits cache cleanly.
        let tmp_real = tempfile::tempdir().unwrap();
        let other_cargo_home = tmp_real.path().join("other-cargo-home");
        std::fs::create_dir_all(other_cargo_home.join("bin")).unwrap();
        let target = tmp_real.path().join("target");
        let id_first =
            resolve_rustc_id_cached(&target, &rustc, Some(&other_cargo_home), "stable").unwrap();
        assert_eq!(id_first, id_proxy);
        assert!(rustc_cache_path(&target).exists());
        assert!(!has_temp_files(&targone_dir(&target)));

        let id_second =
            resolve_rustc_id_cached(&target, &rustc, Some(&other_cargo_home), "stable").unwrap();
        assert_eq!(id_second, id_first);
        assert!(!has_temp_files(&targone_dir(&target)));
    }
}
