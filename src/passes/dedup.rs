use super::{
    ensure_non_symlink_within_target, is_under_excluded, norm_path_key, ApplyContext, Pass,
    ScanContext,
};
use crate::config::Config;
use crate::model::{
    summarize_categories, FileId, PassPlan, PassReport, PlannedAction, SkippedItem,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use walkdir::WalkDir;

const HEAD_TAIL_BYTES: usize = 64 * 1024;
const EXCLUDED_EXTS: [&str; 13] = [
    "rlib", "rmeta", "exe", "dll", "pdb", "o", "bin", "d", "exp", "so", "dylib", "a", "lock",
];
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Extension seam for future cross-project shared CAS store.
pub trait ContentStore {
    fn lookup_or_insert(&mut self, hash: &[u8; 32], candidate: &Path) -> Option<PathBuf>;
}

#[derive(Debug, Clone)]
struct CanonicalEntry {
    profile_id: String,
    path: PathBuf,
    file_id: FileId,
    mtime_ns: Option<i128>,
}

#[derive(Default)]
pub struct IntraTargetStore {
    map: HashMap<[u8; 32], CanonicalEntry>,
}

impl IntraTargetStore {
    fn lookup_or_insert_entry(
        &mut self,
        hash: &[u8; 32],
        entry: CanonicalEntry,
    ) -> Option<CanonicalEntry> {
        if let Some(existing) = self.map.get(hash) {
            Some(existing.clone())
        } else {
            self.map.insert(*hash, entry);
            None
        }
    }
}

impl ContentStore for IntraTargetStore {
    fn lookup_or_insert(&mut self, hash: &[u8; 32], candidate: &Path) -> Option<PathBuf> {
        if let Some(existing) = self.map.get(hash) {
            Some(existing.path.clone())
        } else {
            self.map.insert(
                *hash,
                CanonicalEntry {
                    profile_id: String::new(),
                    path: candidate.to_path_buf(),
                    file_id: FileId {
                        volume: 0,
                        index: 0,
                    },
                    mtime_ns: None,
                },
            );
            None
        }
    }
}

pub struct DedupPass;

fn norm_ref(p: &Path) -> String {
    let key = norm_path_key(p);
    #[cfg(windows)]
    {
        let (prefix, rest) = if let Some(r) = key.strip_prefix(r"\\") {
            (r"\\", r)
        } else if key.len() >= 3
            && key.as_bytes()[0].is_ascii_alphabetic()
            && key.as_bytes()[1] == b':'
            && key.as_bytes()[2] == b'\\'
        {
            (&key[..3], &key[3..])
        } else if let Some(r) = key.strip_prefix('\\') {
            (r"\", r)
        } else {
            ("", key.as_str())
        };
        let mut parts: Vec<&str> = Vec::new();
        for seg in rest.split('\\') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                        continue;
                    }
                }
                if prefix.is_empty() {
                    parts.push("..");
                }
            } else {
                parts.push(seg);
            }
        }
        format!("{prefix}{}", parts.join("\\"))
    }
    #[cfg(not(windows))]
    {
        let key = key.replace('\\', "/");
        let is_abs = key.starts_with('/');
        let mut parts: Vec<&str> = Vec::new();
        for seg in key.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                        continue;
                    }
                }
                if !is_abs {
                    parts.push("..");
                }
            } else {
                parts.push(seg);
            }
        }
        if is_abs {
            format!("/{}", parts.join("/"))
        } else {
            parts.join("/")
        }
    }
}

fn hash_head_tail(path: &Path, size: u64) -> std::io::Result<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HEAD_TAIL_BYTES];
    let n = f.read(&mut buf)?;
    hasher.update(&buf[..n]);
    if size > (HEAD_TAIL_BYTES as u64) {
        let tail_start = size.saturating_sub(HEAD_TAIL_BYTES as u64);
        f.seek(SeekFrom::Start(tail_start))?;
        let m = f.read(&mut buf)?;
        hasher.update(&buf[..m]);
    }
    Ok(hasher.finalize().into())
}

fn hash_full(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn join_dep_continuations(content: &str) -> Vec<String> {
    let mut logical = Vec::new();
    let mut current = String::new();
    for raw in content.lines() {
        let trailing_bs = raw.bytes().rev().take_while(|&b| b == b'\\').count();
        if trailing_bs % 2 == 1 {
            current.push_str(&raw[..raw.len() - 1]);
            current.push(' ');
        } else {
            current.push_str(raw);
            if !current.trim().is_empty() {
                logical.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
    }
    if !current.trim().is_empty() {
        logical.push(current);
    }
    logical
}

fn split_dep_rhs(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let lead = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let mut in_quotes = false;
    let mut i = lead;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if b == b':' && !in_quotes {
            let is_win_drive = i == lead + 1
                && bytes[lead].is_ascii_alphabetic()
                && matches!(bytes.get(i + 1), Some(b'\\' | b'/'));
            if !is_win_drive {
                return Some(&line[i + 1..]);
            }
        }
        i += 1;
    }
    None
}

fn parse_dep_tokens(rhs: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut chars = rhs.chars().peekable();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '\\' if !in_quotes => {
                let mut bs_count = 1usize;
                while matches!(chars.peek(), Some('\\')) {
                    chars.next();
                    bs_count += 1;
                }
                if matches!(chars.peek(), Some(' ')) {
                    if bs_count % 2 == 1 {
                        for _ in 0..bs_count / 2 {
                            cur.push('\\');
                        }
                        cur.push(chars.next().unwrap());
                    } else {
                        for _ in 0..bs_count / 2 {
                            cur.push('\\');
                        }
                    }
                } else {
                    for _ in 0..bs_count {
                        cur.push('\\');
                    }
                }
            }
            c if !in_quotes && c.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if in_quotes {
        return Err("unclosed quote in dep-info".to_string());
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    Ok(tokens)
}

/// Scans every `.d` file in `target_dir`. Fail-closed: returns Err if any walk error or unreadable/malformed `.d` occurs.
fn collect_dep_info_refs(target_dir: &Path) -> Result<HashSet<String>, String> {
    let mut refs = HashSet::new();
    for entry in WalkDir::new(target_dir).follow_links(false) {
        let entry = entry.map_err(|e| {
            format!(
                "fail-closed dedup abort: failed to walk {}: {e}",
                target_dir.display()
            )
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        let is_d = entry
            .path()
            .extension()
            .map(|e| e.eq_ignore_ascii_case("d"))
            .unwrap_or(false);
        if !is_d {
            continue;
        }
        let content = std::fs::read_to_string(entry.path()).map_err(|e| {
            format!(
                "fail-closed dedup abort: unreadable dep-info {}: {e}",
                entry.path().display()
            )
        })?;
        for line in join_dep_continuations(&content) {
            if let Some(rhs) = split_dep_rhs(&line) {
                let tokens = parse_dep_tokens(rhs).map_err(|e| {
                    format!(
                        "fail-closed dedup abort: malformed dep-info {}: {e}",
                        entry.path().display()
                    )
                })?;
                for tok in tokens {
                    refs.insert(norm_ref(Path::new(&tok)));
                }
            }
        }
    }
    Ok(refs)
}

fn is_in_build_out_dir(rel_from_profile: &Path) -> bool {
    let parts: Vec<String> = rel_from_profile
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    // v2: build/<pkg>/<uid>/out/...
    if parts.len() >= 5 && parts[0] == "build" && parts[3] == "out" {
        return true;
    }
    // v1: build/<pkg-hash>/out/...
    if parts.len() >= 4 && parts[0] == "build" && parts[2] == "out" {
        return true;
    }
    false
}

fn atomic_replace_hardlink(canonical: &Path, duplicate: &Path) -> std::io::Result<()> {
    let parent = duplicate
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent dir"))?;
    let pid = std::process::id();
    let mut tmp_link = None;
    let mut last_err = None;
    for _ in 0..64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".targone-hl-{pid}-{seq}"));
        match std::fs::hard_link(canonical, &candidate) {
            Ok(()) => {
                tmp_link = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    let tmp_link = tmp_link.ok_or_else(|| {
        last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "failed to allocate unique temp hardlink name",
            )
        })
    })?;
    if let Err(e) = std::fs::rename(&tmp_link, duplicate) {
        let _ = std::fs::remove_file(&tmp_link);
        return Err(e);
    }
    Ok(())
}

struct Candidate {
    profile_id: String,
    path: PathBuf,
    size: u64,
    file_id: FileId,
    mtime_ns: Option<i128>,
}

impl Pass for DedupPass {
    fn name(&self) -> &'static str {
        "dedup"
    }

    fn plan(&self, ctx: &ScanContext<'_>, cfg: &Config) -> PassPlan {
        let mut plan = PassPlan {
            name: self.name().to_string(),
            ..Default::default()
        };
        if !(cfg.dedup.enabled || ctx.with_dedup) {
            return plan;
        }
        let caps = ctx.probe.capabilities(&ctx.scan.target_dir);
        if !caps.supports_hardlinks {
            plan.warnings.push(format!(
                "dedup skipped: filesystem '{}' does not support hardlinks",
                caps.fs_name
            ));
            return plan;
        }
        let dep_refs = match collect_dep_info_refs(&ctx.scan.target_dir) {
            Ok(r) => r,
            Err(reason) => {
                plan.skipped.push(SkippedItem {
                    path: ctx.scan.target_dir.clone(),
                    reason,
                });
                return plan;
            }
        };
        plan.warnings.push(
            "dedup enabled: hardlinked build/*/out files share a mutable inode (in-place fs::copy overwrite caveat)".to_string(),
        );

        let mut seen_fids: HashSet<FileId> = HashSet::new();
        let mut blocked_fids: HashSet<FileId> = HashSet::new();
        let mut by_size: HashMap<u64, Vec<Candidate>> = HashMap::new();

        let mut candidates: Vec<(&str, &PathBuf, &crate::model::FileMeta)> = Vec::new();
        for (p, meta) in &ctx.scan.meta_cache {
            if meta.logical_size < cfg.dedup.min_size_bytes {
                continue;
            }
            if is_under_excluded(p, &ctx.excluded_paths) {
                continue;
            }
            if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                if EXCLUDED_EXTS.contains(&ext.to_ascii_lowercase().as_str()) {
                    continue;
                }
            }
            let Some((profile, rel)) = ctx
                .scan
                .profiles
                .iter()
                .find_map(|pr| p.strip_prefix(&pr.dir).ok().map(|rel| (pr, rel)))
            else {
                continue;
            };
            if !is_in_build_out_dir(rel) {
                continue;
            }
            candidates.push((profile.profile_id.as_str(), p, meta));
        }
        candidates.sort_by(|a, b| a.1.cmp(b.1));

        for (profile_id, p, meta) in candidates {
            if dep_refs.contains(&norm_ref(p)) {
                blocked_fids.insert(meta.id);
                plan.skipped.push(SkippedItem {
                    path: p.clone(),
                    reason: "referenced by .d dep-info".to_string(),
                });
                continue;
            }
            if !seen_fids.insert(meta.id) {
                continue;
            }
            by_size.entry(meta.logical_size).or_default().push(Candidate {
                profile_id: profile_id.to_string(),
                path: p.clone(),
                size: meta.logical_size,
                file_id: meta.id,
                mtime_ns: meta.mtime_ns,
            });
        }

        if !blocked_fids.is_empty() {
            for group in by_size.values_mut() {
                group.retain(|cand| {
                    if blocked_fids.contains(&cand.file_id) {
                        plan.skipped.push(SkippedItem {
                            path: cand.path.clone(),
                            reason: "hardlink sibling of .d dep-info referenced file".to_string(),
                        });
                        false
                    } else {
                        true
                    }
                });
            }
        }

        let mut by_partial: HashMap<(u64, [u8; 32]), Vec<Candidate>> = HashMap::new();
        for (sz, group) in by_size {
            if group.len() < 2 {
                continue;
            }
            for cand in group {
                if let Ok(ph) = hash_head_tail(&cand.path, sz) {
                    by_partial.entry((sz, ph)).or_default().push(cand);
                }
            }
        }

        let mut store = IntraTargetStore::default();
        let mut mtime_store: HashMap<([u8; 32], i128), CanonicalEntry> = HashMap::new();
        for (_, mut group) in by_partial {
            if group.len() < 2 {
                continue;
            }
            group.sort_by(|a, b| a.path.cmp(&b.path));
            for cand in group {
                let Ok(fh) = hash_full(&cand.path) else {
                    continue;
                };
                if cfg.dedup.strict_mtime {
                    let Some(mtime_ns) = cand.mtime_ns else {
                        plan.skipped.push(SkippedItem {
                            path: cand.path,
                            reason: "missing mtime under strict_mtime".to_string(),
                        });
                        continue;
                    };
                    let key = (fh, mtime_ns);
                    let entry = CanonicalEntry {
                        profile_id: cand.profile_id.clone(),
                        path: cand.path.clone(),
                        file_id: cand.file_id,
                        mtime_ns: Some(mtime_ns),
                    };
                    if let Some(canon) = mtime_store.get(&key) {
                        if canon.file_id != cand.file_id {
                            plan.actions.push(PlannedAction::Hardlink {
                                profile_id: cand.profile_id,
                                canonical_profile_id: canon.profile_id.clone(),
                                canonical: canon.path.clone(),
                                duplicate: cand.path,
                                saved_bytes: cand.size,
                            });
                        }
                    } else {
                        if let Some(other) = store.lookup_or_insert_entry(&fh, entry.clone()) {
                            if other.mtime_ns != Some(mtime_ns) {
                                plan.skipped.push(SkippedItem {
                                    path: cand.path,
                                    reason: "mtime mismatch under strict_mtime".to_string(),
                                });
                            }
                        }
                        mtime_store.insert(key, entry);
                    }
                } else {
                    let entry = CanonicalEntry {
                        profile_id: cand.profile_id.clone(),
                        path: cand.path.clone(),
                        file_id: cand.file_id,
                        mtime_ns: cand.mtime_ns,
                    };
                    if let Some(canon) = store.lookup_or_insert_entry(&fh, entry) {
                        if canon.file_id != cand.file_id {
                            plan.actions.push(PlannedAction::Hardlink {
                                profile_id: cand.profile_id,
                                canonical_profile_id: canon.profile_id,
                                canonical: canon.path,
                                duplicate: cand.path,
                                saved_bytes: cand.size,
                            });
                        }
                    }
                }
            }
        }
        plan
    }

    fn apply(&self, plan: &PassPlan, ctx: &ApplyContext<'_>) -> PassReport {
        let start = Instant::now();
        let mut report = PassReport {
            name: self.name().to_string(),
            categories: summarize_categories(&plan.actions),
            skipped: plan.skipped.clone(),
            warnings: plan.warnings.clone(),
            ..Default::default()
        };
        for action in &plan.actions {
            let PlannedAction::Hardlink {
                profile_id,
                canonical_profile_id,
                canonical,
                duplicate,
                saved_bytes,
            } = action
            else {
                continue;
            };
            if !ctx.locked_profiles.contains(profile_id)
                || !ctx.locked_profiles.contains(canonical_profile_id)
            {
                report.skipped.push(SkippedItem {
                    path: duplicate.clone(),
                    reason: "profile locked by active Cargo build".to_string(),
                });
                continue;
            }
            let sc = match ensure_non_symlink_within_target(ctx.target_dir, canonical) {
                Ok(p) => p,
                Err(reason) => {
                    report.skipped.push(SkippedItem {
                        path: duplicate.clone(),
                        reason,
                    });
                    continue;
                }
            };
            let sd = match ensure_non_symlink_within_target(ctx.target_dir, duplicate) {
                Ok(p) => p,
                Err(reason) => {
                    report.skipped.push(SkippedItem {
                        path: duplicate.clone(),
                        reason,
                    });
                    continue;
                }
            };
            match atomic_replace_hardlink(&sc, &sd) {
                Ok(()) => {
                    report.actions_count += 1;
                    report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(*saved_bytes);
                }
                Err(e) => report.skipped.push(SkippedItem {
                    path: duplicate.clone(),
                    reason: e.to_string(),
                }),
            }
        }
        report.elapsed_ms = start.elapsed().as_millis() as u64;
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{default_compressor, default_probe};
    use crate::scanner::scan_target;
    use std::time::{Duration, SystemTime};

    fn write_with_mtime(path: &Path, bytes: &[u8], mtime: SystemTime) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let f = File::create(path).unwrap();
        std::io::Write::write_all(&mut &f, bytes).unwrap();
        f.set_modified(mtime).unwrap();
    }

    #[test]
    fn dedup_is_off_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let a = t
            .join("debug")
            .join("build")
            .join("pkg")
            .join("1111111111111111")
            .join("out")
            .join("blob.lib");
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::write(&a, vec![1u8; 300_000]).unwrap();
        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let cfg = Config::default();
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now(),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
            excluded_paths: HashSet::new(),
        };
        let plan = DedupPass.plan(&ctx, &cfg);
        assert!(plan.actions.is_empty());
    }

    #[test]
    fn dedup_skips_dep_info_referenced_files() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let a = t
            .join("debug")
            .join("build")
            .join("pkg")
            .join("1111111111111111")
            .join("out")
            .join("gen.lib");
        let b = t
            .join("debug")
            .join("build")
            .join("pkg")
            .join("2222222222222222")
            .join("out")
            .join("gen.lib");
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::write(&a, vec![9u8; 300_000]).unwrap();
        std::fs::write(&b, vec![9u8; 300_000]).unwrap();
        let d_file = t
            .join("debug")
            .join("build")
            .join("pkg")
            .join("1111111111111111")
            .join("out")
            .join("pkg.d");
        std::fs::write(&d_file, format!("out: {}\n", a.display())).unwrap();

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.dedup.enabled = true;
        cfg.dedup.strict_mtime = false;
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now(),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: true,
            excluded_paths: HashSet::new(),
        };
        let plan = DedupPass.plan(&ctx, &cfg);
        assert!(plan.actions.is_empty());
        assert!(plan.skipped.iter().any(|s| s.reason.contains(".d")));
    }

    #[test]
    fn dedup_links_identical_unreferenced_blobs_when_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let a = t
            .join("debug")
            .join("build")
            .join("pkg")
            .join("1111111111111111")
            .join("out")
            .join("vendor.lib");
        let b = t
            .join("release")
            .join("build")
            .join("pkg")
            .join("2222222222222222")
            .join("out")
            .join("vendor.lib");
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::write(&a, vec![3u8; 300_000]).unwrap();
        std::fs::write(&b, vec![3u8; 300_000]).unwrap();

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.dedup.enabled = true;
        cfg.dedup.strict_mtime = false;
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now(),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: true,
            excluded_paths: HashSet::new(),
        };
        let plan = DedupPass.plan(&ctx, &cfg);
        assert_eq!(plan.actions.len(), 1);
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("shared") || w.contains("share a mutable inode")));
        let mut locked = HashSet::new();
        locked.insert("debug".to_string());
        locked.insert("release".to_string());
        let apply_ctx = ApplyContext {
            target_dir: &t,
            locked_profiles: &locked,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
        };
        let rep = DedupPass.apply(&plan, &apply_ctx);
        assert_eq!(rep.actions_count, 1);
        assert_eq!(
            probe.file_meta(&a).unwrap().id,
            probe.file_meta(&b).unwrap().id
        );
    }

    #[test]
    fn dedup_strict_mtime_pairs_matching_mtime_despite_earlier_different_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let base = t.join("debug").join("build").join("pkg");
        let a = base.join("1111111111111111").join("out").join("blob.lib");
        let b = base.join("2222222222222222").join("out").join("blob.lib");
        let c = base.join("3333333333333333").join("out").join("blob.lib");
        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t2 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_001_000);
        let payload = vec![7u8; 300_000];
        write_with_mtime(&a, &payload, t1);
        write_with_mtime(&b, &payload, t2);
        write_with_mtime(&c, &payload, t2);

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.dedup.enabled = true;
        cfg.dedup.strict_mtime = true;
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now(),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: true,
            excluded_paths: HashSet::new(),
        };
        let plan = DedupPass.plan(&ctx, &cfg);
        assert_eq!(plan.actions.len(), 1);
        match &plan.actions[0] {
            PlannedAction::Hardlink {
                canonical,
                duplicate,
                ..
            } => {
                assert_eq!(canonical, &b);
                assert_eq!(duplicate, &c);
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert!(plan
            .skipped
            .iter()
            .any(|s| s.reason.contains("mtime mismatch under strict_mtime")));
    }

    #[test]
    fn dedup_apply_skips_when_canonical_profile_not_locked() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let a = t
            .join("debug")
            .join("build")
            .join("pkg")
            .join("1111111111111111")
            .join("out")
            .join("vendor.lib");
        let b = t
            .join("release")
            .join("build")
            .join("pkg")
            .join("2222222222222222")
            .join("out")
            .join("vendor.lib");
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::write(&a, vec![3u8; 300_000]).unwrap();
        std::fs::write(&b, vec![3u8; 300_000]).unwrap();

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.dedup.enabled = true;
        cfg.dedup.strict_mtime = false;
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now(),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: true,
            excluded_paths: HashSet::new(),
        };
        let plan = DedupPass.plan(&ctx, &cfg);
        assert_eq!(plan.actions.len(), 1);
        let dup_profile = plan.actions[0].profile_id().to_string();
        let mut locked = HashSet::new();
        locked.insert(dup_profile);
        let apply_ctx = ApplyContext {
            target_dir: &t,
            locked_profiles: &locked,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
        };
        let rep = DedupPass.apply(&plan, &apply_ctx);
        assert_eq!(rep.actions_count, 0);
        assert_ne!(
            probe.file_meta(&a).unwrap().id,
            probe.file_meta(&b).unwrap().id
        );
        assert!(rep
            .skipped
            .iter()
            .any(|s| s.reason.contains("profile locked by active Cargo build")));
    }

    #[test]
    fn dedup_strict_mtime_skips_missing_mtime() {
        struct NoMtimeProbe(Box<dyn crate::platform::FsProbe>);
        impl crate::platform::FsProbe for NoMtimeProbe {
            fn capabilities(&self, dir: &Path) -> crate::model::FsCapabilities {
                self.0.capabilities(dir)
            }
            fn file_meta(&self, path: &Path) -> std::io::Result<crate::model::FileMeta> {
                let mut m = self.0.file_meta(path)?;
                m.mtime = None;
                m.mtime_ns = None;
                Ok(m)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let base = t.join("debug").join("build").join("pkg");
        let a = base.join("1111111111111111").join("out").join("blob.lib");
        let b = base.join("2222222222222222").join("out").join("blob.lib");
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::write(&a, vec![8u8; 300_000]).unwrap();
        std::fs::write(&b, vec![8u8; 300_000]).unwrap();

        let probe = NoMtimeProbe(default_probe());
        let comp = default_compressor();
        let scan = scan_target(&t, &probe);
        let mut cfg = Config::default();
        cfg.dedup.enabled = true;
        cfg.dedup.strict_mtime = true;
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: &probe,
            compressor: comp.as_ref(),
            now: SystemTime::now(),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: true,
            excluded_paths: HashSet::new(),
        };
        let plan = DedupPass.plan(&ctx, &cfg);
        assert!(plan.actions.is_empty());
        assert_eq!(
            plan.skipped
                .iter()
                .filter(|s| s.reason.contains("missing mtime under strict_mtime"))
                .count(),
            2
        );
    }

    #[test]
    fn dedup_dep_info_parser_handles_quotes_escapes_continuations_and_errors() {
        // Trailing escaped space must NOT be treated as a line continuation.
        let joined = join_dep_continuations("a: foo\\ \nb: bar");
        assert_eq!(joined, vec!["a: foo\\ ", "b: bar"]);

        // Quoted Windows LHS with drive colon splits on the colon outside quotes.
        let rhs = split_dep_rhs(r#"  "C:\my dir\out.d":C:\my dir\dep.lib"#).unwrap();
        assert_eq!(rhs, r"C:\my dir\dep.lib");

        // `\\ ` before token separator emits literal backslash without swallowing separator.
        let toks = parse_dep_tokens(r"dir\\ next.lib").unwrap();
        assert_eq!(toks, vec![r"dir\", "next.lib"]);

        // Unclosed quote fails closed with Err.
        assert!(parse_dep_tokens(r#""C:\unclosed path"#).is_err());

        // Lexical normalization collapses `.`, `..`, duplicate separators, and `\\?\UNC\`.
        #[cfg(windows)]
        {
            assert_eq!(
                norm_ref(Path::new(r"\\?\UNC\Server\Share\a\.\b\..\c.lib")),
                r"\\server\share\a\c.lib"
            );
            assert_eq!(
                norm_ref(Path::new(r"\\?\C:/foo//bar/./baz/../gen.lib")),
                r"c:\foo\bar\gen.lib"
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                norm_ref(Path::new("/foo//bar/./baz/../gen.lib")),
                "/foo/bar/gen.lib"
            );
        }
    }

    #[test]
    fn dedup_blocks_hardlink_sibling_of_dep_info_referenced_file() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let base = t.join("debug").join("build").join("pkg");
        // Put the unreferenced sibling in `1111...` so it is visited before `2222...`.
        let sibling = base.join("1111111111111111").join("out").join("gen.lib");
        let referenced = base.join("2222222222222222").join("out").join("gen.lib");
        let third = base.join("3333333333333333").join("out").join("gen.lib");
        std::fs::create_dir_all(sibling.parent().unwrap()).unwrap();
        std::fs::create_dir_all(referenced.parent().unwrap()).unwrap();
        std::fs::create_dir_all(third.parent().unwrap()).unwrap();
        std::fs::write(&sibling, vec![4u8; 300_000]).unwrap();
        std::fs::hard_link(&sibling, &referenced).unwrap();
        std::fs::write(&third, vec![4u8; 300_000]).unwrap();

        let d_file = base.join("2222222222222222").join("out").join("pkg.d");
        std::fs::write(&d_file, format!("out: {}\n", referenced.display())).unwrap();

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.dedup.enabled = true;
        cfg.dedup.strict_mtime = false;
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now(),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: true,
            excluded_paths: HashSet::new(),
        };
        let plan = DedupPass.plan(&ctx, &cfg);
        assert!(plan.actions.is_empty());
        assert!(plan
            .skipped
            .iter()
            .any(|s| s.reason.contains("hardlink sibling of .d dep-info referenced file")));
    }

    #[test]
    fn dedup_excludes_rlib_and_files_outside_build_out() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let payload = vec![5u8; 300_000];
        let paths = [
            t.join("debug")
                .join("build")
                .join("pkg")
                .join("1111111111111111")
                .join("out")
                .join("libfoo.rlib"),
            t.join("debug")
                .join("build")
                .join("pkg")
                .join("2222222222222222")
                .join("out")
                .join("libfoo.rlib"),
            t.join("debug").join("deps").join("dep_a.lib"),
            t.join("debug").join("deps").join("dep_b.lib"),
            t.join("debug")
                .join("build")
                .join("pkg")
                .join("1111111111111111")
                .join("not_out_a.lib"),
            t.join("debug")
                .join("build")
                .join("pkg")
                .join("2222222222222222")
                .join("not_out_b.lib"),
        ];
        for p in &paths {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, &payload).unwrap();
        }

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.dedup.enabled = true;
        cfg.dedup.strict_mtime = false;
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now(),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: true,
            excluded_paths: HashSet::new(),
        };
        let plan = DedupPass.plan(&ctx, &cfg);
        assert!(plan.actions.is_empty());
    }
}
