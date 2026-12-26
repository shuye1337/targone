use super::{ensure_non_symlink_within_target, norm_path_key, ApplyContext, Pass, ScanContext};
use crate::config::Config;
use crate::ledger::LedgerEntry;
use crate::model::{
    summarize_categories, ActionCategory, FileId, PassPlan, PassReport, PlannedAction, SkippedItem,
    TargetLayout,
};
use crate::scanner::{ProfileScan, UnitParseState};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

pub struct GcPass;

/// Queries `rustup toolchain list` and runs `rustc +<name> -vV` for each toolchain.
/// Returns `None` if `rustup` is unavailable or any query fails.
pub fn probe_installed_rustc_ids() -> Option<HashSet<String>> {
    let list = Command::new("rustup")
        .args(["toolchain", "list"])
        .output()
        .ok()?;
    if !list.status.success() {
        return None;
    }
    let mut ids = HashSet::new();
    for line in String::from_utf8_lossy(&list.stdout).lines() {
        let name = line.split_whitespace().next()?;
        if name.is_empty() {
            continue;
        }
        let id = crate::ledger::query_rustc_id(Path::new("rustc"), Some(name)).ok()?;
        ids.insert(id);
    }
    (!ids.is_empty()).then_some(ids)
}

fn is_older_than(mtime: Option<SystemTime>, cutoff: SystemTime) -> bool {
    mtime.map(|t| t < cutoff).unwrap_or(false)
}

fn bucket_ts_is_older_than(ts: i64, cutoff: SystemTime) -> bool {
    let time = if ts >= 0 {
        match SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(ts as u64)) {
            Some(t) => t,
            None => return false,
        }
    } else {
        match SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(ts.unsigned_abs())) {
            Some(t) => t,
            None => return true,
        }
    };
    time < cutoff
}

fn unit_dir_from_artifact_path(profile_dir: &Path, artifact: &Path) -> Option<PathBuf> {
    let build_dir = profile_dir.join("build");
    let build_norm = std::fs::canonicalize(&build_dir).unwrap_or_else(|_| build_dir.clone());
    let art_norm = std::fs::canonicalize(artifact).unwrap_or_else(|_| artifact.to_path_buf());

    let (pkg, uid) = if let Ok(rel) = art_norm.strip_prefix(&build_norm) {
        let mut comps = rel.components();
        let pkg = comps.next()?.as_os_str().to_os_string();
        let uid = comps.next()?.as_os_str().to_os_string();
        (pkg, uid)
    } else {
        let bk = norm_path_key(&build_norm);
        let ak = norm_path_key(&art_norm);
        let sep = if cfg!(windows) { '\\' } else { '/' };
        let prefix = if bk.ends_with(sep) {
            bk
        } else {
            format!("{bk}{sep}")
        };
        let rest = ak.strip_prefix(&prefix)?;
        let mut parts = rest.split(sep).filter(|s| !s.is_empty());
        let pkg = parts.next()?;
        let uid = parts.next()?;
        (OsString::from(pkg), OsString::from(uid))
    };

    let unit = build_dir.join(pkg).join(uid);
    unit.is_dir().then_some(unit)
}

fn record_entry_deps(
    profile_dir: &Path,
    entry: &LedgerEntry,
    bucket_live_units: &mut HashSet<String>,
    live_incs: &mut HashSet<String>,
    queue: &mut VecDeque<String>,
) {
    if let Some(ref inc) = entry.incremental_dir {
        live_incs.insert(norm_path_key(inc));
    }
    for dep in entry.extern_paths.iter().chain(entry.extra_live_dirs.iter()) {
        let resolved = unit_dir_from_artifact_path(profile_dir, dep)
            .or_else(|| dep.is_dir().then(|| dep.clone()));
        if let Some(dep_unit) = resolved {
            let dk = norm_path_key(&dep_unit);
            if bucket_live_units.insert(dk.clone()) {
                queue.push_back(dk);
            }
        }
    }
}

/// Computes live unit dirs via BFS reachability for every `(profile_id, rustc_id)` bucket.
pub fn compute_ledger_live_units(
    profile: &ProfileScan,
    entries: &[LedgerEntry],
    now: SystemTime,
    grace: Duration,
    drop_old_rustc: bool,
    installed_rustc_ids: Option<&HashSet<String>>,
) -> (HashSet<String>, HashSet<String>, HashSet<String>) {
    // Returns (live_unit_keys, old_rustc_unit_keys, live_inc_keys)
    let mut by_rustc: HashMap<&str, Vec<&LedgerEntry>> = HashMap::new();
    for e in entries {
        if e.profile_id == profile.profile_id {
            by_rustc.entry(e.rustc_id.as_str()).or_default().push(e);
        }
    }

    let newest_rustc = by_rustc
        .iter()
        .max_by_key(|(r, es)| (es.iter().map(|e| e.ts).max().unwrap_or(i64::MIN), *r))
        .map(|(r, _)| *r);

    let cutoff = now.checked_sub(grace).unwrap_or(SystemTime::UNIX_EPOCH);
    let unit_has_run: HashMap<String, (&str, bool)> = profile
        .v2_units
        .iter()
        .map(|u| (norm_path_key(&u.unit_dir), (u.pkg_name.as_str(), u.has_run_dir)))
        .collect();

    let mut live_units = HashSet::new();
    let mut old_rustc_units = HashSet::new();
    let mut live_incs = HashSet::new();

    for (rustc_id, bucket) in by_rustc {
        let bucket_max_ts = bucket.iter().map(|e| e.ts).max().unwrap_or(i64::MIN);

        let is_old_rustc = match installed_rustc_ids {
            Some(installed) => !installed.contains(rustc_id),
            None => newest_rustc.map(|nr| nr != rustc_id).unwrap_or(false),
        };
        if is_old_rustc && (drop_old_rustc || bucket_ts_is_older_than(bucket_max_ts, cutoff)) {
            for e in bucket {
                if let Some(ref ud) = e.unit_dir {
                    old_rustc_units.insert(norm_path_key(ud));
                }
            }
            continue;
        }

        // Index latest entry per unit_dir and latest root per (pkg, target_kind, crate_name)
        let mut by_unit: HashMap<String, &LedgerEntry> = HashMap::new();
        let mut latest_by_key: HashMap<(&str, &str, &str), &LedgerEntry> = HashMap::new();
        let mut latest_build_script: HashMap<&str, &LedgerEntry> = HashMap::new();

        for e in &bucket {
            if let Some(ref ud) = e.unit_dir {
                let uk = norm_path_key(ud);
                match by_unit.get(&uk) {
                    Some(prev) if prev.ts > e.ts => {}
                    _ => {
                        by_unit.insert(uk, e);
                    }
                }
            }
            let ukey = (
                e.pkg_name.as_str(),
                e.target_kind.as_str(),
                e.crate_name.as_str(),
            );
            match latest_by_key.get(&ukey) {
                Some(prev) if prev.ts > e.ts => {}
                _ => {
                    latest_by_key.insert(ukey, e);
                }
            }
            if e.target_kind == "build-script-build" {
                match latest_build_script.get(e.pkg_name.as_str()) {
                    Some(prev) if prev.ts > e.ts => {}
                    _ => {
                        latest_build_script.insert(e.pkg_name.as_str(), e);
                    }
                }
            }
        }

        let is_root = |e: &LedgerEntry| -> bool {
            e.is_primary
                || matches!(
                    e.target_kind.as_str(),
                    "bin" | "lib-test" | "test" | "bench" | "example"
                )
        };
        let mut roots: Vec<&LedgerEntry> = latest_by_key
            .values()
            .copied()
            .filter(|e| is_root(e))
            .collect();
        if roots.is_empty() {
            roots = latest_by_key.values().copied().collect();
        }

        let mut bucket_live_units = HashSet::new();
        let mut queue = VecDeque::new();
        for r in roots {
            if let Some(ref ud) = r.unit_dir {
                let uk = norm_path_key(ud);
                if bucket_live_units.insert(uk.clone()) {
                    queue.push_back(uk);
                }
            } else {
                record_entry_deps(
                    &profile.dir,
                    r,
                    &mut bucket_live_units,
                    &mut live_incs,
                    &mut queue,
                );
            }
        }

        while let Some(uk) = queue.pop_front() {
            if let Some(e) = by_unit.get(&uk) {
                record_entry_deps(
                    &profile.dir,
                    e,
                    &mut bucket_live_units,
                    &mut live_incs,
                    &mut queue,
                );
            }
        }

        // Preserve build-script-build (and its deps / incremental dir) for any package
        // with a live unit in this bucket owning run/
        let mut pkgs_needing_build_script = Vec::new();
        for uk in &bucket_live_units {
            if let Some((pkg, true)) = unit_has_run.get(uk) {
                pkgs_needing_build_script.push(*pkg);
            }
        }
        for pkg in pkgs_needing_build_script {
            if let Some(bs) = latest_build_script.get(pkg) {
                if let Some(ref ud) = bs.unit_dir {
                    let uk = norm_path_key(ud);
                    if bucket_live_units.insert(uk.clone()) {
                        queue.push_back(uk);
                    }
                } else {
                    record_entry_deps(
                        &profile.dir,
                        bs,
                        &mut bucket_live_units,
                        &mut live_incs,
                        &mut queue,
                    );
                }
            }
        }

        while let Some(uk) = queue.pop_front() {
            if let Some(e) = by_unit.get(&uk) {
                record_entry_deps(
                    &profile.dir,
                    e,
                    &mut bucket_live_units,
                    &mut live_incs,
                    &mut queue,
                );
            }
        }

        live_units.extend(bucket_live_units);
    }

    (live_units, old_rustc_units, live_incs)
}

impl Pass for GcPass {
    fn name(&self) -> &'static str {
        "gc"
    }

    fn plan(&self, ctx: &ScanContext<'_>, cfg: &Config) -> PassPlan {
        let mut plan = PassPlan {
            name: self.name().to_string(),
            ..Default::default()
        };
        if !cfg.gc.enabled {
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
            let mut deleting_units: HashSet<String> = HashSet::new();
            let mut deleting_legacy: HashSet<PathBuf> = HashSet::new();
            let mut deleted_legacy_fids: HashSet<FileId> = HashSet::new();

            let has_profile_ledger = ctx
                .ledger
                .map(|all| all.iter().any(|e| e.profile_id == profile.profile_id))
                .unwrap_or(false);

            if has_profile_ledger {
                let (live, old_rustc, _) = compute_ledger_live_units(
                    profile,
                    ctx.ledger.unwrap(),
                    ctx.now,
                    grace,
                    ctx.drop_old_rustc,
                    ctx.installed_rustc_ids.as_ref(),
                );
                for u in &profile.v2_units {
                    if keep_pkgs.contains(&u.pkg_name.replace('-', "_")) {
                        continue;
                    }
                    if matches!(u.state, UnitParseState::Unparsed) {
                        plan.skipped.push(SkippedItem {
                            path: u.unit_dir.clone(),
                            reason: "unparsed fingerprint".to_string(),
                        });
                        continue;
                    }
                    let uk = norm_path_key(&u.unit_dir);
                    if old_rustc.contains(&uk) {
                        deleting_units.insert(uk);
                        plan.actions.push(PlannedAction::RemoveDir {
                            category: ActionCategory::OldRustc,
                            profile_id: profile.profile_id.clone(),
                            path: u.unit_dir.clone(),
                            estimated_bytes: u.estimated_bytes,
                            reason: "uninstalled or older rustc toolchain".to_string(),
                        });
                    } else if !live.contains(&uk) && is_older_than(u.latest_mtime, cutoff) {
                        deleting_units.insert(uk);
                        plan.actions.push(PlannedAction::RemoveDir {
                            category: ActionCategory::SupersededUnit,
                            profile_id: profile.profile_id.clone(),
                            path: u.unit_dir.clone(),
                            estimated_bytes: u.estimated_bytes,
                            reason: "unreachable from latest primary roots".to_string(),
                        });
                    } else if let Some(ic) = idle_cutoff {
                        if is_older_than(u.latest_mtime, ic) {
                            deleting_units.insert(uk);
                            plan.actions.push(PlannedAction::RemoveDir {
                                category: ActionCategory::IdleExpired,
                                profile_id: profile.profile_id.clone(),
                                path: u.unit_dir.clone(),
                                estimated_bytes: u.estimated_bytes,
                                reason: "exceeded configured max_idle_days".to_string(),
                            });
                        }
                    }
                }
            } else {
                // No-ledger fallback: group by fingerprint.rustc u64 inside this profile
                let mut group_max: HashMap<u64, SystemTime> = HashMap::new();
                for u in &profile.v2_units {
                    if let UnitParseState::Parsed {
                        rustc_hash,
                        invoked_mtime,
                    } = u.state
                    {
                        if let Some(t) = invoked_mtime.or(u.latest_mtime) {
                            group_max
                                .entry(rustc_hash)
                                .and_modify(|p| {
                                    if t > *p {
                                        *p = t;
                                    }
                                })
                                .or_insert(t);
                        }
                    }
                }
                let active_group = group_max
                    .into_iter()
                    .max_by_key(|(h, t)| (*t, *h))
                    .map(|(h, _)| h);

                for u in &profile.v2_units {
                    if keep_pkgs.contains(&u.pkg_name.replace('-', "_")) {
                        continue;
                    }
                    match u.state {
                        UnitParseState::Unparsed => {
                            plan.skipped.push(SkippedItem {
                                path: u.unit_dir.clone(),
                                reason: "unparsed fingerprint".to_string(),
                            });
                        }
                        UnitParseState::Parsed { rustc_hash, .. } => {
                            let uk = norm_path_key(&u.unit_dir);
                            let is_active_group =
                                active_group.map(|ag| ag == rustc_hash).unwrap_or(true);
                            if !is_active_group
                                && (ctx.drop_old_rustc || is_older_than(u.latest_mtime, cutoff))
                            {
                                deleting_units.insert(uk);
                                plan.actions.push(PlannedAction::RemoveDir {
                                    category: ActionCategory::OldRustc,
                                    profile_id: profile.profile_id.clone(),
                                    path: u.unit_dir.clone(),
                                    estimated_bytes: u.estimated_bytes,
                                    reason: format!("older rustc group {rustc_hash}"),
                                });
                            } else if let Some(ic) = idle_cutoff {
                                if is_older_than(u.latest_mtime, ic) {
                                    deleting_units.insert(uk);
                                    plan.actions.push(PlannedAction::RemoveDir {
                                        category: ActionCategory::IdleExpired,
                                        profile_id: profile.profile_id.clone(),
                                        path: u.unit_dir.clone(),
                                        estimated_bytes: u.estimated_bytes,
                                        reason: "exceeded configured max_idle_days".to_string(),
                                    });
                                }
                            }
                        }
                    }
                }
            }

            // Legacy v1 cleanup only when profile is Mixed (v2 exists)
            if cfg.gc.clean_legacy_layout && profile.layout == TargetLayout::Mixed {
                for item in &profile.legacy_items {
                    if ctx.force_legacy || is_older_than(item.latest_mtime, cutoff) {
                        deleting_legacy.insert(item.path.clone());
                        for fid in &item.file_ids {
                            deleted_legacy_fids.insert(*fid);
                        }
                        plan.actions.push(PlannedAction::RemoveDir {
                            category: ActionCategory::LegacyV1,
                            profile_id: profile.profile_id.clone(),
                            path: item.path.clone(),
                            estimated_bytes: item.estimated_bytes,
                            reason: "legacy v1 layout superseded by Cargo v2 layout".to_string(),
                        });
                    }
                }
            }

            // Top-level orphan detection
            if cfg.gc.clean_orphans {
                let mut surviving_fids: HashSet<FileId> = HashSet::new();
                let mut surviving_stems_and_exts: HashSet<(String, String)> = HashSet::new();

                for u in &profile.v2_units {
                    if deleting_units.contains(&norm_path_key(&u.unit_dir)) {
                        continue;
                    }
                    for (fname, fid, _) in &u.out_file_ids {
                        surviving_fids.insert(*fid);
                        if let Some((ext, stem)) =
                            crate::scanner::normalize_artifact_stem(Path::new(fname))
                        {
                            surviving_stems_and_exts.insert((stem, ext));
                        }
                    }
                }
                for item in &profile.legacy_items {
                    if !deleting_legacy.contains(&item.path) {
                        for fid in &item.file_ids {
                            surviving_fids.insert(*fid);
                        }
                    }
                }

                for art in &profile.top_level_artifacts {
                    if keep_pkgs.contains(&art.normalized_stem) {
                        continue;
                    }
                    if surviving_fids.contains(&art.file_id) {
                        continue;
                    }
                    if surviving_stems_and_exts
                        .contains(&(art.normalized_stem.clone(), art.ext.clone()))
                    {
                        continue;
                    }
                    let older_than_grace = is_older_than(art.mtime, cutoff);
                    let older_than_target = profile
                        .target_latest_ts
                        .get(&art.normalized_stem)
                        .zip(art.mtime)
                        .map(|(latest, fm)| fm < *latest)
                        .unwrap_or(false);
                    let shared_with_deleted_legacy = deleted_legacy_fids.contains(&art.file_id);
                    if older_than_grace
                        || older_than_target
                        || (ctx.force_legacy && shared_with_deleted_legacy)
                    {
                        plan.actions.push(PlannedAction::RemoveFile {
                            category: ActionCategory::Orphan,
                            profile_id: profile.profile_id.clone(),
                            path: art.path.clone(),
                            estimated_bytes: art.size,
                            reason: "top-level artifact unlinked from surviving units".to_string(),
                        });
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
            if !ctx.locked_profiles.contains(action.profile_id()) {
                report.skipped.push(SkippedItem {
                    path: action.primary_path().to_path_buf(),
                    reason: "profile locked by active Cargo build".to_string(),
                });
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
            let res = match action {
                PlannedAction::RemoveDir { .. } => std::fs::remove_dir_all(&safe),
                PlannedAction::RemoveFile { .. } => std::fs::remove_file(&safe),
                _ => continue,
            };
            match res {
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

    fn write_v2_unit(
        dbg: &Path,
        pkg: &str,
        uid: &str,
        rustc_hash: u64,
        fp_name: &str,
        has_run: bool,
        out_files: &[(&str, &[u8])],
    ) -> PathBuf {
        let u = dbg.join("build").join(pkg).join(uid);
        std::fs::create_dir_all(u.join("fingerprint")).unwrap();
        std::fs::create_dir_all(u.join("out")).unwrap();
        if has_run {
            std::fs::create_dir_all(u.join("run")).unwrap();
        }
        std::fs::write(
            u.join("fingerprint").join(format!("{fp_name}.json")),
            format!(r#"{{"rustc":{rustc_hash}}}"#),
        )
        .unwrap();
        std::fs::write(u.join("fingerprint").join("invoked.timestamp"), b"t").unwrap();
        for (name, bytes) in out_files {
            std::fs::write(u.join("out").join(name), bytes).unwrap();
        }
        u
    }

    #[test]
    fn ledger_bfs_keeps_live_deps_and_drops_superseded_dep_same_rustc() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let dbg = t.join("debug");
        let u_app_old = write_v2_unit(&dbg, "app", "0000000000000001", 100, "bin-app", false, &[]);
        let u_app_new = write_v2_unit(&dbg, "app", "0000000000000002", 100, "bin-app", false, &[]);
        let u_dep_old = write_v2_unit(
            &dbg,
            "tokio",
            "1111111111111111",
            100,
            "lib-tokio",
            false,
            &[("libtokio-1111111111111111.rlib", b"old")],
        );
        let u_dep_new = write_v2_unit(
            &dbg,
            "tokio",
            "2222222222222222",
            100,
            "lib-tokio",
            false,
            &[("libtokio-2222222222222222.rlib", b"new")],
        );

        let rustc = "1.101.0|abc|x86_64".to_string();
        let entries = vec![
            LedgerEntry {
                ts: 10,
                rustc_id: rustc.clone(),
                profile_id: "debug".into(),
                unit_dir: Some(u_dep_old.clone()),
                pkg_name: "tokio".into(),
                crate_name: "tokio".into(),
                target_kind: "lib".into(),
                is_primary: false,
                incremental_dir: None,
                extern_paths: vec![],
                extra_live_dirs: vec![],
            },
            LedgerEntry {
                ts: 11,
                rustc_id: rustc.clone(),
                profile_id: "debug".into(),
                unit_dir: Some(u_app_old.clone()),
                pkg_name: "app".into(),
                crate_name: "app".into(),
                target_kind: "bin".into(),
                is_primary: true,
                incremental_dir: None,
                extern_paths: vec![u_dep_old.join("out").join("libtokio-1111111111111111.rlib")],
                extra_live_dirs: vec![],
            },
            LedgerEntry {
                ts: 20,
                rustc_id: rustc.clone(),
                profile_id: "debug".into(),
                unit_dir: Some(u_dep_new.clone()),
                pkg_name: "tokio".into(),
                crate_name: "tokio".into(),
                target_kind: "lib".into(),
                is_primary: false,
                incremental_dir: None,
                extern_paths: vec![],
                extra_live_dirs: vec![],
            },
            LedgerEntry {
                ts: 21,
                rustc_id: rustc,
                profile_id: "debug".into(),
                unit_dir: Some(u_app_new.clone()),
                pkg_name: "app".into(),
                crate_name: "app".into(),
                target_kind: "bin".into(),
                is_primary: true,
                incremental_dir: None,
                extern_paths: vec![u_dep_new.join("out").join("libtokio-2222222222222222.rlib")],
                extra_live_dirs: vec![],
            },
        ];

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
        };
        let plan = GcPass.plan(&ctx, &cfg);
        let removed: HashSet<PathBuf> = plan
            .actions
            .iter()
            .map(|a| a.primary_path().to_path_buf())
            .collect();
        assert!(removed.contains(&u_app_old));
        assert!(removed.contains(&u_dep_old));
        assert!(!removed.contains(&u_app_new));
        assert!(!removed.contains(&u_dep_new));
    }

    #[test]
    fn no_ledger_keeps_active_rustc_group_even_when_old() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let dbg = t.join("debug");
        let u_active =
            write_v2_unit(&dbg, "serde", "1111111111111111", 999, "lib-serde", false, &[]);
        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let cfg = Config::default();
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now() + Duration::from_secs(365 * 86_400),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
        };
        let plan = GcPass.plan(&ctx, &cfg);
        assert!(
            plan.actions.is_empty(),
            "active rustc group must be retained without max_idle_days: {u_active:?}"
        );
    }

    #[test]
    fn ledger_bfs_keeps_build_script_build_for_live_run_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let dbg = t.join("debug");
        let u_app = write_v2_unit(&dbg, "app", "0000000000000001", 100, "bin-app", false, &[]);
        let u_sys_run = write_v2_unit(
            &dbg,
            "ring",
            "1111111111111111",
            100,
            "lib-ring",
            true,
            &[("libring-1111111111111111.rlib", b"lib")],
        );
        let u_bs_dep = write_v2_unit(
            &dbg,
            "cc",
            "3333333333333333",
            100,
            "lib-cc",
            false,
            &[("libcc-3333333333333333.rlib", b"cc")],
        );
        let u_bs = write_v2_unit(
            &dbg,
            "ring",
            "2222222222222222",
            100,
            "build-script-build",
            false,
            &[],
        );
        let u_bs_stale = write_v2_unit(
            &dbg,
            "ring",
            "4444444444444444",
            100,
            "build-script-build",
            false,
            &[],
        );
        let inc_bs = dbg.join("incremental").join("build_script_build-abc");

        let rustc = "1.101.0|abc|x86_64".to_string();
        let entries = vec![
            LedgerEntry {
                ts: 5,
                rustc_id: rustc.clone(),
                profile_id: "debug".into(),
                unit_dir: Some(u_bs_stale.clone()),
                pkg_name: "ring".into(),
                crate_name: "build_script_build".into(),
                target_kind: "build-script-build".into(),
                is_primary: false,
                incremental_dir: None,
                extern_paths: vec![],
                extra_live_dirs: vec![],
            },
            LedgerEntry {
                ts: 10,
                rustc_id: rustc.clone(),
                profile_id: "debug".into(),
                unit_dir: Some(u_bs_dep.clone()),
                pkg_name: "cc".into(),
                crate_name: "cc".into(),
                target_kind: "lib".into(),
                is_primary: false,
                incremental_dir: None,
                extern_paths: vec![],
                extra_live_dirs: vec![],
            },
            LedgerEntry {
                ts: 12,
                rustc_id: rustc.clone(),
                profile_id: "debug".into(),
                unit_dir: Some(u_bs.clone()),
                pkg_name: "ring".into(),
                crate_name: "build_script_build".into(),
                target_kind: "build-script-build".into(),
                is_primary: false,
                incremental_dir: Some(inc_bs.clone()),
                extern_paths: vec![u_bs_dep.join("out").join("libcc-3333333333333333.rlib")],
                extra_live_dirs: vec![],
            },
            LedgerEntry {
                ts: 15,
                rustc_id: rustc.clone(),
                profile_id: "debug".into(),
                unit_dir: Some(u_sys_run.clone()),
                pkg_name: "ring".into(),
                crate_name: "ring".into(),
                target_kind: "lib".into(),
                is_primary: false,
                incremental_dir: None,
                extern_paths: vec![],
                extra_live_dirs: vec![],
            },
            LedgerEntry {
                ts: 20,
                rustc_id: rustc,
                profile_id: "debug".into(),
                unit_dir: Some(u_app.clone()),
                pkg_name: "app".into(),
                crate_name: "app".into(),
                target_kind: "bin".into(),
                is_primary: true,
                incremental_dir: None,
                extern_paths: vec![u_sys_run.join("out").join("libring-1111111111111111.rlib")],
                extra_live_dirs: vec![],
            },
        ];

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.gc.stale_toolchain_grace_days = 0;
        let now = SystemTime::now() + Duration::from_secs(10);

        let (live, _, live_incs) = compute_ledger_live_units(
            &scan.profiles[0],
            &entries,
            now,
            Duration::ZERO,
            false,
            None,
        );
        assert!(live.contains(&norm_path_key(&u_bs)));
        assert!(live.contains(&norm_path_key(&u_bs_dep)));
        assert!(live_incs.contains(&norm_path_key(&inc_bs)));
        assert!(!live.contains(&norm_path_key(&u_bs_stale)));

        let ctx = ScanContext {
            scan: &scan,
            ledger: Some(&entries),
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now,
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
        };
        let plan = GcPass.plan(&ctx, &cfg);
        let removed: HashSet<PathBuf> = plan
            .actions
            .iter()
            .map(|a| a.primary_path().to_path_buf())
            .collect();
        assert!(!removed.contains(&u_bs));
        assert!(!removed.contains(&u_bs_dep));
        assert!(!removed.contains(&u_sys_run));
        assert!(!removed.contains(&u_app));
        assert!(removed.contains(&u_bs_stale));
    }

    #[test]
    fn orphan_cleanup_removes_stale_unlinked_lib() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let dbg = t.join("debug");
        let live_rlib_name = "liblive_crate-1111111111111111.rlib";
        let u_live = write_v2_unit(
            &dbg,
            "live-crate",
            "1111111111111111",
            100,
            "lib-live_crate",
            false,
            &[(live_rlib_name, b"live")],
        );
        let live_top = dbg.join("liblive-crate.rlib");
        std::fs::hard_link(u_live.join("out").join(live_rlib_name), &live_top).unwrap();
        let orphan_top = dbg.join("libdead_crate.rlib");
        std::fs::write(&orphan_top, b"orphan").unwrap();

        let probe = default_probe();
        let comp = default_compressor();
        let scan = scan_target(&t, probe.as_ref());
        let mut cfg = Config::default();
        cfg.gc.stale_toolchain_grace_days = 0;
        let ctx = ScanContext {
            scan: &scan,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now: SystemTime::now() + Duration::from_secs(10),
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
        };
        let plan = GcPass.plan(&ctx, &cfg);
        let orphans: Vec<&Path> = plan
            .actions
            .iter()
            .filter(|a| a.category() == ActionCategory::Orphan)
            .map(|a| a.primary_path())
            .collect();
        assert_eq!(orphans, vec![orphan_top.as_path()]);
    }

    #[test]
    fn legacy_v1_cleanup_only_when_mixed() {
        let tmp_v1 = tempfile::tempdir().unwrap();
        let t_v1 = tmp_v1.path().join("target");
        let dbg_v1 = t_v1.join("debug");
        std::fs::create_dir_all(dbg_v1.join("deps")).unwrap();
        std::fs::write(dbg_v1.join("deps").join("a.rlib"), b"a").unwrap();

        let probe = default_probe();
        let comp = default_compressor();
        let mut cfg = Config::default();
        cfg.gc.stale_toolchain_grace_days = 0;
        let now = SystemTime::now() + Duration::from_secs(10);

        let scan_v1 = scan_target(&t_v1, probe.as_ref());
        assert_eq!(scan_v1.profiles[0].layout, TargetLayout::V1);
        let ctx_v1 = ScanContext {
            scan: &scan_v1,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now,
            installed_rustc_ids: None,
            force_legacy: true,
            drop_old_rustc: false,
            with_dedup: false,
        };
        let plan_v1 = GcPass.plan(&ctx_v1, &cfg);
        assert!(plan_v1.actions.is_empty());

        // Add a v2 unit -> Mixed layout -> legacy deps should now be scheduled for removal
        write_v2_unit(&dbg_v1, "app", "1111111111111111", 100, "bin-app", false, &[]);
        let scan_mixed = scan_target(&t_v1, probe.as_ref());
        assert_eq!(scan_mixed.profiles[0].layout, TargetLayout::Mixed);
        let ctx_mixed = ScanContext {
            scan: &scan_mixed,
            ledger: None,
            probe: probe.as_ref(),
            compressor: comp.as_ref(),
            now,
            installed_rustc_ids: None,
            force_legacy: false,
            drop_old_rustc: false,
            with_dedup: false,
        };
        let plan_mixed = GcPass.plan(&ctx_mixed, &cfg);
        let legacy: Vec<&Path> = plan_mixed
            .actions
            .iter()
            .filter(|a| a.category() == ActionCategory::LegacyV1)
            .map(|a| a.primary_path())
            .collect();
        assert_eq!(legacy, vec![dbg_v1.join("deps").as_path()]);
    }

    #[test]
    fn unit_dir_from_artifact_path_handles_slashes_and_verbatim_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let dbg = tmp.path().join("target").join("debug");
        let unit = dbg.join("build").join("Tokio").join("1111111111111111");
        let art = unit.join("out").join("libtokio.rlib");
        std::fs::create_dir_all(art.parent().unwrap()).unwrap();
        std::fs::write(&art, b"rlib").unwrap();

        let slash_art = PathBuf::from(art.to_string_lossy().replace('\\', "/"));
        let resolved = unit_dir_from_artifact_path(&dbg, &slash_art).unwrap();
        assert_eq!(norm_path_key(&resolved), norm_path_key(&unit));

        #[cfg(windows)]
        {
            let verb_dbg = PathBuf::from(format!(r"\\?\{}", dbg.to_string_lossy()));
            let verb_art = PathBuf::from(format!(r"\\?\{}", art.to_string_lossy()));
            assert_eq!(norm_path_key(&verb_dbg), norm_path_key(&dbg));
            let res_verb = unit_dir_from_artifact_path(&dbg, &verb_art).unwrap();
            assert_eq!(norm_path_key(&res_verb), norm_path_key(&unit));
        }
    }

    #[test]
    fn bucket_ts_is_older_than_handles_negative_and_extreme_values() {
        let cutoff = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        assert!(bucket_ts_is_older_than(i64::MIN, cutoff));
        assert!(bucket_ts_is_older_than(-100, cutoff));
        assert!(bucket_ts_is_older_than(0, cutoff));
        assert!(bucket_ts_is_older_than(999, cutoff));
        assert!(!bucket_ts_is_older_than(1000, cutoff));
        assert!(!bucket_ts_is_older_than(i64::MAX, cutoff));
    }

    #[test]
    fn gc_apply_refuses_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("target");
        let dbg = t.join("debug");
        let real_dir = dbg.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let marker = real_dir.join("keep.txt");
        std::fs::write(&marker, b"keep").unwrap();

        let link = dbg.join("link");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real_dir, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&real_dir, &link).is_ok();
        if !linked {
            // Unprivileged Windows environment without Developer Mode cannot create symlinks.
            return;
        }

        let plan = PassPlan {
            name: "gc".to_string(),
            actions: vec![PlannedAction::RemoveDir {
                category: ActionCategory::LegacyV1,
                profile_id: "debug".to_string(),
                path: link.clone(),
                estimated_bytes: 0,
                reason: "test symlink".to_string(),
            }],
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
        let report = GcPass.apply(&plan, &apply_ctx);
        assert_eq!(report.actions_count, 0);
        assert!(report
            .skipped
            .iter()
            .any(|s| s.path == link && s.reason == "refusing to follow symlink"));
        assert!(marker.exists(), "symlink target must not be deleted");
    }
}
