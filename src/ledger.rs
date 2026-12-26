use crate::lock::WorkerLockGuard;
use crate::model::{system_time_to_ns, system_time_to_unix_secs};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

const COMPACT_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;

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

pub fn last_auto_run_path(target_dir: &Path) -> PathBuf {
    targone_dir(target_dir).join("last-auto-run")
}

pub fn rustc_cache_path(target_dir: &Path) -> PathBuf {
    targone_dir(target_dir).join("rustc-cache.json")
}

pub fn append_entry(target_dir: &Path, entry: &LedgerEntry) -> std::io::Result<()> {
    let dir = targone_dir(target_dir);
    std::fs::create_dir_all(&dir)?;
    let mut line = serde_json::to_vec(entry)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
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
    let file = std::fs::File::open(&path).ok()?;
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

pub fn read_last_auto_run(target_dir: &Path) -> Option<i64> {
    let text = std::fs::read_to_string(last_auto_run_path(target_dir)).ok()?;
    text.trim().parse::<i64>().ok()
}

pub fn write_last_auto_run_atomic(target_dir: &Path, ts: i64) -> std::io::Result<()> {
    let dir = targone_dir(target_dir);
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!("last-auto-run.tmp.{}", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, format!("{ts}\n")) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, last_auto_run_path(target_dir)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub fn compact_if_needed(target_dir: &Path) -> std::io::Result<bool> {
    let path = ledger_path(target_dir);
    let Ok(meta) = std::fs::metadata(&path) else {
        return Ok(false);
    };
    if meta.len() <= COMPACT_THRESHOLD_BYTES {
        return Ok(false);
    }
    let Ok(Some(_guard)) = WorkerLockGuard::try_acquire(target_dir) else {
        return Ok(false);
    };
    let Some(entries) = load_entries(target_dir) else {
        return Ok(false);
    };
    let mut dedup: HashMap<(String, String, Option<PathBuf>, String), LedgerEntry> =
        HashMap::new();
    for e in entries {
        let key = (
            e.profile_id.clone(),
            e.rustc_id.clone(),
            e.unit_dir.clone(),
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
    let tmp = targone_dir(target_dir).join(format!("ledger.jsonl.tmp.{}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        for e in kept {
            serde_json::to_writer(&mut out, &e)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            out.write_all(b"\n")?;
        }
        out.flush()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(true)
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

fn normalize_for_cmp(p: &Path) -> String {
    let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    normalize_path_str(&p)
}

pub fn is_likely_rustup_proxy(rustc: &Path, cargo_home: Option<&Path>) -> bool {
    let Some(home) = cargo_home else {
        return true;
    };
    let Ok(bin_canon) = std::fs::canonicalize(home.join("bin")) else {
        return true;
    };
    let Ok(rustc_canon) = std::fs::canonicalize(rustc) else {
        return true;
    };
    let bin_dir = normalize_path_str(&bin_canon);
    let rustc_norm = normalize_path_str(&rustc_canon);
    Path::new(&rustc_norm).starts_with(Path::new(&bin_dir))
}

pub fn query_rustc_id(rustc: &Path, extra_plus: Option<&str>) -> std::io::Result<String> {
    let mut cmd = Command::new(rustc);
    if let Some(tc) = extra_plus {
        cmd.arg(format!("+{tc}"));
    }
    let out = cmd.arg("-vV").output()?;
    if !out.status.success() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("{} -vV exited with {}", rustc.display(), out.status),
        ));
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
    if is_likely_rustup_proxy(rustc, cargo_home) {
        return query_rustc_id(rustc, None);
    }
    let Ok(meta) = std::fs::metadata(rustc) else {
        return query_rustc_id(rustc, None);
    };
    let Ok(mtime) = meta.modified() else {
        return query_rustc_id(rustc, None);
    };
    let key = RustcCacheKey {
        canonical_path: normalize_for_cmp(rustc),
        size: meta.len(),
        mtime_ns: system_time_to_ns(mtime),
        rustup_toolchain: rustup_toolchain.to_string(),
    };
    let cache_file = rustc_cache_path(target_dir);
    let mut cache = std::fs::read_to_string(&cache_file)
        .ok()
        .and_then(|s| serde_json::from_str::<RustcCacheFile>(&s).ok())
        .unwrap_or_default();
    if let Some((_, id)) = cache.entries.iter().find(|(k, _)| k == &key) {
        return Ok(id.clone());
    }
    let id = query_rustc_id(rustc, None)?;
    cache
        .entries
        .retain(|(k, _)| k.canonical_path != key.canonical_path || k.rustup_toolchain != key.rustup_toolchain);
    cache.entries.push((key, id.clone()));
    if let Some(parent) = cache_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = cache_file.with_extension(format!("json.tmp.{}", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec(&cache) {
        if std::fs::write(&tmp, bytes).is_ok() {
            if std::fs::rename(&tmp, &cache_file).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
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

    fn sample_entry(ts: i64, unit: &str) -> LedgerEntry {
        LedgerEntry {
            ts,
            rustc_id: "1.101.0|4fe83d837|x86_64-pc-windows-msvc".to_string(),
            profile_id: "debug".to_string(),
            unit_dir: Some(PathBuf::from(unit)),
            pkg_name: "demo".to_string(),
            crate_name: "demo".to_string(),
            target_kind: "bin".to_string(),
            is_primary: true,
            incremental_dir: None,
            extern_paths: vec![],
            extra_live_dirs: vec![],
        }
    }

    #[test]
    fn append_and_load_skips_corrupt_lines() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load_entries(tmp.path()), None);
        append_entry(tmp.path(), &sample_entry(100, "u1")).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(ledger_path(tmp.path()))
            .unwrap()
            .write_all(b"{not-json}\n")
            .unwrap();
        append_entry(tmp.path(), &sample_entry(200, "u2")).unwrap();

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

        // CARGO_HOME unknown -> fail closed
        assert!(is_likely_rustup_proxy(&real, None));
        // CARGO_HOME/bin does not exist (canonicalize fails) -> fail closed
        assert!(is_likely_rustup_proxy(&real, Some(&cargo_home)));
        // Create CARGO_HOME/bin, then check non-existent rustc path -> fail closed
        std::fs::create_dir_all(cargo_home.join("bin")).unwrap();
        let missing = tmp.path().join("missing-rustc.exe");
        assert!(is_likely_rustup_proxy(&missing, Some(&cargo_home)));
        // Once both exist and rustc is outside CARGO_HOME/bin -> confirmed non-proxy
        assert!(!is_likely_rustup_proxy(&real, Some(&cargo_home)));
    }

    #[test]
    fn last_auto_run_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_last_auto_run(tmp.path()), None);
        write_last_auto_run_atomic(tmp.path(), 1_700_000_000).unwrap();
        assert_eq!(read_last_auto_run(tmp.path()), Some(1_700_000_000));
    }
}
