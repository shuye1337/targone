use super::{ensure_non_symlink_within_target, ApplyContext, Pass, ScanContext};
use crate::config::Config;
use crate::model::{
    summarize_categories, FileId, PassPlan, PassReport, PlannedAction, SkippedItem,
};
use crate::platform::{CompressOutcome, CompressionCapability};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use walkdir::WalkDir;

pub struct CompressPass {
    threads: usize,
}

impl CompressPass {
    pub fn new(threads: usize) -> Self {
        Self { threads }
    }
}

fn is_skipped_path(rel: &std::path::Path) -> bool {
    let s = rel.to_string_lossy().replace('\\', "/");
    if s.starts_with(".targone/") || s == ".targone" {
        return true;
    }
    if s.starts_with("fingerprint/")
        || s.starts_with(".fingerprint/")
        || s.contains("/fingerprint/")
        || s.contains("/.fingerprint/")
    {
        return true;
    }
    rel.extension()
        .map(|e| e.eq_ignore_ascii_case("lock"))
        .unwrap_or(false)
}

fn worker_count(configured: usize) -> usize {
    if configured > 0 {
        return configured;
    }
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    (cpus / 2).clamp(1, 4)
}

impl Pass for CompressPass {
    fn name(&self) -> &'static str {
        "compress"
    }

    fn plan(&self, ctx: &ScanContext<'_>, cfg: &Config) -> PassPlan {
        let mut plan = PassPlan {
            name: self.name().to_string(),
            ..Default::default()
        };
        if !cfg.compress.enabled {
            return plan;
        }
        if let CompressionCapability::Unsupported(reason) =
            ctx.compressor.capabilities(&ctx.scan.target_dir)
        {
            plan.warnings.push(format!("compress skipped: {reason}"));
            return plan;
        }

        let min_age = Duration::from_secs(cfg.compress.min_age_secs);
        let inc_cutoff = ctx.now.checked_sub(min_age);
        let mut seen_fids: HashSet<FileId> = HashSet::new();

        for profile in &ctx.scan.profiles {
            for entry in WalkDir::new(&profile.dir)
                .follow_links(false)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                let p = entry.path();
                let Ok(rel_target) = p.strip_prefix(&ctx.scan.target_dir) else {
                    continue;
                };
                if is_skipped_path(rel_target) {
                    continue;
                }
                let Ok(meta) = ctx.probe.file_meta(p) else {
                    continue;
                };
                if meta.wof_backed || meta.logical_size < cfg.compress.min_size_bytes {
                    continue;
                }
                if !seen_fids.insert(meta.id) {
                    continue;
                }
                let rel_slash = rel_target.to_string_lossy().replace('\\', "/");
                let in_incremental =
                    rel_slash.starts_with("incremental/") || rel_slash.contains("/incremental/");
                if in_incremental {
                    match (inc_cutoff, meta.mtime) {
                        (Some(cutoff), Some(mt)) if mt <= cutoff => {}
                        _ => continue,
                    }
                }
                plan.actions.push(PlannedAction::Compress {
                    profile_id: profile.profile_id.clone(),
                    path: p.to_path_buf(),
                    logical_bytes: meta.logical_size,
                    algo: cfg.compress.algorithm,
                });
            }
        }
        plan
    }

    fn apply(&self, plan: &PassPlan, ctx: &ApplyContext<'_>) -> PassReport {
        let start = Instant::now();
        let report_mutex = Mutex::new(PassReport {
            name: self.name().to_string(),
            categories: summarize_categories(&plan.actions),
            skipped: plan.skipped.clone(),
            warnings: plan.warnings.clone(),
            ..Default::default()
        });

        let eligible: Vec<&PlannedAction> = plan
            .actions
            .iter()
            .filter(|a| {
                if !ctx.locked_profiles.contains(a.profile_id()) {
                    report_mutex.lock().unwrap().skipped.push(SkippedItem {
                        path: a.primary_path().to_path_buf(),
                        reason: "profile locked by active Cargo build".to_string(),
                    });
                    false
                } else {
                    true
                }
            })
            .collect();

        let threads = worker_count(self.threads).min(eligible.len().max(1));
        let chunk_size = eligible.len().div_ceil(threads);
        std::thread::scope(|s| {
            for chunk in eligible.chunks(chunk_size.max(1)) {
                let rm = &report_mutex;
                s.spawn(move || {
                    let mut local_actions = 0usize;
                    let mut local_reclaimed = 0u64;
                    let mut local_skipped: Vec<SkippedItem> = Vec::new();
                    for action in chunk {
                        let PlannedAction::Compress { path, algo, .. } = action else {
                            continue;
                        };
                        let safe = match ensure_non_symlink_within_target(ctx.target_dir, path) {
                            Ok(p) => p,
                            Err(reason) => {
                                local_skipped.push(SkippedItem {
                                    path: path.clone(),
                                    reason,
                                });
                                continue;
                            }
                        };
                        match ctx.compressor.compress_file(&safe, *algo) {
                            CompressOutcome::Compressed { before, after } => {
                                local_actions += 1;
                                local_reclaimed =
                                    local_reclaimed.saturating_add(before.saturating_sub(after));
                            }
                            CompressOutcome::AlreadyCompressed => {}
                            CompressOutcome::Skipped { reason } => {
                                local_skipped.push(SkippedItem {
                                    path: path.clone(),
                                    reason,
                                });
                            }
                        }
                    }
                    let mut r = rm.lock().unwrap();
                    r.actions_count += local_actions;
                    r.reclaimed_bytes = r.reclaimed_bytes.saturating_add(local_reclaimed);
                    r.skipped.extend(local_skipped);
                });
            }
        });

        let mut report = report_mutex.into_inner().unwrap();
        report.elapsed_ms = start.elapsed().as_millis() as u64;
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CompressionAlgo;
    use crate::platform::{default_probe, Compressor};
    use crate::scanner::scan_target;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::SystemTime;

    struct MockCompressor {
        cap: CompressionCapability,
        calls: AtomicUsize,
        after_ratio_pct: u64,
    }

    impl MockCompressor {
        fn supported(after_ratio_pct: u64) -> Self {
            Self {
                cap: CompressionCapability::Supported,
                calls: AtomicUsize::new(0),
                after_ratio_pct,
            }
        }

        fn unsupported(reason: &str) -> Self {
            Self {
                cap: CompressionCapability::Unsupported(reason.to_string()),
                calls: AtomicUsize::new(0),
                after_ratio_pct: 100,
            }
        }
    }

    impl Compressor for MockCompressor {
        fn capabilities(&self, _dir: &Path) -> CompressionCapability {
            self.cap.clone()
        }

        fn compress_file(&self, path: &Path, _algo: CompressionAlgo) -> CompressOutcome {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let before = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let after = before * self.after_ratio_pct / 100;
            CompressOutcome::Compressed { before, after }
        }
    }

    #[test]
    fn compress_skips_when_unsupported_with_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let f = t.join("debug").join("deps").join("big.rlib");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, vec![1u8; 100_000]).unwrap();

        let probe = default_probe();
        let comp = MockCompressor::unsupported("not NTFS");
        let scan = scan_target(&t, probe.as_ref());
        let cfg = Config::default();
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: &comp,
            now: SystemTime::now(),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
        };
        let plan = CompressPass::new(2).plan(&ctx, &cfg);
        assert!(plan.actions.is_empty());
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("compress skipped") && w.contains("not NTFS")));
    }

    #[test]
    fn compress_skips_small_lock_fingerprint_hardlink_and_hot_incremental() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let now = SystemTime::now();

        let small = t.join("debug").join("deps").join("small.rlib");
        let lock = t.join("debug").join("deps").join("cargo.lock");
        let fp = t.join("debug").join(".fingerprint").join("pkg").join("data");
        let fp_plain = t.join("debug").join("fingerprint").join("pkg").join("data");
        let targone_dir = t.join(".targone").join("cache.bin");
        let hot_inc = t
            .join("debug")
            .join("incremental")
            .join("pkg-abc")
            .join("s-1")
            .join("hot.bin");
        let eligible = t.join("debug").join("deps").join("a_eligible.rlib");
        let hardlink = t.join("debug").join("deps").join("b_hardlink.rlib");

        for p in [
            &small,
            &lock,
            &fp,
            &fp_plain,
            &targone_dir,
            &hot_inc,
            &eligible,
        ] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }

        std::fs::write(&small, vec![1u8; 1024]).unwrap();
        std::fs::write(&lock, vec![1u8; 100_000]).unwrap();
        std::fs::write(&fp, vec![1u8; 100_000]).unwrap();
        std::fs::write(&fp_plain, vec![1u8; 100_000]).unwrap();
        std::fs::write(&targone_dir, vec![1u8; 100_000]).unwrap();
        std::fs::write(&hot_inc, vec![1u8; 100_000]).unwrap();
        std::fs::write(&eligible, vec![1u8; 100_000]).unwrap();
        std::fs::hard_link(&eligible, &hardlink).unwrap();

        let probe = default_probe();
        let comp = MockCompressor::supported(50);
        let scan = scan_target(&t, probe.as_ref());
        let cfg = Config::default();
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: &comp,
            now,
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
        };
        let plan = CompressPass::new(2).plan(&ctx, &cfg);
        assert_eq!(plan.actions.len(), 1);
        let selected = plan.actions[0].primary_path();
        assert!(selected == eligible || selected == hardlink);
    }

    #[test]
    fn compress_accumulates_reclaimed_bytes_and_skips_locked_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let a = t.join("debug").join("deps").join("liba.rlib");
        let b = t.join("release").join("deps").join("libb.rlib");
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::write(&a, vec![2u8; 100_000]).unwrap();
        std::fs::write(&b, vec![3u8; 200_000]).unwrap();

        let probe = default_probe();
        let comp = MockCompressor::supported(40);
        let scan = scan_target(&t, probe.as_ref());
        let cfg = Config::default();
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: &comp,
            now: SystemTime::now(),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
        };
        let pass = CompressPass::new(0);
        let plan = pass.plan(&ctx, &cfg);
        assert_eq!(plan.actions.len(), 2);

        // Lock only debug; release should be skipped as locked.
        let mut locked = HashSet::new();
        locked.insert("debug".to_string());
        let apply_ctx = ApplyContext {
            target_dir: &t,
            locked_profiles: &locked,
            probe: probe.as_ref(),
            compressor: &comp,
        };
        let report = pass.apply(&plan, &apply_ctx);
        assert_eq!(report.actions_count, 1);
        assert_eq!(report.reclaimed_bytes, 60_000);
        assert_eq!(comp.calls.load(Ordering::Relaxed), 1);
        assert!(report
            .skipped
            .iter()
            .any(|s| s.reason.contains("profile locked")));
    }
}
