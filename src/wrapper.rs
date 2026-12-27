use crate::config::load_config;
use crate::ledger::{
    append_entry, now_unix_secs, read_last_auto_run, resolve_rustc_id_cached, LedgerEntry,
};
use crate::lock::WorkerLockGuard;
use crate::model::Mode;
use crate::passes::norm_path_key;
use crate::platform::configure_detached;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedRustcArgs {
    pub is_probe: bool,
    pub out_dir: Option<PathBuf>,
    pub crate_name: Option<String>,
    pub crate_types: Vec<String>,
    pub is_test: bool,
    pub incremental_dir: Option<PathBuf>,
    pub extern_paths: Vec<PathBuf>,
    pub link_search_paths: Vec<PathBuf>,
}

fn strip_link_search_kind(v: &str) -> &str {
    match v.split_once('=') {
        Some((kind, rest))
            if matches!(kind, "dependency" | "crate" | "native" | "framework" | "all") =>
        {
            rest
        }
        _ => v,
    }
}

pub fn parse_rustc_args(args: &[String]) -> ParsedRustcArgs {
    let mut parsed = ParsedRustcArgs::default();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-vV" | "-V" | "--version" | "--help" | "-h" => {
                parsed.is_probe = true;
            }
            "--print" => {
                parsed.is_probe = true;
                i += 1;
            }
            "-" => {
                parsed.is_probe = true;
            }
            "--test" => parsed.is_test = true,
            "--out-dir" => {
                if let Some(v) = args.get(i + 1) {
                    parsed.out_dir = Some(PathBuf::from(v));
                    i += 1;
                }
            }
            "--crate-name" => {
                if let Some(v) = args.get(i + 1) {
                    parsed.crate_name = Some(v.clone());
                    i += 1;
                }
            }
            "--crate-type" => {
                if let Some(v) = args.get(i + 1) {
                    parsed.crate_types.push(v.clone());
                    i += 1;
                }
            }
            "--extern" => {
                if let Some(v) = args.get(i + 1) {
                    if let Some((_, p)) = v.split_once('=') {
                        parsed.extern_paths.push(PathBuf::from(p));
                    }
                    i += 1;
                }
            }
            "-L" => {
                if let Some(v) = args.get(i + 1) {
                    parsed
                        .link_search_paths
                        .push(PathBuf::from(strip_link_search_kind(v)));
                    i += 1;
                }
            }
            "-C" => {
                if let Some(v) = args.get(i + 1) {
                    if let Some(inc) = v.strip_prefix("incremental=") {
                        parsed.incremental_dir = Some(PathBuf::from(inc));
                    }
                    i += 1;
                }
            }
            s if s.starts_with("--print=") => parsed.is_probe = true,
            s if s.starts_with("--out-dir=") => {
                parsed.out_dir = Some(PathBuf::from(&s["--out-dir=".len()..]));
            }
            s if s.starts_with("--crate-name=") => {
                parsed.crate_name = Some(s["--crate-name=".len()..].to_string());
            }
            s if s.starts_with("--crate-type=") => {
                parsed
                    .crate_types
                    .push(s["--crate-type=".len()..].to_string());
            }
            s if s.starts_with("--extern=") => {
                if let Some((_, p)) = s["--extern=".len()..].split_once('=') {
                    parsed.extern_paths.push(PathBuf::from(p));
                }
            }
            s if s.starts_with("-L") && s.len() > 2 => {
                parsed
                    .link_search_paths
                    .push(PathBuf::from(strip_link_search_kind(&s[2..])));
            }
            s if s.starts_with("-Cincremental=") => {
                parsed.incremental_dir = Some(PathBuf::from(&s["-Cincremental=".len()..]));
            }
            _ => {}
        }
        i += 1;
    }
    parsed
}

fn looks_like_target_root(target_root: &Path) -> bool {
    target_root.join(".rustc_info.json").is_file()
        || target_root.join("CACHEDIR.TAG").is_file()
        || target_root
            .file_name()
            .map(|n| n == "target")
            .unwrap_or(false)
}

/// Infers `(target_dir, profile_id, unit_dir)` from `--out-dir`.
/// Handles v2 (`.../target/<profile>/build/<pkg>/<uid>/out`) and v1 (`.../target/<profile>/deps`).
pub fn infer_target_and_profile(out_dir: &Path) -> Option<(PathBuf, String, Option<PathBuf>)> {
    let parts: Vec<&std::ffi::OsStr> = out_dir.iter().collect();
    let names: Vec<String> = parts
        .iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();

    // v2: .../<target>/<profile...>/build/<pkg>/<uid>/out
    if names.len() >= 6 && names[names.len() - 1] == "out" {
        if let Some(build_idx) = names.iter().rposition(|n| n == "build") {
            if build_idx + 3 == names.len() - 1 {
                let unit_dir = out_dir.parent().map(Path::to_path_buf);
                for cand_depth in [1usize, 2usize] {
                    if build_idx >= cand_depth + 1 {
                        let target_idx = build_idx - cand_depth - 1;
                        let target_root: PathBuf = parts[..=target_idx].iter().collect();
                        if looks_like_target_root(&target_root) {
                            let profile_id = names[target_idx + 1..build_idx].join("/");
                            return Some((target_root, profile_id, unit_dir));
                        }
                    }
                }
            }
        }
    }
    // v1 fallback: .../<target>/<profile...>/deps
    if names.len() >= 3 && names[names.len() - 1] == "deps" {
        let deps_idx = names.len() - 1;
        for cand_depth in [1usize, 2usize] {
            if deps_idx >= cand_depth + 1 {
                let target_idx = deps_idx - cand_depth - 1;
                let target_root: PathBuf = parts[..=target_idx].iter().collect();
                if looks_like_target_root(&target_root) {
                    let profile_id = names[target_idx + 1..deps_idx].join("/");
                    return Some((target_root, profile_id, None));
                }
            }
        }
    }
    None
}

fn classify_target_kind(parsed: &ParsedRustcArgs) -> String {
    if parsed.is_test {
        return "lib-test".to_string();
    }
    if parsed.crate_name.as_deref() == Some("build_script_build") {
        return "build-script-build".to_string();
    }
    if parsed.crate_types.iter().any(|t| t == "proc-macro") {
        return "proc-macro".to_string();
    }
    if parsed.crate_types.iter().any(|t| t == "bin") {
        return "bin".to_string();
    }
    if let Some(first) = parsed.crate_types.first() {
        first.clone()
    } else {
        "lib".to_string()
    }
}

fn is_path_inside_target(path: &Path, target_dir: &Path) -> bool {
    let norm_path = norm_path_key(path);
    let norm_target = norm_path_key(target_dir);
    Path::new(&norm_path).starts_with(Path::new(&norm_target))
}

fn default_cargo_home() -> Option<PathBuf> {
    if let Some(ch) = std::env::var_os("CARGO_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(ch));
    }
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".cargo"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".cargo"))
    }
}

fn debug_log(msg: &str) {
    if std::env::var_os("TARGONE_DEBUG").is_some_and(|v| !v.is_empty() && v != "0") {
        eprintln!("[targone-wrap] {msg}");
    }
}

fn sibling_targone_bin() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let name = if cfg!(windows) {
                "targone.exe"
            } else {
                "targone"
            };
            let cand = dir.join(name);
            if cand.is_file() {
                return cand;
            }
        }
    }
    PathBuf::from(if cfg!(windows) {
        "targone.exe"
    } else {
        "targone"
    })
}

fn record_and_maybe_spawn(rustc: &Path, parsed: &ParsedRustcArgs) -> Result<(), String> {
    let Some(ref out_dir) = parsed.out_dir else {
        return Ok(());
    };
    let Some((target_dir, profile_id, unit_dir)) = infer_target_and_profile(out_dir) else {
        return Ok(());
    };
    let cargo_home = default_cargo_home();
    let rustup_tc = std::env::var("RUSTUP_TOOLCHAIN").unwrap_or_default();
    let rustc_id = resolve_rustc_id_cached(&target_dir, rustc, cargo_home.as_deref(), &rustup_tc)
        .map_err(|e| format!("resolve_rustc_id: {e}"))?;

    let pkg_name = std::env::var("CARGO_PKG_NAME")
        .ok()
        .or_else(|| {
            unit_dir
                .as_ref()
                .and_then(|u| u.parent())
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| "unknown".to_string());
    let crate_name = parsed
        .crate_name
        .clone()
        .unwrap_or_else(|| pkg_name.replace('-', "_"));
    let is_primary = std::env::var_os("CARGO_PRIMARY_PACKAGE").is_some();

    let mut extra_live_dirs: Vec<PathBuf> = parsed
        .link_search_paths
        .iter()
        .filter(|p| is_path_inside_target(p, &target_dir))
        .cloned()
        .collect();
    if let Some(env_out) = std::env::var_os("OUT_DIR").map(PathBuf::from) {
        if is_path_inside_target(&env_out, &target_dir) {
            extra_live_dirs.push(env_out);
        }
    }

    let entry = LedgerEntry {
        ts: now_unix_secs(),
        rustc_id,
        profile_id,
        unit_dir,
        pkg_name,
        crate_name,
        target_kind: classify_target_kind(parsed),
        is_primary,
        incremental_dir: parsed.incremental_dir.clone(),
        extern_paths: parsed.extern_paths.clone(),
        extra_live_dirs,
    };
    append_entry(&target_dir, &entry).map_err(|e| format!("append_entry: {e}"))?;

    // Check auto-trigger read-only (never write last-auto-run from wrapper!)
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let loaded = match load_config(&cwd, None, Some(&target_dir), None) {
        Ok(l) => l,
        Err(e) => {
            debug_log(&format!("load_config: {e}"));
            return Ok(());
        }
    };
    if !loaded.config.auto.enabled {
        return Ok(());
    }
    let now = now_unix_secs();
    if let Some(last) = read_last_auto_run(&target_dir) {
        if now.saturating_sub(last) < loaded.config.auto.min_interval_secs as i64 {
            return Ok(());
        }
    }
    if WorkerLockGuard::is_held_readonly(&target_dir) {
        return Ok(());
    }
    let sub = match loaded.config.auto.mode {
        Mode::Clean => "clean",
        Mode::Slim => "slim",
    };
    let mut cmd = Command::new(sibling_targone_bin());
    cmd.arg(sub)
        .arg("--target-dir")
        .arg(&target_dir)
        .arg("--auto-worker")
        .arg("--quiet");
    configure_detached(&mut cmd);
    if let Err(e) = cmd.spawn() {
        debug_log(&format!("spawn worker failed: {e}"));
    }
    Ok(())
}

pub fn run(args: &[String]) -> i32 {
    let Some(rustc) = args.first() else {
        eprintln!("targone-wrap: missing <rustc> argument");
        return 1;
    };
    let rustc_args = &args[1..];
    let parsed = parse_rustc_args(rustc_args);

    let status = match Command::new(rustc).args(rustc_args).status() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("targone-wrap: failed to exec {rustc}: {e}");
            return 1;
        }
    };
    let code = status.code().unwrap_or(1);
    if code == 0 && !parsed.is_probe {
        if let Err(e) = record_and_maybe_spawn(Path::new(rustc), &parsed) {
            debug_log(&e);
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_probe_invocations() {
        assert!(parse_rustc_args(&["-vV".into()]).is_probe);
        assert!(parse_rustc_args(&["-V".into()]).is_probe);
        assert!(parse_rustc_args(&["--version".into()]).is_probe);
        assert!(parse_rustc_args(&["--help".into()]).is_probe);
        assert!(parse_rustc_args(&["-h".into()]).is_probe);
        assert!(parse_rustc_args(&["--print".into(), "cfg".into()]).is_probe);
        assert!(parse_rustc_args(&["--print=file-names".into()]).is_probe);
        assert!(parse_rustc_args(&["-".into(), "--crate-name".into(), "___".into()]).is_probe);
        assert!(
            !parse_rustc_args(&["src/main.rs".into(), "--crate-name".into(), "app".into()])
                .is_probe
        );
    }

    #[test]
    fn parses_extern_incremental_out_dir_and_link_paths() {
        let args: Vec<String> = vec![
            "--crate-name=app",
            "--crate-type",
            "bin",
            "--out-dir=D:\\ws\\target\\debug\\build\\app\\1234\\out",
            "-Cincremental=D:\\ws\\target\\debug\\incremental\\app-xyz",
            "--extern",
            "alloc",
            "--extern",
            "tokio=D:\\ws\\target\\debug\\build\\tokio\\9999\\out\\libtokio-9999.rlib",
            "--extern=serde=D:\\ws\\target\\debug\\build\\serde\\8888\\out\\libserde-8888.rlib",
            "--extern=bare_mod",
            "-L",
            "dependency=D:\\ws\\target\\debug\\deps",
            "-Lnative=D:\\ws\\target\\debug\\build\\ring\\7777\\out",
            "-Ldependency=D:\\ws\\target\\debug\\build\\foo\\6666\\out",
            "-LD:\\ws\\target\\debug\\native",
            "src/main.rs",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let p = parse_rustc_args(&args);
        assert!(!p.is_probe);
        assert_eq!(p.crate_name.as_deref(), Some("app"));
        assert_eq!(p.crate_types, vec!["bin"]);
        assert_eq!(
            p.out_dir,
            Some(PathBuf::from(r"D:\ws\target\debug\build\app\1234\out"))
        );
        assert_eq!(
            p.incremental_dir,
            Some(PathBuf::from(r"D:\ws\target\debug\incremental\app-xyz"))
        );
        assert_eq!(
            p.extern_paths,
            vec![
                PathBuf::from(r"D:\ws\target\debug\build\tokio\9999\out\libtokio-9999.rlib"),
                PathBuf::from(r"D:\ws\target\debug\build\serde\8888\out\libserde-8888.rlib"),
            ]
        );
        assert_eq!(
            p.link_search_paths,
            vec![
                PathBuf::from(r"D:\ws\target\debug\deps"),
                PathBuf::from(r"D:\ws\target\debug\build\ring\7777\out"),
                PathBuf::from(r"D:\ws\target\debug\build\foo\6666\out"),
                PathBuf::from(r"D:\ws\target\debug\native"),
            ]
        );
    }

    #[test]
    fn infers_v2_target_and_depth2_profile() {
        let p = Path::new(r"D:\ws\target\wasm32-unknown-unknown\release\build\foo\abc123\out");
        let (target, profile, unit) = infer_target_and_profile(p).unwrap();
        assert_eq!(target, Path::new(r"D:\ws\target"));
        assert_eq!(profile, "wasm32-unknown-unknown/release");
        assert_eq!(
            unit.as_deref(),
            Some(Path::new(
                r"D:\ws\target\wasm32-unknown-unknown\release\build\foo\abc123"
            ))
        );

        let v2_depth1 = Path::new(r"D:\ws\target\debug\build\foo\abc123\out");
        let (t1, prof1, u1) = infer_target_and_profile(v2_depth1).unwrap();
        assert_eq!(t1, Path::new(r"D:\ws\target"));
        assert_eq!(prof1, "debug");
        assert_eq!(
            u1.as_deref(),
            Some(Path::new(r"D:\ws\target\debug\build\foo\abc123"))
        );

        let v1_depth1 = Path::new(r"D:\ws\target\debug\deps");
        let (tv1, pv1, uv1) = infer_target_and_profile(v1_depth1).unwrap();
        assert_eq!(tv1, Path::new(r"D:\ws\target"));
        assert_eq!(pv1, "debug");
        assert_eq!(uv1, None);

        let v1_depth2 = Path::new(r"D:\ws\target\x86_64-unknown-linux-gnu\release\deps");
        let (tv2, pv2, uv2) = infer_target_and_profile(v1_depth2).unwrap();
        assert_eq!(tv2, Path::new(r"D:\ws\target"));
        assert_eq!(pv2, "x86_64-unknown-linux-gnu/release");
        assert_eq!(uv2, None);

        assert_eq!(infer_target_and_profile(Path::new(r"D:\ws\random\out")), None);
        assert_eq!(
            infer_target_and_profile(Path::new(r"D:\ws\not_target\debug\deps")),
            None
        );
    }

    #[test]
    fn classifies_target_kind() {
        let mut p = ParsedRustcArgs::default();
        assert_eq!(classify_target_kind(&p), "lib");

        p.crate_types = vec!["bin".into()];
        assert_eq!(classify_target_kind(&p), "bin");

        p.crate_types = vec!["proc-macro".into()];
        assert_eq!(classify_target_kind(&p), "proc-macro");

        p.crate_name = Some("build_script_build".into());
        p.crate_types = vec!["bin".into()];
        assert_eq!(classify_target_kind(&p), "build-script-build");

        p.is_test = true;
        assert_eq!(classify_target_kind(&p), "lib-test");
    }

    #[test]
    fn is_path_inside_target_handles_slash_variants_and_rejects_sibling_prefix() {
        assert!(is_path_inside_target(
            Path::new(r"D:\ws\target\debug\deps"),
            Path::new("D:/ws/target")
        ));
        assert!(is_path_inside_target(
            Path::new("D:/ws/target/debug/build/foo/123/out"),
            Path::new(r"D:\ws\target")
        ));
        assert!(!is_path_inside_target(
            Path::new(r"D:\ws\target2\debug\deps"),
            Path::new("D:/ws/target")
        ));
        assert!(!is_path_inside_target(
            Path::new("D:/ws/target2/debug/deps"),
            Path::new(r"D:\ws\target")
        ));
        #[cfg(windows)]
        {
            assert!(is_path_inside_target(
                Path::new(r"\\?\d:\WS\target\debug\deps"),
                Path::new("D:/ws/target/")
            ));
        }
    }
}
