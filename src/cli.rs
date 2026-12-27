use crate::config::{global_config_path, load_config, render_default_toml, resolve_target_dir};
use crate::model::{CompressionAlgo, Mode, PassPlan};
use crate::platform::is_terminal_stdin;
use crate::{plan_pipeline, run_auto_worker, run_pipeline, RunOptions};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const WRAPPER_SNIPPET: &str = "[build]\nrustc-wrapper = \"targone-wrap\"\n";

fn fmt_bytes(b: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let f = b as f64;
    if f >= GIB {
        format!("{:.2} GiB", f / GIB)
    } else if f >= MIB {
        format!("{:.2} MiB", f / MIB)
    } else if f >= KIB {
        format!("{:.1} KiB", f / KIB)
    } else {
        format!("{b} B")
    }
}

fn print_usage() {
    eprintln!(
        "targone - Config-driven Cargo target/ cleaner & WOF slimmer\n\
         \n\
         USAGE:\n\
           targone status [--target-dir <path>] [--config <path>] [--json]\n\
           targone clean  [--target-dir <path>] [--config <path>] [--dry-run] [--verbose] [--yes] [--quiet] [--force-legacy] [--drop-old-rustc] [--max-size-check <gb>] [--json]\n\
           targone slim   [--target-dir <path>] [--config <path>] [--dry-run] [--verbose] [--yes] [--quiet] [--algorithm <alg>] [--with-dedup] [--force-legacy] [--drop-old-rustc] [--max-size-check <gb>] [--json]\n\
           targone init   [--global] [--with-wrapper]\n\
           targone wrap   <rustc> [args...]"
    );
}

#[derive(Debug, Default, PartialEq)]
struct CommonFlags {
    target_dir: Option<PathBuf>,
    config: Option<PathBuf>,
    json: bool,
    dry_run: bool,
    verbose: bool,
    yes: bool,
    quiet: bool,
    force_legacy: bool,
    drop_old_rustc: bool,
    with_dedup: bool,
    algorithm: Option<CompressionAlgo>,
    max_size_check: Option<f64>,
    auto_worker: bool,
    global: bool,
    with_wrapper: bool,
}

fn normalize_args(mut args: Vec<String>) -> Vec<String> {
    if args.get(1).map(|s| s.as_str()) == Some("targone") {
        args.remove(1);
    }
    args
}

fn parse_flags(args: &[String]) -> Result<CommonFlags, String> {
    let mut f = CommonFlags::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--target-dir" => {
                i += 1;
                f.target_dir = Some(PathBuf::from(
                    args.get(i).ok_or("--target-dir requires a value")?,
                ));
            }
            "--config" => {
                i += 1;
                f.config = Some(PathBuf::from(
                    args.get(i).ok_or("--config requires a value")?,
                ));
            }
            "--algorithm" => {
                i += 1;
                let s = args.get(i).ok_or("--algorithm requires a value")?;
                f.algorithm = Some(s.parse()?);
            }
            "--max-size-check" => {
                i += 1;
                let s = args.get(i).ok_or("--max-size-check requires a value")?;
                let gb = s
                    .parse::<f64>()
                    .map_err(|_| format!("invalid gb value: {s}"))?;
                if !gb.is_finite() || gb < 0.0 {
                    return Err(format!(
                        "invalid --max-size-check value '{s}': must be a finite number >= 0"
                    ));
                }
                f.max_size_check = Some(gb);
            }
            "--json" => f.json = true,
            "--dry-run" => f.dry_run = true,
            "--verbose" => f.verbose = true,
            "--yes" | "-y" => f.yes = true,
            "--quiet" | "-q" => f.quiet = true,
            "--force-legacy" => f.force_legacy = true,
            "--drop-old-rustc" => f.drop_old_rustc = true,
            "--with-dedup" => f.with_dedup = true,
            "--auto-worker" => f.auto_worker = true,
            "--global" => f.global = true,
            "--with-wrapper" => f.with_wrapper = true,
            other => return Err(format!("unknown flag: {other}")),
        }
        i += 1;
    }
    Ok(f)
}

fn print_plans(plans: &[PassPlan], verbose: bool) {
    for p in plans {
        let cats = crate::model::summarize_categories(&p.actions);
        if cats.is_empty() && p.warnings.is_empty() && p.skipped.is_empty() {
            continue;
        }
        println!("[{}]", p.name);
        for w in &p.warnings {
            println!("  warning: {w}");
        }
        for c in cats {
            println!(
                "  {:<22} {:>6} items  {}",
                c.category.as_str(),
                c.count,
                fmt_bytes(c.estimated_bytes)
            );
        }
        if !p.skipped.is_empty() {
            println!("  skipped: {} items", p.skipped.len());
        }
        if verbose {
            for a in &p.actions {
                println!(
                    "    - [{}] {}",
                    a.category().as_str(),
                    a.primary_path().display()
                );
            }
        }
    }
}

fn build_status_json(
    target_dir: &Path,
    scan: &crate::scanner::TargetScan,
    caps: &crate::model::FsCapabilities,
    plans: &[PassPlan],
) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "target_dir": target_dir,
        "layout": scan.layout,
        "capabilities": caps,
        "snapshot": scan.snapshot,
        "profiles": scan.profiles.iter().map(|p| serde_json::json!({
            "profile_id": p.profile_id,
            "layout": p.layout,
            "v2_units": p.v2_units.len(),
            "legacy_items": p.legacy_items.len(),
            "incremental_dirs": p.incremental_dirs.len(),
        })).collect::<Vec<_>>(),
        "estimated_passes": plans,
    })
}

fn confirm_tty(plans: &[PassPlan]) -> bool {
    let total: usize = plans.iter().map(|p| p.actions.len()).sum();
    if total == 0 {
        return true;
    }
    print_plans(plans, false);
    print!("Proceed with {total} action(s)? [y/N]: ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn handle_init(flags: &CommonFlags, cwd: &Path) -> i32 {
    let dest = if flags.global {
        match global_config_path() {
            Some(p) => p,
            None => {
                eprintln!("error: could not resolve global config directory");
                return 1;
            }
        }
    } else {
        cwd.join("targone.toml")
    };
    if dest.symlink_metadata().is_ok() {
        eprintln!(
            "error: config already exists at {} (refusing to overwrite)",
            dest.display()
        );
        return 1;
    }
    if let Some(parent) = dest.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("error: {e}");
            return 1;
        }
    }
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&dest) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            eprintln!(
                "error: config already exists at {} (refusing to overwrite)",
                dest.display()
            );
            return 1;
        }
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if let Err(e) = file.write_all(render_default_toml().as_bytes()) {
        let _ = std::fs::remove_file(&dest);
        eprintln!("error: {e}");
        return 1;
    }
    println!("Created {}", dest.display());
    if flags.with_wrapper {
        println!("\nAdd this to .cargo/config.toml:\n\n{WRAPPER_SNIPPET}");
    }
    0
}

pub fn run_cli(raw_args: Vec<String>) -> i32 {
    let args = normalize_args(raw_args);
    let Some(cmd) = args.get(1).map(|s| s.as_str()) else {
        print_usage();
        return 1;
    };
    if cmd == "wrap" {
        return crate::wrapper::run(&args[2..]);
    }
    if matches!(cmd, "-h" | "--help" | "help") {
        print_usage();
        return 0;
    }
    if !matches!(cmd, "init" | "status" | "clean" | "slim") {
        eprintln!("error: unknown command '{cmd}'");
        print_usage();
        return 1;
    }

    let flags = match parse_flags(&args[2..]) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: {e}");
            print_usage();
            return 1;
        }
    };
    if flags.auto_worker && (matches!(cmd, "status" | "init") || flags.dry_run || flags.json) {
        eprintln!("error: --auto-worker cannot be combined with {cmd}, --dry-run, or --json");
        return 1;
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if cmd == "init" {
        return handle_init(&flags, &cwd);
    }

    let env_target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    let mut loaded = match load_config(
        &cwd,
        flags.config.as_deref(),
        flags.target_dir.as_deref(),
        None,
    ) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let target_dir = match resolve_target_dir(
        flags.target_dir.as_deref(),
        &cwd,
        env_target.as_deref(),
        loaded.workspace_root.as_deref(),
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if !target_dir.is_dir() {
        eprintln!(
            "error: target directory does not exist: {}",
            target_dir.display()
        );
        return 1;
    }
    if let Some(alg) = flags.algorithm {
        loaded.config.compress.algorithm = alg;
    }
    if flags.with_dedup {
        loaded.config.dedup.enabled = true;
    }

    let mode = match cmd {
        "status" => loaded.config.general.default_mode,
        "clean" => Mode::Clean,
        "slim" => Mode::Slim,
        other => {
            eprintln!("error: unknown command '{other}'");
            print_usage();
            return 1;
        }
    };

    if flags.auto_worker {
        return run_auto_worker(&target_dir, mode, &loaded.config);
    }

    if cmd == "status" {
        let opts = RunOptions {
            dry_run: true,
            force_legacy: flags.force_legacy,
            drop_old_rustc: flags.drop_old_rustc,
            with_dedup: flags.with_dedup,
            max_size_check_gb: None,
            low_priority: false,
        };
        let (scan, caps, plans) = plan_pipeline(&target_dir, Mode::Slim, &loaded.config, &opts);
        if flags.json {
            let val = build_status_json(&target_dir, &scan, &caps, &plans);
            println!("{}", serde_json::to_string_pretty(&val).unwrap());
        } else {
            println!(
                "Target: {} (layout: {:?}, fs: {})",
                target_dir.display(),
                scan.layout,
                caps.fs_name
            );
            println!(
                "  Apparent: {} ({} files) | Unique: {} ({} files) | On-disk: {} ({} compressed)",
                fmt_bytes(scan.snapshot.apparent_bytes),
                scan.snapshot.file_count,
                fmt_bytes(scan.snapshot.unique_logical_bytes),
                scan.snapshot.unique_file_count,
                fmt_bytes(scan.snapshot.allocated_bytes),
                scan.snapshot.compressed_file_count
            );
            print_plans(&plans, false);
        }
        return 0;
    }

    let opts = RunOptions {
        dry_run: flags.dry_run,
        force_legacy: flags.force_legacy,
        drop_old_rustc: flags.drop_old_rustc,
        with_dedup: flags.with_dedup,
        max_size_check_gb: flags.max_size_check,
        low_priority: false,
    };

    if !flags.dry_run && !flags.yes && !flags.quiet && !flags.json && is_terminal_stdin() {
        let (_, _, plans) = plan_pipeline(&target_dir, mode, &loaded.config, &opts);
        if !confirm_tty(&plans) {
            println!("Aborted.");
            return 0;
        }
    }

    if flags.dry_run && !flags.json {
        let (scan, caps, plans) = plan_pipeline(&target_dir, mode, &loaded.config, &opts);
        println!(
            "[dry-run] Target: {} (mode: {:?}, layout: {:?}, fs: {})",
            target_dir.display(),
            mode,
            scan.layout,
            caps.fs_name
        );
        print_plans(&plans, flags.verbose);
        return 0;
    }

    let report = run_pipeline(&target_dir, mode, &loaded.config, &opts);
    if flags.json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else if !flags.quiet {
        println!(
            "Done ({:?}) in {} ms: allocated {} -> {} (reclaimed {})",
            mode,
            report.elapsed_ms,
            fmt_bytes(report.before.allocated_bytes),
            fmt_bytes(report.after.allocated_bytes),
            fmt_bytes(report.reclaimed_bytes)
        );
        for p in &report.passes {
            if p.actions_count > 0 || !p.skipped.is_empty() || !p.warnings.is_empty() {
                println!(
                    "  [{}] actions={}, reclaimed={}, skipped={}, elapsed={}ms",
                    p.name,
                    p.actions_count,
                    fmt_bytes(p.reclaimed_bytes),
                    p.skipped.len(),
                    p.elapsed_ms
                );
                for w in &p.warnings {
                    println!("    warning: {w}");
                }
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn parse_flags_valid_values() {
        let f = parse_flags(&s(&[
            "--target-dir",
            "out/target",
            "--config",
            "custom.toml",
            "--algorithm",
            "xpress16k",
            "--max-size-check",
            "2.5",
            "--json",
            "--dry-run",
            "--verbose",
            "-y",
            "-q",
            "--force-legacy",
            "--drop-old-rustc",
            "--with-dedup",
            "--auto-worker",
            "--global",
            "--with-wrapper",
        ]))
        .unwrap();
        assert_eq!(f.target_dir, Some(PathBuf::from("out/target")));
        assert_eq!(f.config, Some(PathBuf::from("custom.toml")));
        assert_eq!(f.algorithm, Some(CompressionAlgo::Xpress16k));
        assert_eq!(f.max_size_check, Some(2.5));
        assert!(f.json);
        assert!(f.dry_run);
        assert!(f.verbose);
        assert!(f.yes);
        assert!(f.quiet);
        assert!(f.force_legacy);
        assert!(f.drop_old_rustc);
        assert!(f.with_dedup);
        assert!(f.auto_worker);
        assert!(f.global);
        assert!(f.with_wrapper);
    }

    #[test]
    fn parse_flags_rejects_invalid_values() {
        for bad in ["-1", "NaN", "inf", "-inf", "abc"] {
            assert!(
                parse_flags(&s(&["--max-size-check", bad])).is_err(),
                "expected error for --max-size-check {bad}"
            );
        }
        assert!(parse_flags(&s(&["--algorithm", "zstd"])).is_err());
        assert!(parse_flags(&s(&["--unknown"])).is_err());
        assert!(parse_flags(&s(&["--target-dir"])).is_err());
        assert!(parse_flags(&s(&["--config"])).is_err());
        assert!(parse_flags(&s(&["--algorithm"])).is_err());
        assert!(parse_flags(&s(&["--max-size-check"])).is_err());
    }

    #[test]
    fn normalize_args_strips_cargo_targone_subcommand() {
        assert_eq!(
            normalize_args(s(&["cargo-targone", "targone", "status", "--json"])),
            s(&["cargo-targone", "status", "--json"])
        );
        assert_eq!(
            normalize_args(s(&["targone", "status", "--json"])),
            s(&["targone", "status", "--json"])
        );
        assert_eq!(normalize_args(s(&["targone"])), s(&["targone"]));
        assert_eq!(
            normalize_args(s(&["targone", "targone"])),
            s(&["targone"])
        );
    }

    #[test]
    fn run_cli_rejects_unknown_command_before_config_resolution() {
        assert_eq!(run_cli(s(&["targone", "bogus"])), 1);
    }

    #[test]
    fn run_cli_rejects_invalid_max_size_check_with_exit_1() {
        assert_eq!(
            run_cli(s(&["targone", "clean", "--max-size-check", "-1"])),
            1
        );
        assert_eq!(
            run_cli(s(&["targone", "clean", "--max-size-check", "NaN"])),
            1
        );
    }

    #[test]
    fn handle_init_creates_default_config_and_refuses_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("targone.toml");
        let flags = CommonFlags::default();

        assert_eq!(handle_init(&flags, tmp.path()), 0);
        assert_eq!(
            std::fs::read_to_string(&cfg_path).unwrap(),
            render_default_toml()
        );

        std::fs::write(&cfg_path, "# custom\n").unwrap();
        assert_eq!(handle_init(&flags, tmp.path()), 1);
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), "# custom\n");
    }

    #[test]
    fn run_cli_rejects_incompatible_auto_worker_flags() {
        assert_eq!(run_cli(s(&["targone", "status", "--auto-worker"])), 1);
        assert_eq!(run_cli(s(&["targone", "init", "--auto-worker"])), 1);
        assert_eq!(
            run_cli(s(&["targone", "clean", "--dry-run", "--auto-worker"])),
            1
        );
        assert_eq!(
            run_cli(s(&["targone", "slim", "--json", "--auto-worker"])),
            1
        );
    }

    #[test]
    fn status_json_and_slim_dry_run_json_have_schema_version_one_and_zero_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let deps = target.join("debug").join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(deps.join("dummy.rlib"), b"hello").unwrap();

        let target_str = target.to_string_lossy().to_string();
        assert_eq!(
            run_cli(s(&["targone", "status", "--target-dir", &target_str, "--json"])),
            0
        );
        let (scan, caps, plans) = plan_pipeline(
            &target,
            Mode::Slim,
            &crate::config::Config::default(),
            &RunOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        let status_val = build_status_json(&target, &scan, &caps, &plans);
        assert_eq!(status_val["schema_version"], 1);

        assert_eq!(
            run_cli(s(&[
                "targone",
                "slim",
                "--target-dir",
                &target_str,
                "--dry-run",
                "--json"
            ])),
            0
        );
        let rep = run_pipeline(
            &target,
            Mode::Slim,
            &crate::config::Config::default(),
            &RunOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        let slim_val = serde_json::to_value(&rep).unwrap();
        assert_eq!(slim_val["schema_version"], 1);
        assert_eq!(slim_val["dry_run"], true);

        assert!(!target.join(".targone").exists());
        for lock_name in crate::lock::CARGO_LOCK_FILES {
            assert!(!target.join("debug").join(lock_name).exists());
        }
    }
}
