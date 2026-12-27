pub mod compress;
pub mod dedup;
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
    pub excluded_paths: HashSet<String>,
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
        let s = s.replace('/', "\\").to_ascii_lowercase();
        if let Some(rest) = s.strip_prefix(r"\\?\unc\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            s
        }
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

/// Returns `true` if `path` equals or lies beneath any normalized path key in `excluded`.
pub(crate) fn is_under_excluded(path: &Path, excluded: &HashSet<String>) -> bool {
    if excluded.is_empty() {
        return false;
    }
    for anc in path.ancestors() {
        if excluded.contains(&norm_path_key(anc)) {
            return true;
        }
    }
    false
}

/// Checks `symlink_metadata` on every path component strictly beneath `target_dir`
/// so neither leaf nor intermediate symlinks inside `target_dir` can redirect deletion.
pub(crate) fn ensure_non_symlink_within_target(
    target_dir: &Path,
    path: &Path,
) -> Result<std::path::PathBuf, String> {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!("refusing path containing '..': {}", path.display()));
    }
    let canon_root = std::fs::canonicalize(target_dir).map_err(|e| {
        format!(
            "failed to canonicalize target_dir {}: {e}",
            target_dir.display()
        )
    })?;
    let root_key = norm_path_key(target_dir);
    let canon_root_key = norm_path_key(&canon_root);
    let mut cur = path;
    let mut reached_root = false;
    loop {
        let cur_key = norm_path_key(cur);
        if cur_key == root_key || cur_key == canon_root_key {
            reached_root = true;
            break;
        }
        let meta = std::fs::symlink_metadata(cur).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            return Err("refusing to follow symlink".to_string());
        }
        if let Ok(cur_canon) = std::fs::canonicalize(cur) {
            if cur_canon == canon_root {
                reached_root = true;
                break;
            }
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent,
            _ => break,
        }
    }
    if !reached_root {
        return Err(format!(
            "path escapes target_dir: {} not strictly inside {}",
            path.display(),
            canon_root.display()
        ));
    }
    crate::model::ensure_within_target(target_dir, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_non_symlink_within_target_rejects_intermediate_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let outside = tmp.path().join("outside");
        let child = outside.join("sub");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&child).unwrap();
        let link = target.join("link");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, &link).is_ok();
        if !linked {
            // Unprivileged Windows environment without Developer Mode cannot create symlinks.
            return;
        }
        let candidate = link.join("sub");
        assert_eq!(
            ensure_non_symlink_within_target(&target, &candidate).unwrap_err(),
            "refusing to follow symlink"
        );
    }
}
