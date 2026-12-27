use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Clean,
    Slim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetLayout {
    Empty,
    V1,
    V2,
    Mixed,
}

/// Windows WOF `FILE_PROVIDER_COMPRESSION_*` constants (non-monotonic!).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionAlgo {
    Xpress4k,
    Xpress8k,
    Xpress16k,
    Lzx,
}

impl CompressionAlgo {
    pub const fn win_wof_id(self) -> u32 {
        match self {
            CompressionAlgo::Xpress4k => 0,
            CompressionAlgo::Lzx => 1,
            CompressionAlgo::Xpress8k => 2,
            CompressionAlgo::Xpress16k => 3,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            CompressionAlgo::Xpress4k => "xpress4k",
            CompressionAlgo::Xpress8k => "xpress8k",
            CompressionAlgo::Xpress16k => "xpress16k",
            CompressionAlgo::Lzx => "lzx",
        }
    }
}

impl FromStr for CompressionAlgo {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "xpress4k" => Ok(Self::Xpress4k),
            "xpress8k" => Ok(Self::Xpress8k),
            "xpress16k" => Ok(Self::Xpress16k),
            "lzx" => Ok(Self::Lzx),
            other => Err(format!(
                "unsupported compression algorithm '{other}' (expected: xpress4k, xpress8k, xpress16k, lzx)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileId {
    pub volume: u64,
    pub index: u128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub id: FileId,
    pub link_count: u64,
    pub logical_size: u64,
    pub allocated_size: u64,
    pub wof_backed: bool,
    pub mtime: Option<SystemTime>,
    pub mtime_ns: Option<i128>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsCapabilities {
    pub fs_name: String,
    pub supports_hardlinks: bool,
    pub supports_transparent_compression: bool,
    pub compression_note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionCategory {
    OldRustc,
    SupersededUnit,
    IdleExpired,
    LegacyV1,
    Orphan,
    StaleIncrementalDir,
    StaleSession,
    CompressFile,
    HardlinkDedup,
}

impl ActionCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OldRustc => "old-rustc",
            Self::SupersededUnit => "superseded-unit",
            Self::IdleExpired => "idle-expired",
            Self::LegacyV1 => "legacy-v1",
            Self::Orphan => "orphan",
            Self::StaleIncrementalDir => "stale-incremental-dir",
            Self::StaleSession => "stale-session",
            Self::CompressFile => "compress-file",
            Self::HardlinkDedup => "hardlink-dedup",
        }
    }

    pub const fn is_destructive(self) -> bool {
        matches!(
            self,
            Self::OldRustc
                | Self::SupersededUnit
                | Self::IdleExpired
                | Self::LegacyV1
                | Self::Orphan
                | Self::StaleIncrementalDir
                | Self::StaleSession
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlannedAction {
    RemoveDir {
        category: ActionCategory,
        profile_id: String,
        path: PathBuf,
        estimated_bytes: u64,
        reason: String,
    },
    RemoveFile {
        category: ActionCategory,
        profile_id: String,
        path: PathBuf,
        estimated_bytes: u64,
        reason: String,
    },
    Compress {
        profile_id: String,
        path: PathBuf,
        logical_bytes: u64,
        algo: CompressionAlgo,
    },
    Hardlink {
        profile_id: String,
        canonical_profile_id: String,
        canonical: PathBuf,
        duplicate: PathBuf,
        saved_bytes: u64,
    },
}

impl PlannedAction {
    pub fn category(&self) -> ActionCategory {
        match self {
            Self::RemoveDir { category, .. } | Self::RemoveFile { category, .. } => *category,
            Self::Compress { .. } => ActionCategory::CompressFile,
            Self::Hardlink { .. } => ActionCategory::HardlinkDedup,
        }
    }

    pub fn estimated_bytes(&self) -> u64 {
        match self {
            Self::RemoveDir { estimated_bytes, .. } | Self::RemoveFile { estimated_bytes, .. } => {
                *estimated_bytes
            }
            Self::Compress { logical_bytes, .. } => *logical_bytes,
            Self::Hardlink { saved_bytes, .. } => *saved_bytes,
        }
    }

    pub fn primary_path(&self) -> &Path {
        match self {
            Self::RemoveDir { path, .. }
            | Self::RemoveFile { path, .. }
            | Self::Compress { path, .. } => path,
            Self::Hardlink { duplicate, .. } => duplicate,
        }
    }

    pub fn profile_id(&self) -> &str {
        match self {
            Self::RemoveDir { profile_id, .. }
            | Self::RemoveFile { profile_id, .. }
            | Self::Compress { profile_id, .. }
            | Self::Hardlink { profile_id, .. } => profile_id,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PassPlan {
    pub name: String,
    pub actions: Vec<PlannedAction>,
    pub skipped: Vec<SkippedItem>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedItem {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategorySummary {
    pub category: ActionCategory,
    pub count: usize,
    pub estimated_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PassReport {
    pub name: String,
    pub categories: Vec<CategorySummary>,
    pub actions_count: usize,
    pub reclaimed_bytes: u64,
    pub skipped: Vec<SkippedItem>,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeSnapshot {
    pub file_count: u64,
    pub unique_file_count: u64,
    pub apparent_bytes: u64,
    pub unique_logical_bytes: u64,
    pub allocated_bytes: u64,
    pub compressed_file_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregateReport {
    pub schema_version: u32,
    pub target_dir: PathBuf,
    pub mode: Mode,
    pub dry_run: bool,
    pub layout: TargetLayout,
    pub capabilities: FsCapabilities,
    pub before: SizeSnapshot,
    pub after: SizeSnapshot,
    pub reclaimed_bytes: u64,
    pub elapsed_ms: u64,
    pub passes: Vec<PassReport>,
}

/// Ensures `candidate` resides strictly inside `target_root` without escaping via `..` or symlinks.
pub fn ensure_within_target(target_root: &Path, candidate: &Path) -> Result<PathBuf, String> {
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(format!(
            "refusing path containing '..': {}",
            candidate.display()
        ));
    }
    let canon_root = std::fs::canonicalize(target_root)
        .map_err(|e| format!("failed to canonicalize target_dir {}: {e}", target_root.display()))?;
    let canon_cand = std::fs::canonicalize(candidate)
        .map_err(|e| format!("failed to canonicalize {}: {e}", candidate.display()))?;
    if canon_cand == canon_root || !canon_cand.starts_with(&canon_root) {
        return Err(format!(
            "path escapes target_dir: {} not strictly inside {}",
            canon_cand.display(),
            canon_root.display()
        ));
    }
    Ok(canon_cand)
}

pub fn summarize_categories(actions: &[PlannedAction]) -> Vec<CategorySummary> {
    let mut map: std::collections::BTreeMap<&'static str, CategorySummary> =
        std::collections::BTreeMap::new();
    for action in actions {
        let cat = action.category();
        let entry = map.entry(cat.as_str()).or_insert(CategorySummary {
            category: cat,
            count: 0,
            estimated_bytes: 0,
        });
        entry.count += 1;
        entry.estimated_bytes = entry.estimated_bytes.saturating_add(action.estimated_bytes());
    }
    map.into_values().collect()
}

pub fn system_time_to_ns(t: SystemTime) -> i128 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

pub fn system_time_to_unix_secs(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compression_algo_ids_match_windows_wof() {
        assert_eq!(CompressionAlgo::Xpress4k.win_wof_id(), 0);
        assert_eq!(CompressionAlgo::Lzx.win_wof_id(), 1);
        assert_eq!(CompressionAlgo::Xpress8k.win_wof_id(), 2);
        assert_eq!(CompressionAlgo::Xpress16k.win_wof_id(), 3);
        assert_eq!(
            "XPRESS16K".parse::<CompressionAlgo>().unwrap(),
            CompressionAlgo::Xpress16k
        );
        assert!("zstd".parse::<CompressionAlgo>().is_err());
    }

    #[test]
    fn ensure_within_target_blocks_root_parent_and_outside_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let inside = target.join("debug").join("foo");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        assert!(ensure_within_target(&target, &inside).is_ok());
        assert!(ensure_within_target(&target, &target).is_err());
        assert!(ensure_within_target(&target, &outside).is_err());
        assert!(ensure_within_target(
            &target,
            &target.join("debug").join("..").join("..").join("outside")
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_within_target_blocks_symlink_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = target.join("escape");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(ensure_within_target(&target, &link).is_err());
    }
}
