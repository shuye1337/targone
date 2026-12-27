use super::{ensure_non_symlink_within_target, norm_path_key, ApplyContext, Pass, ScanContext};
use crate::config::Config;
use crate::lock::IncrementalLockGuard;
use crate::model::{
    summarize_categories, ActionCategory, PassPlan, PassReport, PlannedAction, SkippedItem,
};
use crate::passes::gc::compute_ledger_live_units;
use crate::scanner::session_lock_path;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime};

pub struct IncrementalPass;

impl IncrementalPass {
    /// Plans incremental cleanup, reusing precomputed `live_incs` per `profile_id` when supplied.
    pub fn plan_with_live_incs(
        &self,
        ctx: &ScanContext<'_>,
        cfg: &Config,
        precomputed_live_incs: Option<&HashMap<String, HashSet<String>>>,
    ) -> PassPlan {
        let mut plan = PassPlan {
            name: self.name().to_string(),
            ..Default::default()
        };
        if !cfg.incremental.enabled {
            return plan;
        }
        let grace = Duration::from_secs(cfg.gc.stale_toolchain_grace_days.saturating_mul(86_400));
        let cutoff = ctx.now.checked_sub(grace).unwrap_or(SystemTime::UNIX_EPOCH);
        let idle_cutoff = cfg
            .gc
            .max_idle_days
            .and_then(|d| ctx.now.checked_sub(Duration::from_secs(d.saturating_mul(86_400))));
        let keep_pkgs: HashSet<String> = cfg
            .gc
            .keep_packages
            .iter()
            .map(|s| s.replace('-', "_"))
            .collect();

        for profile in &ctx.scan.profiles {
            if profile.incremental_dirs.is_empty() {
                continue;
            }
            let has_non_kept = profile
                .incremental_dirs
                .iter()
                .any(|inc| !keep_pkgs.contains(&inc.crate_name.replace('-', "_")));
            if !has_non_kept {
                continue;
            }

            let computed_liveness;
            let (live_incs, partial_ledger): (Option<&HashSet<String>>, bool) =
                match precomputed_live_incs.and_then(|m| m.get(&profile.profile_id)) {
                    Some(incs) => (Some(incs), false),
                    None => {
                        computed_liveness = ctx.ledger.and_then(|entries| {
                            let has_profile =
                                entries.iter().any(|e| e.profile_id == profile.profile_id);
                            if !has_profile {
                                return None;
                            }
                            Some(compute_ledger_live_units(
                                profile,
                                entries,
                                ctx.now,
                                grace,
                                ctx.drop_old_rustc,
                                ctx.installed_rustc_ids.as_ref(),
                            ))
                        });
                        match computed_liveness.as_ref() {
                            Some(l) => (Some(&l.live_incs), l.partial_ledger),
                            None => (None, false),
                        }
                    }
                };
            if partial_ledger {
                plan.warnings.push(format!(
                    "partial ledger for profile '{}': skipping ledger-based stale incremental dir eviction",
                    profile.profile_id
                ));
            }

            // Max mtime per crate_name for no-ledger fallback
            let mut crate_max_mtime: HashMap<&str, SystemTime> = HashMap::new();
            for inc in &profile.incremental_dirs {
                if let Some(m) = inc.latest_mtime {
                    crate_max_mtime
                        .entry(inc.crate_name.as_str())
                        .and_modify(|p| {
                            if m > *p {
                                *p = m;
                            }
                        })
                        .or_insert(m);
                }
            }

            for inc in &profile.incremental_dirs {
                if keep_pkgs.contains(&inc.crate_name.replace('-', "_")) {
                    continue;
                }
                let is_stale_dir = if partial_ledger {
                    false
                } else if let Some(incs) = live_incs {
                    !incs.contains(&norm_path_key(&inc.path))
                        && inc.latest_mtime.map(|m| m < cutoff).unwrap_or(false)
                } else {
                    crate_max_mtime
                        .get(inc.crate_name.as_str())
                        .zip(inc.latest_mtime)
                        .map(|(max_m, cur_m)| {
                            max_m
                                .checked_sub(grace)
                                .map(|thr| cur_m < thr)
                                .unwrap_or(false)
                        })
                        .unwrap_or(false)
                };
                let is_idle = idle_cutoff
                    .zip(inc.latest_mtime)
                    .map(|(ic, m)| m < ic)
                    .unwrap_or(false);

                if is_stale_dir || is_idle {
                    plan.actions.push(PlannedAction::RemoveDir {
                        category: ActionCategory::StaleIncrementalDir,
                        profile_id: profile.profile_id.clone(),
                        path: inc.path.clone(),
                        estimated_bytes: inc.estimated_bytes,
                        reason: if is_idle {
                            "incremental dir exceeded max_idle_days".to_string()
                        } else {
                            "superseded incremental hash dir".to_string()
                        },
                    });
                    continue;
                }

                // Session pruning: only when newest session is finalized
                let keep = cfg.incremental.keep_sessions.max(1);
                if inc.sessions.len() > keep {
                    let newest = &inc.sessions[inc.sessions.len() - 1];
                    if !newest.finalized {
                        plan.skipped.push(SkippedItem {
                            path: inc.path.clone(),
                            reason: "newest incremental session not finalized".to_string(),
                        });
                        continue;
                    }
                    let drop_count = inc.sessions.len() - keep;
                    for s in &inc.sessions[..drop_count] {
                        plan.actions.push(PlannedAction::RemoveDir {
                            category: ActionCategory::StaleSession,
                            profile_id: profile.profile_id.clone(),
                            path: s.path.clone(),
                            estimated_bytes: s.estimated_bytes,
                            reason: "superseded incremental s-* session".to_string(),
                        });
                    }
                }
            }
        }
        plan
    }
}

impl Pass for IncrementalPass {
    fn name(&self) -> &'static str {
        "incremental"
    }

    fn plan(&self, ctx: &ScanContext<'_>, cfg: &Config) -> PassPlan {
        self.plan_with_live_incs(ctx, cfg, None)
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
            if !ctx.locked_profiles.contains(action.profile_id()) {
                report.skipped.push(SkippedItem {
                    path: action.primary_path().to_path_buf(),
                    reason: "profile locked by active Cargo build".to_string(),
                });
                continue;
            }
            if !matches!(
                action.category(),
                ActionCategory::StaleIncrementalDir | ActionCategory::StaleSession
            ) {
                continue;
            }
            let safe = match ensure_non_symlink_within_target(ctx.target_dir, action.primary_path())
            {
                Ok(p) => p,
                Err(reason) => {
                    report.skipped.push(SkippedItem {
                        path: action.primary_path().to_path_buf(),
                        reason,
                    });
                    continue;
                }
            };
            let inc_dir = match action.category() {
                ActionCategory::StaleIncrementalDir => safe.clone(),
                ActionCategory::StaleSession => {
                    let Some(raw_parent) = action.primary_path().parent() else {
                        continue;
                    };
                    match ensure_non_symlink_within_target(ctx.target_dir, raw_parent) {
                        Ok(p) => p,
                        Err(reason) => {
                            report.skipped.push(SkippedItem {
                                path: action.primary_path().to_path_buf(),
                                reason,
                            });
                            continue;
                        }
                    }
                }
                _ => unreachable!(),
            };
            let lock_guard = match IncrementalLockGuard::try_acquire(&inc_dir) {
                Ok(Some(g)) => g,
                Ok(None) => {
                    report.skipped.push(SkippedItem {
                        path: action.primary_path().to_path_buf(),
                        reason: "incremental session lock held".to_string(),
                    });
                    continue;
                }
                Err(e) => {
                    report.skipped.push(SkippedItem {
                        path: action.primary_path().to_path_buf(),
                        reason: e.to_string(),
                    });
                    continue;
                }
            };

            // On Windows, open s-*.lock handles inside `inc_dir` prevent deleting `inc_dir` itself.
            // Release handles immediately after verifying no other process holds a lock.
            if action.category() == ActionCategory::StaleIncrementalDir {
                drop(lock_guard);
                match std::fs::remove_dir_all(&safe) {
                    Ok(()) => {
                        report.actions_count += 1;
                        report.reclaimed_bytes = report
                            .reclaimed_bytes
                            .saturating_add(action.estimated_bytes());
                    }
                    Err(e) => report.skipped.push(SkippedItem {
                        path: action.primary_path().to_path_buf(),
                        reason: e.to_string(),
                    }),
                }
                continue;
            }

            // For StaleSession, the lock file lives in parent `inc_dir`, so keep `lock_guard`
            // held while deleting `safe` and release only before removing the session's lock file.
            match std::fs::remove_dir_all(&safe) {
                Ok(()) => {
                    let sname = action
                        .primary_path()
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy();
                    let maybe_lock = session_lock_path(&inc_dir, &sname);
                    drop(lock_guard);
                    if let Some(lp) = maybe_lock {
                        if std::fs::symlink_metadata(&lp)
                            .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
                            .unwrap_or(false)
                        {
                            let _ = std::fs::remove_file(lp);
                        }
                    }
                    report.actions_count += 1;
                    report.reclaimed_bytes = report
                        .reclaimed_bytes
                        .saturating_add(action.estimated_bytes());
                }
                Err(e) => report.skipped.push(SkippedItem {
                    path: action.primary_path().to_path_buf(),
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
    use std::path::PathBuf;

    #[test]
    fn prunes_older_session_only_when_newest_is_finalized() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let inc = t.join("debug").join("incremental").join("demo-abc123");
        let s1 = inc.join("s-100-aaa-hash1");
        let s2 = inc.join("s-200-bbb-hash2");
        std::fs::create_dir_all(&s1).unwrap();
        std::fs::create_dir_all(&s2).unwrap();
        let older_mtime = SystemTime::now() - Duration::from_secs(60);
        for f in ["dep-graph.bin", "query-cache.bin", "work-products.bin"] {
            let old_file = std::fs::File::create(s1.join(f)).unwrap();
            std::io::Write::write_all(&mut &old_file, b"old").unwrap();
            old_file.set_modified(older_mtime).unwrap();
        }
        // s2 incomplete -> must skip pruning
        std::fs::write(s2.join("dep-graph.bin"), b"partial").unwrap();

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
        let p1 = IncrementalPass.plan(&ctx, &cfg);
        assert!(p1.actions.is_empty());

        // Now finalize s2
        std::fs::write(s2.join("query-cache.bin"), b"ok").unwrap();
        std::fs::write(s2.join("work-products.bin"), b"ok").unwrap();
        let scan2 = scan_target(&t, probe.as_ref());
        let ctx2 = ScanContext { scan: &scan2, ..ctx };
        let p2 = IncrementalPass.plan(&ctx2, &cfg);
        assert_eq!(p2.actions.len(), 1);
        assert_eq!(p2.actions[0].primary_path(), s1.as_path());
    }

    #[test]
    fn incremental_apply_removes_stale_session_and_dir_on_windows() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let dbg = t.join("debug");
        let inc_root = dbg.join("incremental");

        // Active incremental dir with an old finalized session + lock file and a newer finalized session
        let inc_active = inc_root.join("demo-222222");
        let s_old = inc_active.join("s-100-aaa-hash1");
        let s_new = inc_active.join("s-200-bbb-hash2");
        let s_old_lock = inc_active.join("s-100-aaa.lock");
        let s_new_lock = inc_active.join("s-200-bbb.lock");
        std::fs::create_dir_all(&s_old).unwrap();
        std::fs::create_dir_all(&s_new).unwrap();
        let older_mtime = SystemTime::now() - Duration::from_secs(60);
        for f in ["dep-graph.bin", "query-cache.bin", "work-products.bin"] {
            let old_file = std::fs::File::create(s_old.join(f)).unwrap();
            std::io::Write::write_all(&mut &old_file, b"old").unwrap();
            old_file.set_modified(older_mtime).unwrap();
            std::fs::write(s_new.join(f), b"new").unwrap();
        }
        std::fs::write(&s_old_lock, b"").unwrap();
        std::fs::write(&s_new_lock, b"").unwrap();

        // Stale incremental dir containing its own unlocked s-*.lock file
        let inc_stale = inc_root.join("demo-111111");
        let s_stale = inc_stale.join("s-050-zzz-hash0");
        let s_stale_lock = inc_stale.join("s-050-zzz.lock");
        std::fs::create_dir_all(&s_stale).unwrap();
        for f in ["dep-graph.bin", "query-cache.bin", "work-products.bin"] {
            std::fs::write(s_stale.join(f), b"stale").unwrap();
        }
        std::fs::write(&s_stale_lock, b"").unwrap();

        // Ledger marks only inc_active as live
        let entries = vec![crate::ledger::LedgerEntry {
            ts: 20,
            rustc_id: "1.101.0|abc|x86_64".into(),
            profile_id: "debug".into(),
            unit_dir: Some(dbg.join("build").join("demo").join("2222222222222222")),
            pkg_name: "demo".into(),
            crate_name: "demo".into(),
            target_kind: "bin".into(),
            is_primary: true,
            incremental_dir: Some(inc_active.clone()),
            extern_paths: vec![],
            extra_live_dirs: vec![],
        }];

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.gc.stale_toolchain_grace_days = 0;
        let ctx = ScanContext {
            scan: &scan,
            ledger: Some(&entries),
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now() + Duration::from_secs(10),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
            excluded_paths: HashSet::new(),
        };
        let plan = IncrementalPass.plan(&ctx, &cfg);
        assert_eq!(plan.actions.len(), 2, "expected stale dir + stale session actions: {plan:?}");

        let mut locked = HashSet::new();
        locked.insert("debug".to_string());
        let apply_ctx = ApplyContext {
            target_dir: &t,
            locked_profiles: &locked,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
        };
        let report = IncrementalPass.apply(&plan, &apply_ctx);
        assert_eq!(report.actions_count, 2, "skipped: {:?}", report.skipped);
        assert!(!inc_stale.exists(), "stale incremental dir should be deleted");
        assert!(!s_old.exists(), "old session dir should be deleted");
        assert!(!s_old_lock.exists(), "old session lock file should be deleted");
        assert!(s_new.exists(), "newest session dir must remain");
        assert!(s_new_lock.exists(), "newest session lock file must remain");
    }

    #[test]
    fn incremental_apply_removes_stale_dir_without_lock_and_skips_held_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let inc_root = t.join("debug").join("incremental");

        // Stale dir with no s-*.lock file
        let inc_unlocked = inc_root.join("demo-111111");
        let s_unlocked = inc_unlocked.join("s-100-aaa-h1");
        std::fs::create_dir_all(&s_unlocked).unwrap();
        for f in ["dep-graph.bin", "query-cache.bin", "work-products.bin"] {
            std::fs::write(s_unlocked.join(f), b"old").unwrap();
        }

        // Stale dir with a currently held s-*.lock file
        let inc_held = inc_root.join("demo-222222");
        let s_held = inc_held.join("s-101-bbb-h2");
        std::fs::create_dir_all(&s_held).unwrap();
        for f in ["dep-graph.bin", "query-cache.bin", "work-products.bin"] {
            std::fs::write(s_held.join(f), b"held").unwrap();
        }
        let held_lock_path = inc_held.join("s-101-bbb.lock");
        let held_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&held_lock_path)
            .unwrap();
        held_file.try_lock().unwrap();

        let plan = PassPlan {
            name: "incremental".into(),
            actions: vec![
                PlannedAction::RemoveDir {
                    category: ActionCategory::StaleIncrementalDir,
                    profile_id: "debug".into(),
                    path: inc_unlocked.clone(),
                    estimated_bytes: 0,
                    reason: "test unlocked".into(),
                },
                PlannedAction::RemoveDir {
                    category: ActionCategory::StaleIncrementalDir,
                    profile_id: "debug".into(),
                    path: inc_held.clone(),
                    estimated_bytes: 0,
                    reason: "test held".into(),
                },
            ],
            skipped: vec![],
            warnings: vec![],
        };
        let probe = default_probe();
        let comp = default_compressor();
        let mut locked = HashSet::new();
        locked.insert("debug".to_string());
        let apply_ctx = ApplyContext {
            target_dir: &t,
            locked_profiles: &locked,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
        };
        let report = IncrementalPass.apply(&plan, &apply_ctx);
        assert_eq!(report.actions_count, 1);
        assert!(!inc_unlocked.exists(), "unlocked stale dir should be deleted");
        assert!(inc_held.exists(), "held lock dir must not be deleted");
        assert!(report
            .skipped
            .iter()
            .any(|s| s.path == inc_held && s.reason == "incremental session lock held"));
        drop(held_file);
    }

    #[test]
    fn incremental_no_ledger_fallback_uses_crate_max_mtime_minus_grace() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let inc_root = t.join("debug").join("incremental");
        let now = SystemTime::now();
        let old_mtime = now - Duration::from_secs(10 * 86_400);
        let recent_mtime = now - Duration::from_secs(2 * 86_400);

        let mk = |name: &str, mtime: SystemTime| {
            let dir = inc_root.join(name);
            let s = dir.join("s-100-aaa-h1");
            std::fs::create_dir_all(&s).unwrap();
            for f in ["dep-graph.bin", "query-cache.bin", "work-products.bin"] {
                let file = std::fs::File::create(s.join(f)).unwrap();
                std::io::Write::write_all(&mut &file, b"ok").unwrap();
                file.set_modified(mtime).unwrap();
            }
            dir
        };

        let inc_old = mk("demo-old", old_mtime);
        let inc_recent = mk("demo-recent", recent_mtime);
        let inc_new = mk("demo-new", now);

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.gc.stale_toolchain_grace_days = 7;
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now,
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
            excluded_paths: HashSet::new(),
        };
        let plan = IncrementalPass.plan(&ctx, &cfg);
        let removed: HashSet<PathBuf> = plan
            .actions
            .iter()
            .filter(|a| a.category() == ActionCategory::StaleIncrementalDir)
            .map(|a| a.primary_path().to_path_buf())
            .collect();
        assert!(removed.contains(&inc_old), "older than max - 7d should be removed");
        assert!(!removed.contains(&inc_recent), "within grace window must survive");
        assert!(!removed.contains(&inc_new), "newest dir must survive");
    }

    #[test]
    fn incremental_partial_ledger_skips_stale_dir_eviction_with_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let dbg = t.join("debug");
        let u_app = dbg.join("build").join("app").join("0000000000000001");
        let u_mid = dbg.join("build").join("mid").join("1111111111111111");
        for u in [&u_app, &u_mid] {
            std::fs::create_dir_all(u.join("fingerprint")).unwrap();
            std::fs::create_dir_all(u.join("out")).unwrap();
            std::fs::write(u.join("fingerprint").join("bin-app.json"), r#"{"rustc":100}"#).unwrap();
        }
        std::fs::write(u_mid.join("out").join("libmid.rlib"), b"mid").unwrap();

        let inc_dir = dbg.join("incremental").join("mid-111111");
        let s = inc_dir.join("s-100-aaa-h1");
        std::fs::create_dir_all(&s).unwrap();
        for f in ["dep-graph.bin", "query-cache.bin", "work-products.bin"] {
            std::fs::write(s.join(f), b"data").unwrap();
        }

        let entries = vec![crate::ledger::LedgerEntry {
            ts: 10,
            rustc_id: "1.101.0|abc|x86_64".into(),
            profile_id: "debug".into(),
            unit_dir: Some(u_app),
            pkg_name: "app".into(),
            crate_name: "app".into(),
            target_kind: "bin".into(),
            is_primary: true,
            incremental_dir: None,
            extern_paths: vec![u_mid.join("out").join("libmid.rlib")],
            extra_live_dirs: vec![],
        }];

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.gc.stale_toolchain_grace_days = 0;
        let ctx = ScanContext {
            scan: &scan,
            ledger: Some(&entries),
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now() + Duration::from_secs(10),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
            excluded_paths: HashSet::new(),
        };
        let plan = IncrementalPass.plan(&ctx, &cfg);
        assert!(!plan.warnings.is_empty(), "expected partial ledger warning");
        assert!(plan.actions.is_empty(), "partial ledger must skip stale dir eviction");
    }
}
