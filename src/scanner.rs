use crate::model::{FileId, FileMeta, SizeSnapshot, TargetLayout};
use crate::platform::FsProbe;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use walkdir::WalkDir;

const IGNORED_TOP_DIRS: [&str; 6] = [
    "cargo-timings",
    "tmp",
    ".targone",
    "doc",
    "package",
    "criterion",
];
const CARGO_MARKERS: [&str; 7] = [
    ".cargo-lock",
    ".cargo-build-lock",
    ".cargo-artifact-lock",
    "build",
    "deps",
    "incremental",
    ".fingerprint",
];
pub const TOP_LEVEL_ARTIFACT_EXTS: [&str; 9] = [
    "exe", "dll", "lib", "pdb", "rlib", "d", "exp", "so", "dylib",
];
// Note: `.a` is intentionally excluded from TOP_LEVEL_ARTIFACT_EXTS (§4.4), so it is not listed here.
const STRIP_LIB_PREFIX_EXTS: [&str; 3] = ["rlib", "so", "dylib"];
const FP_TARGET_PREFIXES: [&str; 7] = [
    "lib-",
    "bin-",
    "cdylib-",
    "staticlib-",
    "test-",
    "example-",
    "bench-",
];

#[derive(Debug, Deserialize)]
struct FingerprintJson {
    rustc: Option<u64>,
}

#[derive(Debug, Clone)]
pub enum UnitParseState {
    Parsed {
        rustc_hash: u64,
        invoked_mtime: Option<SystemTime>,
    },
    Unparsed,
}

#[derive(Debug, Clone)]
pub struct V2Unit {
    pub profile_id: String,
    pub pkg_name: String,
    pub unit_id: String,
    pub unit_dir: PathBuf,
    pub has_run_dir: bool,
    pub target_names: Vec<String>,
    pub latest_mtime: Option<SystemTime>,
    pub state: UnitParseState,
    pub estimated_bytes: u64,
    pub out_file_ids: Vec<(String, FileId, Option<SystemTime>)>,
}

#[derive(Debug, Clone)]
pub struct LegacyItem {
    pub path: PathBuf,
    pub latest_mtime: Option<SystemTime>,
    pub estimated_bytes: u64,
    pub file_ids: Vec<FileId>,
}

#[derive(Debug, Clone)]
pub struct TopLevelArtifact {
    pub path: PathBuf,
    pub ext: String,
    pub normalized_stem: String,
    pub file_id: FileId,
    pub link_count: u64,
    pub size: u64,
    pub mtime: Option<SystemTime>,
}

#[derive(Debug, Clone)]
pub struct IncSession {
    pub path: PathBuf,
    pub lock_path: Option<PathBuf>,
    pub latest_mtime: Option<SystemTime>,
    pub finalized: bool,
    pub estimated_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct IncCrateDir {
    pub crate_name: String,
    pub path: PathBuf,
    pub latest_mtime: Option<SystemTime>,
    pub estimated_bytes: u64,
    pub sessions: Vec<IncSession>,
}

#[derive(Debug, Clone)]
pub struct ProfileScan {
    pub profile_id: String,
    pub dir: PathBuf,
    pub layout: TargetLayout,
    pub v2_units: Vec<V2Unit>,
    pub legacy_items: Vec<LegacyItem>,
    pub top_level_artifacts: Vec<TopLevelArtifact>,
    pub incremental_dirs: Vec<IncCrateDir>,
    pub target_latest_ts: HashMap<String, SystemTime>,
}

#[derive(Debug, Clone)]
pub struct TargetScan {
    pub target_dir: PathBuf,
    pub layout: TargetLayout,
    pub profiles: Vec<ProfileScan>,
    pub snapshot: SizeSnapshot,
    pub meta_cache: HashMap<PathBuf, FileMeta>,
}

fn is_ignored_dir_name(name: &str) -> bool {
    IGNORED_TOP_DIRS.contains(&name) || name.starts_with("flycheck")
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        .unwrap_or(false)
}

fn is_real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        .unwrap_or(false)
}

fn has_cargo_marker(dir: &Path) -> bool {
    CARGO_MARKERS
        .iter()
        .any(|m| std::fs::symlink_metadata(dir.join(m)).is_ok())
}

pub(crate) fn is_hex_16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Derives `s-<ts>-<id>.lock` inside `inc_dir` for an incremental session directory name.
pub(crate) fn session_lock_path(inc_dir: &Path, session_name: &str) -> Option<PathBuf> {
    if !session_name.starts_with("s-") {
        return None;
    }
    let parts: Vec<&str> = session_name.splitn(4, '-').collect();
    (parts.len() >= 3).then(|| inc_dir.join(format!("{}-{}-{}.lock", parts[0], parts[1], parts[2])))
}

fn is_legacy_build_dir_name(name: &str) -> bool {
    name.len() > 17
        && name.as_bytes()[name.len() - 17] == b'-'
        && is_hex_16(&name[name.len() - 16..])
}

pub fn normalize_artifact_stem(path: &Path) -> Option<(String, String)> {
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    if !TOP_LEVEL_ARTIFACT_EXTS.contains(&ext.as_str()) {
        return None;
    }
    let stem = path.file_stem()?.to_string_lossy().replace('-', "_");
    let stripped = if STRIP_LIB_PREFIX_EXTS.contains(&ext.as_str()) {
        match stem.strip_prefix("lib") {
            Some(rest) if !rest.is_empty() => rest.to_string(),
            _ => stem,
        }
    } else {
        stem
    };
    Some((ext, stripped))
}

pub fn discover_profile_dirs(target_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(rd1) = std::fs::read_dir(target_dir) else {
        return out;
    };
    let mut d1_paths: Vec<PathBuf> = rd1
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.path())
        .collect();
    d1_paths.sort();

    for d1 in d1_paths {
        let name1 = d1
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if is_ignored_dir_name(&name1) {
            continue;
        }
        if has_cargo_marker(&d1) {
            out.push((name1, d1));
            continue;
        }
        // Depth 2: target/<triple>/<profile>
        if let Ok(rd2) = std::fs::read_dir(&d1) {
            let mut d2_paths: Vec<PathBuf> = rd2
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|e| e.path())
                .collect();
            d2_paths.sort();
            for d2 in d2_paths {
                let name2 = d2
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                if is_ignored_dir_name(&name2) {
                    continue;
                }
                if has_cargo_marker(&d2) {
                    out.push((format!("{name1}/{name2}"), d2));
                }
            }
        }
    }
    out
}

fn probe_worker_count() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    (cpus / 2).clamp(1, 4)
}

#[derive(Default)]
struct SnapshotCollector {
    snapshot: SizeSnapshot,
    seen_fids: HashSet<FileId>,
    meta_cache: HashMap<PathBuf, FileMeta>,
    failed_paths: HashSet<PathBuf>,
    queued: HashSet<PathBuf>,
    pending: Vec<PathBuf>,
}

impl SnapshotCollector {
    fn queue_path(&mut self, path: &Path) -> bool {
        if self.queued.contains(path)
            || self.meta_cache.contains_key(path)
            || self.failed_paths.contains(path)
        {
            return false;
        }
        let owned = path.to_path_buf();
        self.queued.insert(owned.clone());
        self.pending.push(owned);
        true
    }

    fn queue_dir_files(&mut self, dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for entry in WalkDir::new(dir)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let p = entry.path();
            if self.queue_path(p) {
                files.push(p.to_path_buf());
            }
        }
        files
    }

    fn queue_remaining(&mut self, root: &Path) {
        for entry in WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let _ = self.queue_path(entry.path());
        }
    }

    fn flush(&mut self, probe: &dyn FsProbe) {
        self.flush_with_threads(probe, None);
    }

    fn flush_with_threads(&mut self, probe: &dyn FsProbe, max_threads: Option<usize>) {
        let unprobed = std::mem::take(&mut self.pending);
        self.queued.clear();
        if unprobed.is_empty() {
            return;
        }
        let threads = max_threads
            .filter(|&n| n > 0)
            .unwrap_or_else(probe_worker_count)
            .min(unprobed.len());
        let results: Vec<(PathBuf, Option<FileMeta>)> = if unprobed.len() < 64 || threads <= 1 {
            unprobed
                .into_iter()
                .map(|p| {
                    let m = probe.file_meta(&p).ok();
                    (p, m)
                })
                .collect()
        } else {
            let chunk_size = unprobed.len().div_ceil(threads);
            let mut batches: Vec<Vec<(PathBuf, Option<FileMeta>)>> = Vec::with_capacity(threads);
            std::thread::scope(|s| {
                let handles: Vec<_> = unprobed
                    .chunks(chunk_size.max(1))
                    .map(|chunk| {
                        s.spawn(move || {
                            let mut out = Vec::with_capacity(chunk.len());
                            for p in chunk {
                                let m = probe.file_meta(p).ok();
                                out.push((p.clone(), m));
                            }
                            out
                        })
                    })
                    .collect();
                for h in handles {
                    batches.push(h.join().unwrap());
                }
            });
            batches.into_iter().flatten().collect()
        };
        for (path, meta_opt) in results {
            match meta_opt {
                Some(meta) => self.record_meta(path, meta),
                None => {
                    self.failed_paths.insert(path);
                }
            }
        }
    }

    fn record_meta(&mut self, path: PathBuf, meta: FileMeta) {
        self.snapshot.file_count += 1;
        self.snapshot.apparent_bytes = self
            .snapshot
            .apparent_bytes
            .saturating_add(meta.logical_size);
        if self.seen_fids.insert(meta.id) {
            self.snapshot.unique_file_count += 1;
            self.snapshot.unique_logical_bytes = self
                .snapshot
                .unique_logical_bytes
                .saturating_add(meta.logical_size);
            self.snapshot.allocated_bytes = self
                .snapshot
                .allocated_bytes
                .saturating_add(meta.allocated_size);
            if meta.wof_backed {
                self.snapshot.compressed_file_count += 1;
            }
        }
        self.meta_cache.insert(path, meta);
    }
}

struct PendingV2Unit {
    profile_id: String,
    pkg_name: String,
    unit_id: String,
    unit_dir: PathBuf,
    out_dir: PathBuf,
    has_run_dir: bool,
    target_names: Vec<String>,
    state: UnitParseState,
    files: Vec<PathBuf>,
}

struct PendingLegacyItem {
    path: PathBuf,
    files: Vec<PathBuf>,
}

struct PendingTopArtifact {
    path: PathBuf,
    ext: String,
    normalized_stem: String,
}

struct PendingIncSession {
    path: PathBuf,
    lock_path: Option<PathBuf>,
    finalized: bool,
    files: Vec<PathBuf>,
}

struct PendingIncCrateDir {
    crate_name: String,
    path: PathBuf,
    sessions: Vec<PendingIncSession>,
}

struct PendingProfile {
    profile_id: String,
    dir: PathBuf,
    layout: TargetLayout,
    v2_units: Vec<PendingV2Unit>,
    legacy_items: Vec<PendingLegacyItem>,
    top_level_artifacts: Vec<PendingTopArtifact>,
    incremental_dirs: Vec<PendingIncCrateDir>,
}

fn summarize_files(
    files: &[PathBuf],
    meta_cache: &HashMap<PathBuf, FileMeta>,
) -> (u64, Option<SystemTime>, Vec<FileId>) {
    let mut bytes = 0u64;
    let mut latest: Option<SystemTime> = None;
    let mut fids = Vec::with_capacity(files.len());
    for p in files {
        if let Some(fm) = meta_cache.get(p) {
            bytes = bytes.saturating_add(fm.logical_size);
            if let Some(m) = fm.mtime {
                latest = Some(latest.map_or(m, |prev| prev.max(m)));
            }
            fids.push(fm.id);
        }
    }
    (bytes, latest, fids)
}

fn collect_v2_unit(
    profile_id: &str,
    pkg_name: &str,
    unit_id: &str,
    unit_dir: &Path,
    collector: &mut SnapshotCollector,
) -> PendingV2Unit {
    let fp_dir = unit_dir.join("fingerprint");
    let out_dir = unit_dir.join("out");
    let has_run_dir = is_real_dir(&unit_dir.join("run"));

    let mut rustc_hash: Option<u64> = None;
    let mut invoked_mtime: Option<SystemTime> = None;
    let mut target_names = Vec::new();
    let mut any_json_seen = false;
    let mut parse_failed = false;

    if is_real_dir(&fp_dir) {
        if let Ok(rd) = std::fs::read_dir(&fp_dir) {
            for entry in rd.filter_map(|e| e.ok()) {
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let fname = entry.file_name().to_string_lossy().to_string();
                let path = entry.path();
                if fname == "invoked.timestamp" {
                    invoked_mtime = std::fs::symlink_metadata(&path)
                        .and_then(|m| m.modified())
                        .ok();
                } else if let Some(stem) = fname.strip_suffix(".json") {
                    any_json_seen = true;
                    match std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|s| serde_json::from_str::<FingerprintJson>(&s).ok())
                    {
                        Some(fp) => {
                            if let Some(r) = fp.rustc {
                                match rustc_hash {
                                    Some(existing) if existing != r => parse_failed = true,
                                    _ => rustc_hash = Some(r),
                                }
                            }
                        }
                        None => parse_failed = true,
                    }
                    for prefix in FP_TARGET_PREFIXES {
                        if let Some(rest) = stem.strip_prefix(prefix) {
                            let norm = rest.replace('-', "_");
                            if !target_names.contains(&norm) {
                                target_names.push(norm);
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    let pkg_norm = pkg_name.replace('-', "_");
    if !target_names.contains(&pkg_norm) {
        target_names.push(pkg_norm);
    }

    let files = collector.queue_dir_files(unit_dir);

    let state = match (any_json_seen, parse_failed, rustc_hash) {
        (true, false, Some(h)) => UnitParseState::Parsed {
            rustc_hash: h,
            invoked_mtime,
        },
        _ => UnitParseState::Unparsed,
    };

    PendingV2Unit {
        profile_id: profile_id.to_string(),
        pkg_name: pkg_name.to_string(),
        unit_id: unit_id.to_string(),
        unit_dir: unit_dir.to_path_buf(),
        out_dir,
        has_run_dir,
        target_names,
        state,
        files,
    }
}

fn collect_incremental(
    profile_dir: &Path,
    collector: &mut SnapshotCollector,
) -> Vec<PendingIncCrateDir> {
    let inc_root = profile_dir.join("incremental");
    if !is_real_dir(&inc_root) {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(&inc_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.filter_map(|e| e.ok()) {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let dir = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let crate_name = match name.rfind('-') {
            Some(pos) => name[..pos].to_string(),
            None => name.clone(),
        };
        let mut sessions = Vec::new();
        if let Ok(srd) = std::fs::read_dir(&dir) {
            for se in srd.filter_map(|e| e.ok()) {
                if !se.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let sp = se.path();
                let sname = se.file_name().to_string_lossy().to_string();
                if !sname.starts_with("s-") {
                    continue;
                }
                let files = collector.queue_dir_files(&sp);
                let finalized = ["dep-graph.bin", "query-cache.bin", "work-products.bin"]
                    .iter()
                    .all(|f| {
                        std::fs::symlink_metadata(sp.join(f))
                            .map(|m| {
                                !m.file_type().is_symlink()
                                    && m.file_type().is_file()
                                    && m.len() > 0
                            })
                            .unwrap_or(false)
                    });
                // Lock file format: s-<ts>-<id>.lock for dir s-<ts>-<id>-<hash>
                let lock_path = session_lock_path(&dir, &sname).filter(|lp| is_real_file(lp));
                sessions.push(PendingIncSession {
                    path: sp,
                    lock_path,
                    finalized,
                    files,
                });
            }
        }
        out.push(PendingIncCrateDir {
            crate_name,
            path: dir,
            sessions,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn out_max_mtime(u: &V2Unit) -> Option<SystemTime> {
    u.out_file_ids.iter().filter_map(|(_, _, m)| *m).max()
}

/// Returns the active rustc hash group (max `invoked_mtime`, falling back to max `out/` mtime).
pub fn active_rustc_group(v2_units: &[V2Unit]) -> Option<u64> {
    let mut group_max: HashMap<u64, SystemTime> = HashMap::new();
    for u in v2_units {
        if let UnitParseState::Parsed {
            rustc_hash,
            invoked_mtime,
        } = u.state
        {
            if let Some(t) = invoked_mtime.or_else(|| out_max_mtime(u)) {
                group_max
                    .entry(rustc_hash)
                    .and_modify(|prev| {
                        if t > *prev {
                            *prev = t;
                        }
                    })
                    .or_insert(t);
            }
        }
    }
    group_max
        .into_iter()
        .max_by_key(|(h, t)| (*t, *h))
        .map(|(h, _)| h)
}

pub fn build_target_latest_ts(v2_units: &[V2Unit]) -> HashMap<String, SystemTime> {
    let active_group = active_rustc_group(v2_units);

    let mut map: HashMap<String, SystemTime> = HashMap::new();
    for u in v2_units {
        let (rustc_hash, invoked_mtime) = match u.state {
            UnitParseState::Parsed {
                rustc_hash,
                invoked_mtime,
            } => (rustc_hash, invoked_mtime),
            UnitParseState::Unparsed => continue,
        };
        if active_group != Some(rustc_hash) {
            continue;
        }
        let Some(t) = invoked_mtime.or_else(|| out_max_mtime(u)) else {
            continue;
        };
        for key in &u.target_names {
            map.entry(key.clone())
                .and_modify(|prev| {
                    if t > *prev {
                        *prev = t;
                    }
                })
                .or_insert(t);
        }
    }
    map
}

fn collect_profile(
    profile_id: String,
    dir: PathBuf,
    collector: &mut SnapshotCollector,
) -> PendingProfile {
    let mut v2_units = Vec::new();
    let mut legacy_items = Vec::new();
    let mut has_v1 = false;

    for v1_name in ["deps", ".fingerprint"] {
        let p = dir.join(v1_name);
        if is_real_dir(&p) {
            has_v1 = true;
            let files = collector.queue_dir_files(&p);
            legacy_items.push(PendingLegacyItem { path: p, files });
        }
    }

    let build_dir = dir.join("build");
    if is_real_dir(&build_dir) {
        if let Ok(rd) = std::fs::read_dir(&build_dir) {
            for entry in rd.filter_map(|e| e.ok()) {
                if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                let mut found_v2_child = false;
                if let Ok(sub_rd) = std::fs::read_dir(&p) {
                    for se in sub_rd.filter_map(|e| e.ok()) {
                        if !se.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                            continue;
                        }
                        let sp = se.path();
                        if is_real_dir(&sp.join("fingerprint")) && is_real_dir(&sp.join("out")) {
                            found_v2_child = true;
                            let uid = se.file_name().to_string_lossy().to_string();
                            v2_units.push(collect_v2_unit(&profile_id, &name, &uid, &sp, collector));
                        }
                    }
                }
                if !found_v2_child && is_legacy_build_dir_name(&name) {
                    has_v1 = true;
                    let files = collector.queue_dir_files(&p);
                    legacy_items.push(PendingLegacyItem { path: p, files });
                }
            }
        }
    }

    let has_v2 = !v2_units.is_empty();
    let layout = match (has_v1, has_v2) {
        (true, true) => TargetLayout::Mixed,
        (true, false) => TargetLayout::V1,
        (false, true) => TargetLayout::V2,
        (false, false) => TargetLayout::Empty,
    };

    let mut top_level_artifacts = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.filter_map(|e| e.ok()) {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let p = entry.path();
            let Some((ext, norm_stem)) = normalize_artifact_stem(&p) else {
                continue;
            };
            if collector.queue_path(&p) {
                top_level_artifacts.push(PendingTopArtifact {
                    path: p,
                    ext,
                    normalized_stem: norm_stem,
                });
            }
        }
    }

    let incremental_dirs = collect_incremental(&dir, collector);

    PendingProfile {
        profile_id,
        dir,
        layout,
        v2_units,
        legacy_items,
        top_level_artifacts,
        incremental_dirs,
    }
}

fn finalize_profile(
    pending: PendingProfile,
    meta_cache: &HashMap<PathBuf, FileMeta>,
) -> ProfileScan {
    let v2_units: Vec<V2Unit> = pending
        .v2_units
        .into_iter()
        .map(|u| {
            let mut estimated_bytes = 0u64;
            let mut latest_mtime: Option<SystemTime> = None;
            let mut out_file_ids = Vec::new();
            for p in &u.files {
                if let Some(fm) = meta_cache.get(p) {
                    estimated_bytes = estimated_bytes.saturating_add(fm.logical_size);
                    if let Some(m) = fm.mtime {
                        latest_mtime = Some(latest_mtime.map_or(m, |prev| prev.max(m)));
                    }
                    if p.parent() == Some(u.out_dir.as_path()) {
                        let fname = p
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        out_file_ids.push((fname, fm.id, fm.mtime));
                    }
                }
            }
            V2Unit {
                profile_id: u.profile_id,
                pkg_name: u.pkg_name,
                unit_id: u.unit_id,
                unit_dir: u.unit_dir,
                has_run_dir: u.has_run_dir,
                target_names: u.target_names,
                latest_mtime,
                state: u.state,
                estimated_bytes,
                out_file_ids,
            }
        })
        .collect();

    let legacy_items: Vec<LegacyItem> = pending
        .legacy_items
        .into_iter()
        .map(|item| {
            let (bytes, mtime, fids) = summarize_files(&item.files, meta_cache);
            LegacyItem {
                path: item.path,
                latest_mtime: mtime,
                estimated_bytes: bytes,
                file_ids: fids,
            }
        })
        .collect();

    let top_level_artifacts: Vec<TopLevelArtifact> = pending
        .top_level_artifacts
        .into_iter()
        .filter_map(|a| {
            let fm = meta_cache.get(&a.path)?;
            Some(TopLevelArtifact {
                path: a.path,
                ext: a.ext,
                normalized_stem: a.normalized_stem,
                file_id: fm.id,
                link_count: fm.link_count,
                size: fm.logical_size,
                mtime: fm.mtime,
            })
        })
        .collect();

    let incremental_dirs: Vec<IncCrateDir> = pending
        .incremental_dirs
        .into_iter()
        .map(|inc| {
            let mut latest_mtime: Option<SystemTime> = None;
            let mut estimated_bytes = 0u64;
            let mut sessions: Vec<IncSession> = inc
                .sessions
                .into_iter()
                .map(|s| {
                    let (sb, sm, _) = summarize_files(&s.files, meta_cache);
                    estimated_bytes = estimated_bytes.saturating_add(sb);
                    if let Some(m) = sm {
                        latest_mtime = Some(latest_mtime.map_or(m, |prev| prev.max(m)));
                    }
                    IncSession {
                        path: s.path,
                        lock_path: s.lock_path,
                        latest_mtime: sm,
                        finalized: s.finalized,
                        estimated_bytes: sb,
                    }
                })
                .collect();
            sessions.sort_by(|a, b| a.latest_mtime.cmp(&b.latest_mtime));
            IncCrateDir {
                crate_name: inc.crate_name,
                path: inc.path,
                latest_mtime,
                estimated_bytes,
                sessions,
            }
        })
        .collect();

    let target_latest_ts = build_target_latest_ts(&v2_units);

    ProfileScan {
        profile_id: pending.profile_id,
        dir: pending.dir,
        layout: pending.layout,
        v2_units,
        legacy_items,
        top_level_artifacts,
        incremental_dirs,
        target_latest_ts,
    }
}

pub fn scan_profile(profile_id: String, dir: PathBuf, probe: &dyn FsProbe) -> ProfileScan {
    let mut collector = SnapshotCollector::default();
    let pending = collect_profile(profile_id, dir, &mut collector);
    collector.flush(probe);
    finalize_profile(pending, &collector.meta_cache)
}

pub fn measure_snapshot(target_dir: &Path, probe: &dyn FsProbe) -> SizeSnapshot {
    measure_snapshot_with_threads(target_dir, probe, None)
}

pub fn measure_snapshot_with_threads(
    target_dir: &Path,
    probe: &dyn FsProbe,
    max_threads: Option<usize>,
) -> SizeSnapshot {
    let mut collector = SnapshotCollector::default();
    collector.queue_remaining(target_dir);
    collector.flush_with_threads(probe, max_threads);
    collector.snapshot
}

pub fn scan_target(target_dir: &Path, probe: &dyn FsProbe) -> TargetScan {
    scan_target_with_threads(target_dir, probe, None)
}

pub fn scan_target_with_threads(
    target_dir: &Path,
    probe: &dyn FsProbe,
    max_threads: Option<usize>,
) -> TargetScan {
    let mut collector = SnapshotCollector::default();
    let pending_profiles: Vec<PendingProfile> = discover_profile_dirs(target_dir)
        .into_iter()
        .map(|(id, p)| collect_profile(id, p, &mut collector))
        .collect();

    collector.queue_remaining(target_dir);
    collector.flush_with_threads(probe, max_threads);

    let profiles: Vec<ProfileScan> = pending_profiles
        .into_iter()
        .map(|p| finalize_profile(p, &collector.meta_cache))
        .collect();

    let has_v1 = profiles
        .iter()
        .any(|p| matches!(p.layout, TargetLayout::V1 | TargetLayout::Mixed));
    let has_v2 = profiles
        .iter()
        .any(|p| matches!(p.layout, TargetLayout::V2 | TargetLayout::Mixed));
    let layout = match (has_v1, has_v2) {
        (true, true) => TargetLayout::Mixed,
        (true, false) => TargetLayout::V1,
        (false, true) => TargetLayout::V2,
        (false, false) => TargetLayout::Empty,
    };

    let snapshot = collector.snapshot;
    let meta_cache = collector.meta_cache;
    TargetScan {
        target_dir: target_dir.to_path_buf(),
        layout,
        profiles,
        snapshot,
        meta_cache,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::default_probe;

    #[test]
    fn discovers_depth1_depth2_profiles_and_ignores_non_profiles() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        std::fs::create_dir_all(t.join("debug").join("build")).unwrap();
        std::fs::create_dir_all(t.join("wasm32-unknown-unknown").join("release").join("deps"))
            .unwrap();
        std::fs::create_dir_all(t.join("cargo-timings").join("build")).unwrap();
        std::fs::create_dir_all(t.join("flycheck0").join("build")).unwrap();
        std::fs::create_dir_all(t.join(".targone")).unwrap();

        let ids: Vec<String> = discover_profile_dirs(t)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, vec!["debug", "wasm32-unknown-unknown/release"]);
    }

    #[test]
    fn detects_mixed_layout_unparsed_unit_and_target_name_normalization() {
        let tmp = tempfile::tempdir().unwrap();
        let dbg = tmp.path().join("debug");
        // v1
        std::fs::create_dir_all(dbg.join("deps")).unwrap();
        std::fs::write(dbg.join("deps").join("old.rlib"), b"old").unwrap();
        std::fs::create_dir_all(dbg.join(".fingerprint")).unwrap();
        std::fs::write(dbg.join(".fingerprint").join("old"), b"fp").unwrap();
        std::fs::create_dir_all(dbg.join("build").join("foo-0123456789abcdef")).unwrap();
        // v2 parsed with [lib] name = "anyeasier_lib" inside pkg "anyeasier"
        let u1 = dbg.join("build").join("anyeasier").join("1ef93143912c4022");
        std::fs::create_dir_all(u1.join("fingerprint")).unwrap();
        std::fs::create_dir_all(u1.join("out")).unwrap();
        std::fs::write(
            u1.join("fingerprint").join("lib-anyeasier_lib.json"),
            r#"{"rustc":42,"extra_future_field":true}"#,
        )
        .unwrap();
        std::fs::write(u1.join("fingerprint").join("invoked.timestamp"), b"ts").unwrap();
        // v2 unparsed
        let u2 = dbg.join("build").join("mystery").join("abcdef0123456789");
        std::fs::create_dir_all(u2.join("fingerprint")).unwrap();
        std::fs::create_dir_all(u2.join("out")).unwrap();
        std::fs::write(u2.join("fingerprint").join("lib-mystery.json"), b"{bad").unwrap();

        let probe = default_probe();
        let ps = scan_profile("debug".to_string(), dbg, probe.as_ref());
        assert_eq!(ps.layout, TargetLayout::Mixed);
        assert_eq!(ps.legacy_items.len(), 3);
        assert_eq!(ps.v2_units.len(), 2);
        assert!(ps.target_latest_ts.contains_key("anyeasier_lib"));
        assert!(ps.target_latest_ts.contains_key("anyeasier"));
        let unparsed = ps.v2_units.iter().find(|u| u.pkg_name == "mystery").unwrap();
        assert!(matches!(unparsed.state, UnitParseState::Unparsed));
    }

    #[test]
    fn normalize_artifact_stem_strips_lib_and_replaces_dashes() {
        assert_eq!(
            normalize_artifact_stem(Path::new("libanye-host.rlib")),
            Some(("rlib".to_string(), "anye_host".to_string()))
        );
        assert_eq!(
            normalize_artifact_stem(Path::new("anyeasier_lib.lib")),
            Some(("lib".to_string(), "anyeasier_lib".to_string()))
        );
        assert_eq!(
            normalize_artifact_stem(Path::new("lib.rlib")),
            Some(("rlib".to_string(), "lib".to_string()))
        );
        assert_eq!(normalize_artifact_stem(Path::new("notes.txt")), None);
    }

    #[test]
    fn snapshot_deduplicates_hardlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.bin");
        let b = tmp.path().join("b.bin");
        std::fs::write(&a, vec![7u8; 4096]).unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let probe = default_probe();
        let snap = measure_snapshot(tmp.path(), probe.as_ref());
        assert_eq!(snap.file_count, 2);
        assert_eq!(snap.unique_file_count, 1);
        assert_eq!(snap.apparent_bytes, 8192);
        assert_eq!(snap.unique_logical_bytes, 4096);
    }

    #[test]
    fn scans_incremental_sessions_finalized_flag_and_lock_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dbg = tmp.path().join("debug");
        let inc_crate = dbg.join("incremental").join("my_app-0123456789abc");
        let finalized_s = inc_crate.join("s-1000-2000-aaaa");
        let partial_s = inc_crate.join("s-1001-2001-bbbb");
        std::fs::create_dir_all(&finalized_s).unwrap();
        std::fs::create_dir_all(&partial_s).unwrap();
        for f in ["dep-graph.bin", "query-cache.bin", "work-products.bin"] {
            std::fs::write(finalized_s.join(f), b"data").unwrap();
        }
        std::fs::write(partial_s.join("dep-graph.bin"), b"").unwrap();
        let lock_file = inc_crate.join("s-1000-2000.lock");
        std::fs::write(&lock_file, b"").unwrap();

        let probe = default_probe();
        let scan = scan_target(tmp.path(), probe.as_ref());
        assert_eq!(scan.profiles.len(), 1);
        assert_eq!(scan.profiles[0].incremental_dirs.len(), 1);
        let inc = &scan.profiles[0].incremental_dirs[0];
        assert_eq!(inc.crate_name, "my_app");
        assert_eq!(inc.sessions.len(), 2);
        let fin = inc
            .sessions
            .iter()
            .find(|s| s.path == finalized_s)
            .unwrap();
        assert!(fin.finalized);
        assert_eq!(fin.lock_path.as_deref(), Some(lock_file.as_path()));
        let part = inc.sessions.iter().find(|s| s.path == partial_s).unwrap();
        assert!(!part.finalized);
        assert!(part.lock_path.is_none());
    }

    #[test]
    fn build_target_latest_ts_falls_back_to_out_mtime_not_unit_dir_latest_mtime() {
        let out_t1 = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100);
        let out_t2 = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(200);
        let newer_fp_mtime = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(999);

        let unit = V2Unit {
            profile_id: "debug".to_string(),
            pkg_name: "demo".to_string(),
            unit_id: "0123456789abcdef".to_string(),
            unit_dir: PathBuf::from("debug/build/demo/0123456789abcdef"),
            has_run_dir: false,
            target_names: vec!["demo".to_string()],
            latest_mtime: Some(newer_fp_mtime),
            state: UnitParseState::Parsed {
                rustc_hash: 7,
                invoked_mtime: None,
            },
            estimated_bytes: 0,
            out_file_ids: vec![
                ("a.rlib".to_string(), FileId { volume: 1, index: 1 }, Some(out_t1)),
                ("b.rlib".to_string(), FileId { volume: 1, index: 2 }, Some(out_t2)),
                ("c.rlib".to_string(), FileId { volume: 1, index: 3 }, None),
            ],
        };

        let map = build_target_latest_ts(&[unit]);
        assert_eq!(map.get("demo").copied(), Some(out_t2));
    }

    #[test]
    fn conflicting_rustc_hashes_yield_unparsed_unit() {
        let tmp = tempfile::tempdir().unwrap();
        let dbg = tmp.path().join("debug");
        let u = dbg.join("build").join("dual").join("0123456789abcdef");
        std::fs::create_dir_all(u.join("fingerprint")).unwrap();
        std::fs::create_dir_all(u.join("out")).unwrap();
        std::fs::write(u.join("fingerprint").join("lib-dual.json"), r#"{"rustc":11}"#).unwrap();
        std::fs::write(u.join("fingerprint").join("bin-dual.json"), r#"{"rustc":22}"#).unwrap();

        let probe = default_probe();
        let ps = scan_profile("debug".to_string(), dbg, probe.as_ref());
        assert_eq!(ps.v2_units.len(), 1);
        assert!(matches!(ps.v2_units[0].state, UnitParseState::Unparsed));
    }

    struct CountingProbe {
        inner: Box<dyn FsProbe>,
        counts: std::sync::Mutex<HashMap<PathBuf, usize>>,
    }

    impl FsProbe for CountingProbe {
        fn capabilities(&self, dir: &Path) -> crate::model::FsCapabilities {
            self.inner.capabilities(dir)
        }

        fn file_meta(&self, path: &Path) -> std::io::Result<FileMeta> {
            *self
                .counts
                .lock()
                .unwrap()
                .entry(path.to_path_buf())
                .or_insert(0) += 1;
            self.inner.file_meta(path)
        }
    }

    #[test]
    fn scan_target_probes_each_file_at_most_once() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        std::fs::write(t.join(".rustc_info.json"), b"{}").unwrap();
        std::fs::create_dir_all(t.join("cargo-timings")).unwrap();
        std::fs::write(t.join("cargo-timings").join("report.html"), b"<html>").unwrap();

        // Depth-1 mixed profile: debug
        let dbg = t.join("debug");
        std::fs::create_dir_all(dbg.join("deps")).unwrap();
        std::fs::write(dbg.join("deps").join("dep.rlib"), b"dep").unwrap();
        std::fs::create_dir_all(dbg.join("build").join("old-0123456789abcdef")).unwrap();
        std::fs::write(
            dbg.join("build").join("old-0123456789abcdef").join("out.bin"),
            b"legacy",
        )
        .unwrap();
        let u = dbg.join("build").join("app").join("1111111111111111");
        std::fs::create_dir_all(u.join("fingerprint")).unwrap();
        std::fs::create_dir_all(u.join("out")).unwrap();
        std::fs::write(u.join("fingerprint").join("lib-app.json"), r#"{"rustc":99}"#).unwrap();
        std::fs::write(u.join("out").join("libapp.rlib"), b"rlib").unwrap();
        let inc_s = dbg.join("incremental").join("app-abc").join("s-1-2-3");
        std::fs::create_dir_all(&inc_s).unwrap();
        std::fs::write(inc_s.join("dep-graph.bin"), b"dg").unwrap();
        std::fs::write(dbg.join("app.exe"), b"exe").unwrap();
        std::fs::write(dbg.join("notes.txt"), b"txt").unwrap();

        // Depth-2 profile: x86_64-pc-windows-msvc/release
        let rel = t.join("x86_64-pc-windows-msvc").join("release");
        std::fs::create_dir_all(rel.join("deps")).unwrap();
        std::fs::write(rel.join("deps").join("rel.rlib"), b"rel").unwrap();
        std::fs::write(rel.join("app.exe"), b"relexe").unwrap();

        let probe = CountingProbe {
            inner: default_probe(),
            counts: std::sync::Mutex::new(HashMap::new()),
        };
        let scan = scan_target(t, &probe);
        assert_eq!(scan.layout, TargetLayout::Mixed);
        assert_eq!(scan.profiles.len(), 2);

        let counts = probe.counts.lock().unwrap();
        assert!(!counts.is_empty());
        for (path, count) in counts.iter() {
            assert_eq!(
                *count, 1,
                "expected file_meta called exactly once for {}, got {}",
                path.display(),
                count
            );
        }

        let expected = measure_snapshot(t, default_probe().as_ref());
        assert_eq!(scan.snapshot, expected);
        // Confirm direct out/ file collection worked inside the single walk
        let dbg_scan = scan.profiles.iter().find(|p| p.profile_id == "debug").unwrap();
        assert_eq!(dbg_scan.v2_units.len(), 1);
        assert_eq!(dbg_scan.v2_units[0].out_file_ids.len(), 1);
        assert_eq!(dbg_scan.v2_units[0].out_file_ids[0].0, "libapp.rlib");
    }

    #[test]
    fn session_lock_path_validates_prefix_and_segments() {
        let dir = Path::new("/tmp/inc");
        assert_eq!(
            session_lock_path(dir, "s-100-abc-hash"),
            Some(dir.join("s-100-abc.lock"))
        );
        assert_eq!(
            session_lock_path(dir, "s-100-abc"),
            Some(dir.join("s-100-abc.lock"))
        );
        assert_eq!(session_lock_path(dir, "x-100-abc-hash"), None);
        assert_eq!(session_lock_path(dir, "s-100"), None);
        assert_eq!(session_lock_path(dir, "random"), None);
    }
}
