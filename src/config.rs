use crate::model::{CompressionAlgo, Mode};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config file not found: {0}")]
    NotFound(PathBuf),
    #[error("failed to read config {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse config {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("could not determine Cargo target directory (pass --target-dir or run inside a Cargo project)")]
    TargetDirNotFound,
    #[error("invalid config value: {0}")]
    InvalidValue(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub general: GeneralConfig,
    pub gc: GcConfig,
    pub incremental: IncrementalConfig,
    pub compress: CompressConfig,
    pub dedup: DedupConfig,
    pub auto: AutoConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            gc: GcConfig::default(),
            incremental: IncrementalConfig::default(),
            compress: CompressConfig::default(),
            dedup: DedupConfig::default(),
            auto: AutoConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GeneralConfig {
    pub default_mode: Mode,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_mode: Mode::Clean,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GcConfig {
    pub enabled: bool,
    pub stale_toolchain_grace_days: u64,
    pub clean_legacy_layout: bool,
    pub clean_orphans: bool,
    pub max_idle_days: Option<u64>,
    pub keep_packages: Vec<String>,
}

impl Default for GcConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            stale_toolchain_grace_days: 7,
            clean_legacy_layout: true,
            clean_orphans: true,
            max_idle_days: None,
            keep_packages: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IncrementalConfig {
    pub enabled: bool,
    pub keep_sessions: usize,
}

impl Default for IncrementalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            keep_sessions: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompressConfig {
    pub enabled: bool,
    pub algorithm: CompressionAlgo,
    pub min_size_bytes: u64,
    pub min_age_secs: u64,
    pub threads: usize,
}

impl Default for CompressConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            algorithm: CompressionAlgo::Xpress8k,
            min_size_bytes: 64 * 1024,
            min_age_secs: 300,
            threads: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DedupConfig {
    pub enabled: bool,
    pub min_size_bytes: u64,
    pub strict_mtime: bool,
}

impl Default for DedupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_size_bytes: 256 * 1024,
            strict_mtime: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoConfig {
    pub enabled: bool,
    pub mode: Mode,
    pub max_size_gb: f64,
    pub min_interval_secs: u64,
    pub lock_wait_secs: u64,
    pub low_priority: bool,
}

impl Default for AutoConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: Mode::Clean,
            max_size_gb: 8.0,
            min_interval_secs: 3600,
            lock_wait_secs: 300,
            low_priority: true,
        }
    }
}

/// Partial TOML table merged field-by-field onto a base `Config`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PartialConfig {
    general: Option<PartialGeneral>,
    gc: Option<PartialGc>,
    incremental: Option<PartialIncremental>,
    compress: Option<PartialCompress>,
    dedup: Option<PartialDedup>,
    auto: Option<PartialAuto>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PartialGeneral {
    default_mode: Option<Mode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PartialGc {
    enabled: Option<bool>,
    stale_toolchain_grace_days: Option<u64>,
    clean_legacy_layout: Option<bool>,
    clean_orphans: Option<bool>,
    max_idle_days: Option<u64>,
    keep_packages: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PartialIncremental {
    enabled: Option<bool>,
    keep_sessions: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PartialCompress {
    enabled: Option<bool>,
    algorithm: Option<CompressionAlgo>,
    min_size_bytes: Option<u64>,
    min_age_secs: Option<u64>,
    threads: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PartialDedup {
    enabled: Option<bool>,
    min_size_bytes: Option<u64>,
    strict_mtime: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PartialAuto {
    enabled: Option<bool>,
    mode: Option<Mode>,
    max_size_gb: Option<f64>,
    min_interval_secs: Option<u64>,
    lock_wait_secs: Option<u64>,
    low_priority: Option<bool>,
}

impl Config {
    fn merge_partial(&mut self, p: PartialConfig) {
        if let Some(g) = p.general {
            if let Some(v) = g.default_mode {
                self.general.default_mode = v;
            }
        }
        if let Some(gc) = p.gc {
            if let Some(v) = gc.enabled {
                self.gc.enabled = v;
            }
            if let Some(v) = gc.stale_toolchain_grace_days {
                self.gc.stale_toolchain_grace_days = v;
            }
            if let Some(v) = gc.clean_legacy_layout {
                self.gc.clean_legacy_layout = v;
            }
            if let Some(v) = gc.clean_orphans {
                self.gc.clean_orphans = v;
            }
            if let Some(v) = gc.max_idle_days {
                self.gc.max_idle_days = (v > 0).then_some(v);
            }
            if let Some(v) = gc.keep_packages {
                self.gc.keep_packages = v;
            }
        }
        if let Some(inc) = p.incremental {
            if let Some(v) = inc.enabled {
                self.incremental.enabled = v;
            }
            if let Some(v) = inc.keep_sessions {
                self.incremental.keep_sessions = v;
            }
        }
        if let Some(c) = p.compress {
            if let Some(v) = c.enabled {
                self.compress.enabled = v;
            }
            if let Some(v) = c.algorithm {
                self.compress.algorithm = v;
            }
            if let Some(v) = c.min_size_bytes {
                self.compress.min_size_bytes = v;
            }
            if let Some(v) = c.min_age_secs {
                self.compress.min_age_secs = v;
            }
            if let Some(v) = c.threads {
                self.compress.threads = v;
            }
        }
        if let Some(d) = p.dedup {
            if let Some(v) = d.enabled {
                self.dedup.enabled = v;
            }
            if let Some(v) = d.min_size_bytes {
                self.dedup.min_size_bytes = v;
            }
            if let Some(v) = d.strict_mtime {
                self.dedup.strict_mtime = v;
            }
        }
        if let Some(a) = p.auto {
            if let Some(v) = a.enabled {
                self.auto.enabled = v;
            }
            if let Some(v) = a.mode {
                self.auto.mode = v;
            }
            if let Some(v) = a.max_size_gb {
                self.auto.max_size_gb = v;
            }
            if let Some(v) = a.min_interval_secs {
                self.auto.min_interval_secs = v;
            }
            if let Some(v) = a.lock_wait_secs {
                self.auto.lock_wait_secs = v;
            }
            if let Some(v) = a.low_priority {
                self.auto.low_priority = v;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: Config,
    pub global_path: Option<PathBuf>,
    pub project_path: Option<PathBuf>,
    pub workspace_root: Option<PathBuf>,
}

fn global_config_path_from(
    appdata: Option<&std::ffi::OsStr>,
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let _ = (xdg_config_home, home);
        appdata
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .map(|p| p.join("targone").join("config.toml"))
    }
    #[cfg(not(windows))]
    {
        let _ = appdata;
        if let Some(xdg) = xdg_config_home.filter(|v| !v.is_empty()) {
            let p = PathBuf::from(xdg);
            if p.is_absolute() {
                return Some(p.join("targone").join("config.toml"));
            }
        }
        home.filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .map(|p| p.join(".config").join("targone").join("config.toml"))
    }
}

pub fn global_config_path() -> Option<PathBuf> {
    global_config_path_from(
        std::env::var_os("APPDATA").as_deref(),
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn is_excluded_by_workspace(
    ws_root: &Path,
    ws_table: &toml::map::Map<String, toml::Value>,
    candidate: &Path,
) -> bool {
    let Ok(rel) = candidate.strip_prefix(ws_root) else {
        return false;
    };
    let Some(excludes) = ws_table.get("exclude").and_then(toml::Value::as_array) else {
        return false;
    };
    excludes.iter().filter_map(toml::Value::as_str).any(|entry| {
        let norm = normalize_lexical(Path::new(entry));
        !norm.as_os_str().is_empty() && rel.starts_with(&norm)
    })
}

/// Finds nearest Cargo workspace root (containing a `[workspace]` table), else nearest
/// `Cargo.toml` in the ancestor chain from `start`.
/// If an outer `[workspace]` excludes the nearest nested manifest via `[workspace].exclude`,
/// returns that nested manifest directory instead.
pub fn find_workspace_root(start: &Path) -> Option<PathBuf> {
    let mut cur = if start.is_file() {
        start.parent()?
    } else {
        start
    };
    let mut nearest_manifest: Option<PathBuf> = None;
    loop {
        let manifest = cur.join("Cargo.toml");
        if manifest.is_file() {
            if let Ok(content) = std::fs::read_to_string(&manifest) {
                if let Ok(val) = toml::from_str::<toml::Value>(&content) {
                    if let Some(ws_table) = val.get("workspace").and_then(toml::Value::as_table) {
                        if let Some(ref inner) = nearest_manifest {
                            if is_excluded_by_workspace(cur, ws_table, inner) {
                                return Some(inner.clone());
                            }
                        }
                        return Some(cur.to_path_buf());
                    }
                }
            }
            if nearest_manifest.is_none() {
                nearest_manifest = Some(cur.to_path_buf());
            }
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent,
            _ => break,
        }
    }
    nearest_manifest
}

pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(comp.as_os_str()),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Finds project `targone.toml`: walks up from `cwd` when inside a Cargo project,
/// otherwise falls back to walking up from `target_dir`'s parent.
pub fn find_project_config(cwd: &Path, target_dir: Option<&Path>) -> Option<PathBuf> {
    let start_dir = if cwd.is_file() { cwd.parent()? } else { cwd };
    if let Some(ws_root) = find_workspace_root(start_dir) {
        let mut cur = start_dir;
        loop {
            let candidate = cur.join("targone.toml");
            if candidate.is_file() {
                return Some(candidate);
            }
            if cur == ws_root {
                break;
            }
            match cur.parent() {
                Some(parent) if parent != cur => cur = parent,
                _ => break,
            }
        }
        return None;
    }

    if let Some(td) = target_dir.filter(|p| !p.as_os_str().is_empty()) {
        let resolved_td = normalize_lexical(&if td.is_absolute() {
            td.to_path_buf()
        } else {
            start_dir.join(td)
        });
        let mut cur = resolved_td.parent()?;
        loop {
            let candidate = cur.join("targone.toml");
            if candidate.is_file() {
                return Some(candidate);
            }
            match cur.parent() {
                Some(parent) if parent != cur => cur = parent,
                _ => break,
            }
        }
    }
    None
}

/// Resolves Cargo `target/` directory:
/// explicit `--target-dir` -> `CARGO_TARGET_DIR` (relative to `cwd`!) -> `<workspace_root>/target`.
pub fn resolve_target_dir(
    explicit: Option<&Path>,
    cwd: &Path,
    env_cargo_target_dir: Option<&Path>,
    workspace_root: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    if let Some(p) = explicit {
        if p.as_os_str().is_empty() {
            return Err(ConfigError::TargetDirNotFound);
        }
        return Ok(if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        });
    }
    if let Some(env_p) = env_cargo_target_dir.filter(|p| !p.as_os_str().is_empty()) {
        return Ok(if env_p.is_absolute() {
            env_p.to_path_buf()
        } else {
            cwd.join(env_p)
        });
    }
    if let Some(ws) = workspace_root {
        return Ok(ws.join("target"));
    }
    Err(ConfigError::TargetDirNotFound)
}

fn read_partial(path: &Path) -> Result<PartialConfig, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str::<PartialConfig>(&text).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source,
    })
}

pub fn load_config(
    cwd: &Path,
    explicit_config: Option<&Path>,
    explicit_target_dir: Option<&Path>,
    global_override: Option<&Path>,
) -> Result<LoadedConfig, ConfigError> {
    let mut cfg = Config::default();
    let workspace_root = find_workspace_root(cwd);

    let global_path = global_override
        .map(PathBuf::from)
        .or_else(global_config_path)
        .filter(|p| p.is_file());
    if let Some(ref gp) = global_path {
        cfg.merge_partial(read_partial(gp)?);
    }

    let project_path = if let Some(ec) = explicit_config {
        if !ec.is_file() {
            return Err(ConfigError::NotFound(ec.to_path_buf()));
        }
        Some(ec.to_path_buf())
    } else {
        find_project_config(cwd, explicit_target_dir)
    };
    if let Some(ref pp) = project_path {
        cfg.merge_partial(read_partial(pp)?);
    }

    if !cfg.auto.max_size_gb.is_finite() || cfg.auto.max_size_gb < 0.0 {
        return Err(ConfigError::InvalidValue(format!(
            "auto.max_size_gb must be a finite non-negative number, got {}",
            cfg.auto.max_size_gb
        )));
    }

    Ok(LoadedConfig {
        config: cfg,
        global_path,
        project_path,
        workspace_root,
    })
}

pub fn resolve_relative_to(base_file: &Path, rel: &Path) -> PathBuf {
    if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        base_file.parent().unwrap_or_else(|| Path::new(".")).join(rel)
    }
}

pub fn render_default_toml() -> &'static str {
    r#"[general]
default_mode = "clean"          # "clean" | "slim"

[gc]
enabled = true
stale_toolchain_grace_days = 7  # grace days for old rustc groups / legacy v1 / orphans
clean_legacy_layout = true      # only applies when profile layout is Mixed (v2 exists)
clean_orphans = true            # clean orphaned top-level artifacts
# max_idle_days = 90            # unset or 0: active rustc units kept indefinitely
keep_packages = []              # package names never deleted

[incremental]
enabled = true
keep_sessions = 1               # finalized s-* sessions to keep per directory

[compress]
enabled = true                  # active only in slim mode
algorithm = "xpress8k"          # "xpress4k" | "xpress8k" | "xpress16k" | "lzx"
min_size_bytes = 65536          # 64 KiB
min_age_secs = 300              # skip incremental files newer than 5 minutes
threads = 0                     # 0 = clamp(cpu_count / 2, 1, 4)

[dedup]
enabled = false                 # active only in slim mode; opt-in (shared mutable inode caveat)
min_size_bytes = 262144         # 256 KiB
strict_mtime = true

[auto]
enabled = false                 # background auto trigger via targone-wrap
mode = "clean"                  # "clean" | "slim"
max_size_gb = 8.0               # trigger when unique size exceeds threshold
min_interval_secs = 3600        # cooldown updated only after worker acquires lock and finishes
lock_wait_secs = 300            # max seconds worker waits for Cargo locks
low_priority = true             # lower process priority and cap worker to 1 thread in background
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_toml_parses_to_default_config() {
        let parsed: PartialConfig = toml::from_str(render_default_toml()).unwrap();
        let mut cfg = Config::default();
        cfg.merge_partial(parsed);
        assert_eq!(cfg, Config::default());
        assert!(!cfg.dedup.enabled);
        assert!(cfg.auto.low_priority);
        assert_eq!(cfg.gc.max_idle_days, None);
    }

    #[test]
    fn auto_low_priority_can_be_disabled_in_project_config() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("targone.toml"), "[auto]\nlow_priority = false\n").unwrap();
        let loaded = load_config(&ws, None, None, None).unwrap();
        assert!(!loaded.config.auto.low_priority);
    }

    #[test]
    fn cargo_target_dir_relative_resolves_against_cwd_not_workspace_root() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let member = ws.join("crate_a");
        std::fs::create_dir_all(&member).unwrap();
        let resolved = resolve_target_dir(None, &member, Some(Path::new("target_rel")), Some(&ws)).unwrap();
        assert_eq!(resolved, member.join("target_rel"));
    }

    #[test]
    fn project_config_found_from_workspace_subdir_even_with_external_target_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let member = ws.join("crate_a");
        let ext_target = tmp.path().join("ext-target");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::create_dir_all(&ext_target).unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crate_a\"]\n").unwrap();
        std::fs::write(member.join("Cargo.toml"), "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\n").unwrap();
        std::fs::write(ws.join("targone.toml"), "[gc]\nstale_toolchain_grace_days = 14\n").unwrap();

        let loaded = load_config(&member, None, Some(&ext_target), None).unwrap();
        assert_eq!(loaded.workspace_root.as_deref(), Some(ws.as_path()));
        assert_eq!(loaded.project_path.as_deref(), Some(ws.join("targone.toml").as_path()));
        assert_eq!(loaded.config.gc.stale_toolchain_grace_days, 14);
    }

    #[test]
    fn config_precedence_global_then_project() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("global.toml");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(&global, "[gc]\nstale_toolchain_grace_days = 3\nclean_orphans = false\n").unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"a\"\nversion = \"0.1.0\"\n").unwrap();
        std::fs::write(ws.join("targone.toml"), "[gc]\nstale_toolchain_grace_days = 21\n[compress]\nalgorithm = \"xpress16k\"\n").unwrap();

        let loaded = load_config(&ws, None, None, Some(&global)).unwrap();
        assert_eq!(loaded.config.gc.stale_toolchain_grace_days, 21);
        assert!(!loaded.config.gc.clean_orphans);
        assert_eq!(loaded.config.compress.algorithm, CompressionAlgo::Xpress16k);
    }

    #[test]
    fn missing_explicit_config_returns_error() {
        let tmp = tempfile::tempdir().unwrap();
        let err = load_config(tmp.path(), Some(&tmp.path().join("nope.toml")), None, None).unwrap_err();
        assert!(matches!(err, ConfigError::NotFound(_)));
    }

    #[test]
    fn unknown_toml_field_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = tmp.path().join("bad.toml");
        std::fs::write(&bad, "[gc]\nnonexistent = true\n").unwrap();
        let err = load_config(tmp.path(), Some(&bad), None, None).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }));
    }

    #[test]
    fn resolve_target_dir_precedence_and_empty_values() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let member = ws.join("crate_a");
        let explicit = tmp.path().join("explicit-target");
        std::fs::create_dir_all(&member).unwrap();

        // Explicit takes precedence over env and workspace root.
        let r = resolve_target_dir(
            Some(&explicit),
            &member,
            Some(Path::new("env-target")),
            Some(&ws),
        )
        .unwrap();
        assert_eq!(r, explicit);

        // Empty explicit returns TargetDirNotFound.
        let err = resolve_target_dir(Some(Path::new("")), &member, None, Some(&ws)).unwrap_err();
        assert!(matches!(err, ConfigError::TargetDirNotFound));

        // Empty CARGO_TARGET_DIR is ignored and falls back to workspace root.
        let r = resolve_target_dir(None, &member, Some(Path::new("")), Some(&ws)).unwrap();
        assert_eq!(r, ws.join("target"));

        // Neither explicit, env, nor workspace root returns TargetDirNotFound.
        let err = resolve_target_dir(None, &member, Some(Path::new("")), None).unwrap_err();
        assert!(matches!(err, ConfigError::TargetDirNotFound));
    }

    #[test]
    fn find_project_config_fallback_with_relative_target_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let sub = proj.join("sub");
        let target = proj.join("custom-target");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(proj.join("targone.toml"), "[gc]\nclean_orphans = false\n").unwrap();
        let marker = sub.join("file.txt");
        std::fs::write(&marker, "x").unwrap();

        // Outside any Cargo project, relative target_dir resolves against cwd.
        let found = find_project_config(&sub, Some(Path::new("../custom-target")));
        assert_eq!(found.as_deref(), Some(proj.join("targone.toml").as_path()));

        // File cwd is normalized to its parent directory.
        let found_from_file = find_project_config(&marker, Some(Path::new("../custom-target")));
        assert_eq!(
            found_from_file.as_deref(),
            Some(proj.join("targone.toml").as_path())
        );
    }

    #[test]
    fn find_workspace_root_nested_package_and_non_table_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let inner = outer.join("inner");
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir_all(&empty).unwrap();

        // Absent returns None.
        assert_eq!(find_workspace_root(&empty), None);

        // Nested standalone [package] returns itself rather than outer standalone [package].
        std::fs::write(
            outer.join("Cargo.toml"),
            "workspace = \"not-a-table\"\n[package]\nname = \"outer\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            inner.join("Cargo.toml"),
            "[package]\nname = \"inner\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        assert_eq!(find_workspace_root(&inner).as_deref(), Some(inner.as_path()));

        // When outer actually has a [workspace] table, it wins over inner [package].
        std::fs::write(
            outer.join("Cargo.toml"),
            "[workspace]\nmembers = [\"inner\"]\n",
        )
        .unwrap();
        assert_eq!(find_workspace_root(&inner).as_deref(), Some(outer.as_path()));
    }

    #[test]
    fn find_workspace_root_respects_workspace_exclude() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let member = ws.join("crates").join("app");
        let excluded = ws.join("examples").join("plugins");
        let excluded_nested = excluded.join("nested");
        let similar_prefix = ws.join("vendor2");
        for dir in [&member, &excluded_nested, &similar_prefix] {
            std::fs::create_dir_all(dir).unwrap();
        }

        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/app\"]\nexclude = [\"./examples/plugins/\", \"vendor\"]\n",
        )
        .unwrap();
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            excluded.join("Cargo.toml"),
            "[package]\nname = \"plugins\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            excluded_nested.join("Cargo.toml"),
            "[package]\nname = \"nested\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            similar_prefix.join("Cargo.toml"),
            "[package]\nname = \"vendor2\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        assert_eq!(find_workspace_root(&member).as_deref(), Some(ws.as_path()));
        assert_eq!(
            find_workspace_root(&excluded).as_deref(),
            Some(excluded.as_path())
        );
        assert_eq!(
            find_workspace_root(&excluded_nested).as_deref(),
            Some(excluded_nested.as_path())
        );
        assert_eq!(
            find_workspace_root(&similar_prefix).as_deref(),
            Some(ws.as_path())
        );
    }

    #[test]
    fn max_idle_days_zero_overrides_global_to_none() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("global.toml");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(&global, "[gc]\nmax_idle_days = 90\n").unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("targone.toml"), "[gc]\nmax_idle_days = 0\n").unwrap();

        let loaded = load_config(&ws, None, None, Some(&global)).unwrap();
        assert_eq!(loaded.config.gc.max_idle_days, None);
    }

    #[test]
    fn invalid_auto_max_size_gb_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        for bad_val in ["-1.0", "nan", "inf"] {
            let bad = tmp.path().join(format!("bad_{bad_val}.toml"));
            std::fs::write(&bad, format!("[auto]\nmax_size_gb = {bad_val}\n")).unwrap();
            let err = load_config(tmp.path(), Some(&bad), None, None).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidValue(_)),
                "expected InvalidValue for {bad_val}, got {err:?}"
            );
        }
    }

    #[test]
    fn global_config_path_from_filters_empty_and_relative_env_vars() {
        use std::ffi::OsStr;

        #[cfg(windows)]
        {
            assert_eq!(global_config_path_from(Some(OsStr::new("")), None, None), None);
            assert_eq!(global_config_path_from(None, None, None), None);
            let appdata = PathBuf::from(r"C:\Users\dev\AppData\Roaming");
            assert_eq!(
                global_config_path_from(Some(appdata.as_os_str()), None, None),
                Some(appdata.join("targone").join("config.toml"))
            );
        }

        #[cfg(not(windows))]
        {
            // Empty or relative XDG_CONFIG_HOME falls back to HOME.
            assert_eq!(
                global_config_path_from(None, Some(OsStr::new("")), Some(OsStr::new("/home/dev"))),
                Some(PathBuf::from("/home/dev/.config/targone/config.toml"))
            );
            assert_eq!(
                global_config_path_from(
                    None,
                    Some(OsStr::new("relative/xdg")),
                    Some(OsStr::new("/home/dev"))
                ),
                Some(PathBuf::from("/home/dev/.config/targone/config.toml"))
            );
            // Absolute XDG_CONFIG_HOME wins.
            assert_eq!(
                global_config_path_from(
                    None,
                    Some(OsStr::new("/xdg")),
                    Some(OsStr::new("/home/dev"))
                ),
                Some(PathBuf::from("/xdg/targone/config.toml"))
            );
            // Empty HOME returns None when XDG_CONFIG_HOME is unset/empty/relative.
            assert_eq!(
                global_config_path_from(None, Some(OsStr::new("relative")), Some(OsStr::new(""))),
                None
            );
            assert_eq!(global_config_path_from(None, None, None), None);
        }
    }
}
