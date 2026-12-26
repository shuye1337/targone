pub mod gc;
pub mod incremental;

use crate::config::Config;
use crate::ledger::LedgerEntry;
use crate::model::{PassPlan, PassReport};
use crate::platform::{Compressor, FsProbe};
use crate::scanner::TargetScan;
use std::collections::HashSet;
use std::path::Path;
use std::time::SystemTime;

pub struct ScanContext<'a> {
    pub scan: &'a TargetScan,
    pub ledger: Option<&'a [LedgerEntry]>,
    pub probe: &'a dyn FsProbe,
    pub compressor: &'a dyn Compressor,
    pub now: SystemTime,
    pub installed_rustc_ids: Option<HashSet<String>>,
    pub force_legacy: bool,
    pub drop_old_rustc: bool,
    pub with_dedup: bool,
}

pub struct ApplyContext<'a> {
    pub target_dir: &'a Path,
    pub locked_profiles: &'a HashSet<String>,
    pub probe: &'a dyn FsProbe,
    pub compressor: &'a dyn Compressor,
}

pub trait Pass {
    fn name(&self) -> &'static str;
    fn plan(&self, ctx: &ScanContext<'_>, cfg: &Config) -> PassPlan;
    fn apply(&self, plan: &PassPlan, ctx: &ApplyContext<'_>) -> PassReport;
}

/// Normalizes a filesystem path into a canonical comparison key across ledger and scanner outputs.
pub(crate) fn norm_path_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    #[cfg(windows)]
    {
        let s = s.replace('/', "\\");
        let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            s
        };
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

/// Checks `symlink_metadata` first so symlinks inside `target_dir` cannot redirect deletion.
pub(crate) fn ensure_non_symlink_within_target(
    target_dir: &Path,
    path: &Path,
) -> Result<std::path::PathBuf, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return Err("refusing to follow symlink".to_string());
    }
    crate::model::ensure_within_target(target_dir, path)
}
