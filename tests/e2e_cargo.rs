use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn targone_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_targone"))
}

fn targone_wrap_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_targone-wrap"))
}

fn cargo_command(ws: &Path) -> Command {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(ws);
    if let Some(rustc) = std::env::var_os("RUSTC") {
        cmd.env("RUSTC", rustc);
    }
    cmd
}

fn create_fixture_workspace(root: &Path) {
    std::fs::create_dir_all(root.join("mylib").join("src")).unwrap();
    std::fs::create_dir_all(root.join("app").join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mylib\", \"app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("mylib").join("Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("mylib").join("src").join("lib.rs"),
        "pub fn greeting() -> &'static str { \"hello-targone\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app").join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nmylib = { path = \"../mylib\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app").join("src").join("main.rs"),
        "fn main() { println!(\"{}\", mylib::greeting()); }\n",
    )
    .unwrap();
}

fn run_cargo_build(ws: &Path, wrapper: Option<&Path>) -> (String, Duration) {
    let mut cmd = cargo_command(ws);
    cmd.args(["build", "--offline"]);
    if let Some(w) = wrapper {
        cmd.env("RUSTC_WRAPPER", w);
    } else {
        cmd.env_remove("RUSTC_WRAPPER");
    }
    let start = Instant::now();
    let out = cmd.output().unwrap();
    let elapsed = start.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "cargo build failed:\n{stderr}");
    (stderr, elapsed)
}

#[test]
fn clean_and_slim_preserve_zero_rebuild_and_incremental_edits() {
    let tmp = tempfile::tempdir().unwrap();
    create_fixture_workspace(tmp.path());
    let target = tmp.path().join("target");
    let targone = targone_bin();

    let _ = run_cargo_build(tmp.path(), None);

    // dry-run creates zero .targone dir
    let dry = Command::new(&targone)
        .args(["clean", "--target-dir"])
        .arg(&target)
        .arg("--dry-run")
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(!target.join(".targone").exists());

    // clean -> rebuild must compile 0 crates
    let cln = Command::new(&targone)
        .args(["clean", "--target-dir"])
        .arg(&target)
        .arg("--yes")
        .output()
        .unwrap();
    assert!(
        cln.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&cln.stderr)
    );
    let (re1, _) = run_cargo_build(tmp.path(), None);
    assert!(
        !re1.contains("Compiling "),
        "unexpected rebuild after clean:\n{re1}"
    );

    // slim -> rebuild must compile 0 crates
    let slim = Command::new(&targone)
        .args(["slim", "--target-dir"])
        .arg(&target)
        .arg("--yes")
        .output()
        .unwrap();
    assert!(
        slim.status.success(),
        "slim failed: {}",
        String::from_utf8_lossy(&slim.stderr)
    );
    let (re2, _) = run_cargo_build(tmp.path(), None);
    assert!(
        !re2.contains("Compiling "),
        "unexpected rebuild after slim:\n{re2}"
    );
    let exe = target
        .join("debug")
        .join(if cfg!(windows) { "app.exe" } else { "app" });
    let run1 = Command::new(&exe).output().unwrap();
    assert!(run1.status.success());
    assert_eq!(
        String::from_utf8_lossy(&run1.stdout).trim(),
        "hello-targone"
    );

    // Edit one line -> incremental rebuild works and output updates
    std::fs::write(
        tmp.path().join("app").join("src").join("main.rs"),
        "fn main() { println!(\"{}-v2\", mylib::greeting()); }\n",
    )
    .unwrap();
    let _ = run_cargo_build(tmp.path(), None);
    let run = Command::new(&exe).output().unwrap();
    assert!(run.status.success());
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        "hello-targone-v2"
    );
}

#[test]
fn wrapper_records_ledger_does_not_hang_and_preserves_cache() {
    let tmp = tempfile::tempdir().unwrap();
    create_fixture_workspace(tmp.path());
    std::fs::write(
        tmp.path().join("targone.toml"),
        "[auto]\nenabled = true\nmode = \"clean\"\nmax_size_gb = 0.0\nmin_interval_secs = 0\nlock_wait_secs = 5\n",
    )
    .unwrap();
    let target = tmp.path().join("target");
    let wrap = targone_wrap_bin();
    let targone = targone_bin();

    let (_, cold_wrapped) = run_cargo_build(tmp.path(), Some(&wrap));
    assert!(
        cold_wrapped < Duration::from_secs(30),
        "wrapper appears to have hung: {cold_wrapped:?}"
    );

    let ledger_text =
        std::fs::read_to_string(target.join(".targone").join("ledger.jsonl")).unwrap();
    let entries: Vec<targone::ledger::LedgerEntry> = ledger_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid ledger JSONL line"))
        .collect();
    assert!(!entries.is_empty(), "expected non-empty ledger entries");
    for entry in &entries {
        assert!(
            !entry.rustc_id.trim().is_empty(),
            "expected non-empty rustc_id in ledger entry: {entry:?}"
        );
        assert!(
            entry
                .unit_dir
                .as_ref()
                .map(|p| !p.as_os_str().is_empty())
                .unwrap_or(false),
            "expected non-empty unit_dir in ledger entry: {entry:?}"
        );
    }
    assert!(
        entries.iter().any(|e| e.pkg_name == "mylib"),
        "expected mylib in ledger"
    );
    assert!(
        entries.iter().any(|e| e.pkg_name == "app"),
        "expected app in ledger"
    );
    assert!(
        entries.iter().any(|e| !e.extern_paths.is_empty()),
        "expected non-empty extern_paths in ledger"
    );

    let cln = Command::new(&targone)
        .args(["clean", "--target-dir"])
        .arg(&target)
        .arg("--yes")
        .output()
        .unwrap();
    assert!(
        cln.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&cln.stderr)
    );
    let (re, _) = run_cargo_build(tmp.path(), Some(&wrap));
    assert!(
        !re.contains("Compiling "),
        "unexpected rebuild after wrapped clean:\n{re}"
    );
}

#[test]
fn concurrent_cargo_lock_causes_targone_to_skip_profile() {
    let tmp = tempfile::tempdir().unwrap();
    create_fixture_workspace(tmp.path());
    let target = tmp.path().join("target");
    let targone = targone_bin();
    let _ = run_cargo_build(tmp.path(), None);

    // Hold .cargo-build-lock exclusively
    let lock_path = target.join("debug").join(".cargo-build-lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    lock_file.try_lock().unwrap();

    let out = Command::new(&targone)
        .args(["clean", "--target-dir"])
        .arg(&target)
        .args(["--yes", "--json"])
        .output()
        .unwrap();
    drop(lock_file);
    assert!(
        out.status.success(),
        "clean --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(
        json.contains("profile locked by active Cargo build"),
        "expected lock skip in JSON:\n{json}"
    );
}

#[test]
fn auto_worker_does_not_write_cooldown_when_lock_times_out() {
    let tmp = tempfile::tempdir().unwrap();
    create_fixture_workspace(tmp.path());
    std::fs::write(
        tmp.path().join("targone.toml"),
        "[auto]\nenabled = true\nmode = \"clean\"\nmax_size_gb = 0.0\nmin_interval_secs = 3600\nlock_wait_secs = 1\n",
    )
    .unwrap();
    let target = tmp.path().join("target");
    let targone = targone_bin();
    let _ = run_cargo_build(tmp.path(), None);

    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(target.join("debug").join(".cargo-build-lock"))
        .unwrap();
    lock_file.try_lock().unwrap();

    let out = Command::new(&targone)
        .current_dir(tmp.path())
        .args(["clean", "--target-dir"])
        .arg(&target)
        .args(["--auto-worker", "--quiet"])
        .output()
        .unwrap();
    drop(lock_file);
    assert!(
        out.status.success(),
        "auto-worker failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !target.join(".targone").join("last-auto-run").exists(),
        "last-auto-run must NOT be written when lock wait times out"
    );
}

#[test]
fn live_cargo_build_script_lock_blocks_targone() {
    let tmp = tempfile::tempdir().unwrap();
    create_fixture_workspace(tmp.path());
    std::fs::write(
        tmp.path().join("mylib").join("build.rs"),
        "fn main() {\n\
         \tlet marker = std::path::PathBuf::from(std::env::var_os(\"CARGO_MANIFEST_DIR\").unwrap()).join(\"build-rs-sleeping\");\n\
         \tlet _ = std::fs::write(marker, b\"1\");\n\
         \tstd::thread::sleep(std::time::Duration::from_secs(3));\n\
         }\n",
    )
    .unwrap();

    let target = tmp.path().join("target");
    let lock_path = target.join("debug").join(".cargo-build-lock");
    let marker_path = tmp.path().join("mylib").join("build-rs-sleeping");
    let targone = targone_bin();

    let mut cmd = cargo_command(tmp.path());
    cmd.args(["build", "--offline"]).env_remove("RUSTC_WRAPPER");
    let mut child = cmd.spawn().unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if lock_path.exists() && marker_path.exists() {
            break;
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!("cargo exited unexpectedly before build.rs sleep: {status}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        lock_path.exists(),
        "expected {} to exist during live cargo build",
        lock_path.display()
    );
    assert!(
        marker_path.exists(),
        "expected {} to exist during live cargo build",
        marker_path.display()
    );

    let out = Command::new(&targone)
        .args(["clean", "--target-dir"])
        .arg(&target)
        .args(["--yes", "--json"])
        .output()
        .unwrap();

    let cargo_status = child.wait().unwrap();
    assert!(cargo_status.success(), "live cargo build failed: {cargo_status}");
    assert!(
        out.status.success(),
        "targone clean --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(
        json.contains("profile locked by active Cargo build"),
        "expected live Cargo lock skip in JSON:\n{json}"
    );
}
