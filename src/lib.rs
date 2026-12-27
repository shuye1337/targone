pub mod cli;
pub mod config;
pub mod ledger;
pub mod lock;
pub mod model;
pub mod passes;
pub mod platform;
pub mod scanner;
pub mod wrapper;

use crate::config::Config;
use crate::lock::{ProfileLockGuard, WorkerLockGuard};
use crate::model::{
    summarize_categories, AggregateReport, Mode, PassPlan, PassReport, SkippedItem,
};
use crate::passes::compress::CompressPass;
use crate::passes::dedup::DedupPass;
use crate::passes::gc::{probe_installed_rustc_ids, GcPass};
use crate::passes::incremental::IncrementalPass;
use crate::passes::{ApplyContext, Pass, ScanContext};
use crate::platform::{default_compressor, default_probe};
use crate::scanner::scan_target;
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub dry_run: bool,
    pub force_legacy: bool,
    pub drop_old_rustc: bool,
    pub with_dedup: bool,
    pub max_size_check_gb: Option<f64>,
}

const LOCKED_BY_CARGO_REASON: &str = "profile locked by active Cargo build";

type PrelockedProfiles = (Vec<ProfileLockGuard>, HashSet<String>);

fn passes_for(mode: Mode, cfg: &Config) -> Vec<Box<dyn Pass>> {
    match mode {
        Mode::Clean => vec![Box::new(GcPass), Box::new(IncrementalPass)],
        Mode::Slim => vec![
            Box::new(GcPass),
            Box::new(IncrementalPass),
            Box::new(CompressPass::new(cfg.compress.threads)),
            Box::new(DedupPass),
        ],
    }
}

fn validate_max_size_gb(max_size_check_gb: Option<f64>) -> Result<Option<u64>, String> {
    let Some(gb) = max_size_check_gb else {
        return Ok(None);
    };
    if !gb.is_finite() || gb < 0.0 {
        return Err(format!(
            "invalid max-size-check value: {gb} (must be finite and >= 0)"
        ));
    }
    let bytes_f = gb * (1024.0 * 1024.0 * 1024.0);
    let threshold = if bytes_f >= u64::MAX as f64 {
        u64::MAX
    } else {
        bytes_f as u64
    };
    Ok(Some(threshold))
}

fn skipped_profile_report(
    target_dir: &Path,
    mode: Mode,
    layout: model::TargetLayout,
    caps: model::FsCapabilities,
    before: model::SizeSnapshot,
    elapsed_ms: u64,
    warning: String,
) -> AggregateReport {
    AggregateReport {
        schema_version: 1,
        target_dir: target_dir.to_path_buf(),
        mode,
        dry_run: false,
        layout,
        capabilities: caps,
        before,
        after: before,
        reclaimed_bytes: 0,
        elapsed_ms,
        passes: vec![PassReport {
            name: "threshold".to_string(),
            warnings: vec![warning],
            ..Default::default()
        }],
    }
}

pub fn plan_pipeline(
    target_dir: &Path,
    mode: Mode,
    cfg: &Config,
    opts: &RunOptions,
) -> (scanner::TargetScan, model::FsCapabilities, Vec<PassPlan>) {
    let probe = default_probe();
    let compressor = default_compressor();
    let caps = probe.capabilities(target_dir);
    let scan = scan_target(target_dir, probe.as_ref());
    let ledger = ledger::load_entries(target_dir);
    let installed_rustc_ids = if ledger.is_some() {
        probe_installed_rustc_ids()
    } else {
        None
    };

    let ctx = ScanContext {
        scan: &scan,
        ledger: ledger.as_deref(),
        probe: probe.as_ref(),
        compressor: compressor.as_ref(),
        now: SystemTime::now(),
        installed_rustc_ids,
        force_legacy: opts.force_legacy,
        drop_old_rustc: opts.drop_old_rustc,
        with_dedup: opts.with_dedup,
    };
    let plans = passes_for(mode, cfg)
        .into_iter()
        .map(|p| p.plan(&ctx, cfg))
        .collect();
    (scan, caps, plans)
}

pub fn run_pipeline(
    target_dir: &Path,
    mode: Mode,
    cfg: &Config,
    opts: &RunOptions,
) -> AggregateReport {
    run_pipeline_locked(target_dir, mode, cfg, opts, None, None).0
}

fn run_pipeline_locked(
    target_dir: &Path,
    mode: Mode,
    cfg: &Config,
    opts: &RunOptions,
    prelocked: Option<PrelockedProfiles>,
    worker_guard: Option<&WorkerLockGuard>,
) -> (AggregateReport, bool) {
    let start = Instant::now();
    let probe = default_probe();
    let compressor = default_compressor();
    let (scan, caps, plans) = plan_pipeline(target_dir, mode, cfg, opts);
    let before = scan.snapshot;

    if opts.dry_run {
        let passes = plans
            .into_iter()
            .map(|p| PassReport {
                name: p.name,
                categories: summarize_categories(&p.actions),
                actions_count: p.actions.len(),
                reclaimed_bytes: 0,
                skipped: p.skipped,
                warnings: p.warnings,
                elapsed_ms: 0,
            })
            .collect();
        return (
            AggregateReport {
                schema_version: 1,
                target_dir: target_dir.to_path_buf(),
                mode,
                dry_run: true,
                layout: scan.layout,
                capabilities: caps,
                before,
                after: before,
                reclaimed_bytes: 0,
                elapsed_ms: start.elapsed().as_millis() as u64,
                passes,
            },
            false,
        );
    }

    match validate_max_size_gb(opts.max_size_check_gb) {
        Err(msg) => {
            return (
                skipped_profile_report(
                    target_dir,
                    mode,
                    scan.layout,
                    caps,
                    before,
                    start.elapsed().as_millis() as u64,
                    msg,
                ),
                false,
            );
        }
        Ok(Some(threshold)) if before.unique_logical_bytes < threshold => {
            return (
                skipped_profile_report(
                    target_dir,
                    mode,
                    scan.layout,
                    caps,
                    before,
                    start.elapsed().as_millis() as u64,
                    format!(
                        "skipped: unique size {} B below threshold {} B",
                        before.unique_logical_bytes, threshold
                    ),
                ),
                false,
            );
        }
        Ok(_) => {}
    }

    let mut guards: Vec<ProfileLockGuard>;
    let mut locked_profiles: HashSet<String>;
    let mut lock_skips: Vec<(String, SkippedItem)> = Vec::new();
    match prelocked {
        Some((g, lp)) => {
            guards = g;
            locked_profiles = lp;
            for p in &scan.profiles {
                if !locked_profiles.contains(&p.profile_id) {
                    lock_skips.push((
                        p.profile_id.clone(),
                        SkippedItem {
                            path: p.dir.clone(),
                            reason: LOCKED_BY_CARGO_REASON.to_string(),
                        },
                    ));
                }
            }
        }
        None => {
            guards = Vec::new();
            locked_profiles = HashSet::new();
            for p in &scan.profiles {
                match ProfileLockGuard::try_acquire(&p.dir) {
                    Ok(Some(g)) => {
                        locked_profiles.insert(p.profile_id.clone());
                        guards.push(g);
                    }
                    Ok(None) => lock_skips.push((
                        p.profile_id.clone(),
                        SkippedItem {
                            path: p.dir.clone(),
                            reason: LOCKED_BY_CARGO_REASON.to_string(),
                        },
                    )),
                    Err(e) => lock_skips.push((
                        p.profile_id.clone(),
                        SkippedItem {
                            path: p.dir.clone(),
                            reason: format!("lock error: {e}"),
                        },
                    )),
                }
            }
        }
    }

    let had_lock_skip = !lock_skips.is_empty();
    let apply_ctx = ApplyContext {
        target_dir,
        locked_profiles: &locked_profiles,
        probe: probe.as_ref(),
        compressor: compressor.as_ref(),
    };
    let pass_impls = passes_for(mode, cfg);
    let mut pass_reports = Vec::new();
    for (pass, plan) in pass_impls.into_iter().zip(plans.iter()) {
        let mut rep = pass.apply(plan, &apply_ctx);
        let recorded_lock_profiles: HashSet<&str> = plan
            .actions
            .iter()
            .map(|a| a.profile_id())
            .filter(|pid| !locked_profiles.contains(*pid))
            .collect();
        for (pid, skip) in &lock_skips {
            let already_recorded = skip.reason == LOCKED_BY_CARGO_REASON
                && recorded_lock_profiles.contains(pid.as_str());
            if !already_recorded {
                rep.skipped.push(skip.clone());
            }
        }
        pass_reports.push(rep);
    }

    drop(guards);
    let _ = ledger::compact_if_needed_with_worker_guard(target_dir, worker_guard);
    let after = scanner::measure_snapshot(target_dir, probe.as_ref());
    let reclaimed_bytes = before.allocated_bytes.saturating_sub(after.allocated_bytes);

    (
        AggregateReport {
            schema_version: 1,
            target_dir: target_dir.to_path_buf(),
            mode,
            dry_run: false,
            layout: scan.layout,
            capabilities: caps,
            before,
            after,
            reclaimed_bytes,
            elapsed_ms: start.elapsed().as_millis() as u64,
            passes: pass_reports,
        },
        had_lock_skip,
    )
}

/// Detached background worker invoked by `targone-wrap --auto-worker`.
/// Holds acquired Cargo profile locks straight into `run_pipeline_locked` (no release gap).
/// Only writes `last-auto-run` after acquiring Cargo locks and finishing evaluation/execution.
pub fn run_auto_worker(target_dir: &Path, mode: Mode, cfg: &Config) -> i32 {
    let Ok(Some(worker_guard)) = WorkerLockGuard::try_acquire(target_dir) else {
        return 0;
    };
    let now = ledger::now_unix_secs();
    if let Some(last) = ledger::read_last_auto_run(target_dir) {
        if now.saturating_sub(last) < cfg.auto.min_interval_secs as i64 {
            return 0;
        }
    }

    let profiles = scanner::discover_profile_dirs(target_dir);
    let deadline = Instant::now() + Duration::from_secs(cfg.auto.lock_wait_secs);
    let prelocked = loop {
        let mut guards = Vec::with_capacity(profiles.len());
        let mut locked_profiles = HashSet::with_capacity(profiles.len());
        let mut all_locked = true;
        for (pid, pdir) in &profiles {
            match ProfileLockGuard::try_acquire(pdir) {
                Ok(Some(g)) => {
                    locked_profiles.insert(pid.clone());
                    guards.push(g);
                }
                Ok(None) => {
                    all_locked = false;
                    break;
                }
                Err(_) => return 0,
            }
        }
        if all_locked {
            break (guards, locked_profiles);
        }
        drop(guards);
        if Instant::now() >= deadline {
            return 0;
        }
        std::thread::sleep(Duration::from_millis(250));
    };

    let opts = RunOptions {
        dry_run: false,
        force_legacy: false,
        drop_old_rustc: false,
        with_dedup: cfg.dedup.enabled,
        max_size_check_gb: Some(cfg.auto.max_size_gb),
    };
    let (_report, had_lock_skip) = run_pipeline_locked(
        target_dir,
        mode,
        cfg,
        &opts,
        Some(prelocked),
        Some(&worker_guard),
    );
    if !had_lock_skip {
        let _ = ledger::write_last_auto_run_atomic(target_dir, ledger::now_unix_secs());
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::CARGO_LOCK_FILES;
    use std::fs::OpenOptions;

    #[test]
    fn run_pipeline_dry_run_creates_no_targone_or_lock_files() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let deps = target.join("debug").join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(deps.join("dummy.rlib"), b"hello").unwrap();

        let opts = RunOptions {
            dry_run: true,
            ..Default::default()
        };
        let report = run_pipeline(&target, Mode::Slim, &Config::default(), &opts);
        assert!(report.dry_run);
        assert_eq!(report.schema_version, 1);
        assert_eq!(report.reclaimed_bytes, 0);
        assert!(!target.join(".targone").exists());
        for lock_name in CARGO_LOCK_FILES {
            assert!(
                !target.join("debug").join(lock_name).exists(),
                "dry-run must not create {lock_name}"
            );
        }
    }

    #[test]
    fn run_pipeline_max_size_check_above_unique_size_skips_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let deps = target.join("debug").join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        let artifact = deps.join("artifact.rlib");
        std::fs::write(&artifact, vec![0u8; 4096]).unwrap();

        let opts = RunOptions {
            dry_run: false,
            max_size_check_gb: Some(1.0),
            ..Default::default()
        };
        let report = run_pipeline(&target, Mode::Clean, &Config::default(), &opts);
        assert_eq!(report.schema_version, 1);
        assert_eq!(report.reclaimed_bytes, 0);
        assert_eq!(report.passes.len(), 1);
        assert_eq!(report.passes[0].name, "threshold");
        assert!(report.passes[0].warnings[0].contains("below threshold"));
        assert!(artifact.exists());
        assert!(!target.join(".targone").exists());
        for lock_name in CARGO_LOCK_FILES {
            assert!(!target.join("debug").join(lock_name).exists());
        }
    }

    #[test]
    fn run_pipeline_invalid_max_size_check_skips_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let deps = target.join("debug").join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(deps.join("artifact.rlib"), b"abc").unwrap();

        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.5] {
            let opts = RunOptions {
                dry_run: false,
                max_size_check_gb: Some(bad),
                ..Default::default()
            };
            let report = run_pipeline(&target, Mode::Clean, &Config::default(), &opts);
            assert_eq!(report.passes.len(), 1);
            assert_eq!(report.passes[0].name, "threshold");
            assert!(report.passes[0].warnings[0].contains("invalid max-size-check"));
            for lock_name in CARGO_LOCK_FILES {
                assert!(!target.join("debug").join(lock_name).exists());
            }
        }
    }

    #[test]
    fn aggregate_report_serializes_schema_version_one() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir_all(target.join("debug").join("deps")).unwrap();

        let opts = RunOptions {
            dry_run: true,
            ..Default::default()
        };
        let report = run_pipeline(&target, Mode::Clean, &Config::default(), &opts);
        let val = serde_json::to_value(&report).unwrap();
        assert_eq!(val["schema_version"], 1);
        assert_eq!(val["dry_run"], true);
    }

    #[test]
    fn run_auto_worker_timeout_returns_zero_without_writing_last_auto_run() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let profile = target.join("debug");
        std::fs::create_dir_all(profile.join("deps")).unwrap();

        let build_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(profile.join(".cargo-build-lock"))
            .unwrap();
        build_lock.try_lock().unwrap();

        let mut cfg = Config::default();
        cfg.auto.min_interval_secs = 0;
        cfg.auto.lock_wait_secs = 0;

        let code = run_auto_worker(&target, Mode::Clean, &cfg);
        drop(build_lock);

        assert_eq!(code, 0);
        assert!(
            !ledger::last_auto_run_path(&target).exists(),
            "last-auto-run must not be written on lock-wait timeout"
        );
    }

    #[test]
    fn run_auto_worker_happy_path_writes_last_auto_run_and_respects_cooldown() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let debug_deps = target.join("debug").join("deps");
        std::fs::create_dir_all(&debug_deps).unwrap();
        std::fs::write(debug_deps.join("foo.rlib"), b"data").unwrap();

        let mut cfg = Config::default();
        cfg.auto.min_interval_secs = 3600;
        cfg.auto.lock_wait_secs = 0;
        cfg.auto.max_size_gb = 1.0;

        let code = run_auto_worker(&target, Mode::Clean, &cfg);
        assert_eq!(code, 0);
        assert!(ledger::read_last_auto_run(&target).is_some());

        // Set a future timestamp and add a second profile; cooldown must skip without touching it.
        let future_ts = ledger::now_unix_secs() + 100;
        ledger::write_last_auto_run_atomic(&target, future_ts).unwrap();
        let release_dir = target.join("release");
        std::fs::create_dir_all(release_dir.join("deps")).unwrap();

        let code2 = run_auto_worker(&target, Mode::Clean, &cfg);
        assert_eq!(code2, 0);
        assert_eq!(ledger::read_last_auto_run(&target), Some(future_ts));
        for lock_name in CARGO_LOCK_FILES {
            assert!(!release_dir.join(lock_name).exists());
        }
    }
}
