use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// Sorted alphabetically to guarantee deadlock-free acquisition across Cargo 1.95 and 1.100+.
pub const CARGO_LOCK_FILES: [&str; 3] = [
    ".cargo-artifact-lock",
    ".cargo-build-lock",
    ".cargo-lock",
];

#[derive(Debug)]
pub struct ProfileLockGuard {
    _handles: Vec<File>,
}

impl ProfileLockGuard {
    /// Creates (if absent) and acquires all three Cargo lock files non-blockingly.
    /// Returns an `Err` if `profile_dir` does not exist or cannot be opened.
    /// NEVER call this during `--dry-run` or `status`.
    pub fn try_acquire(profile_dir: &Path) -> io::Result<Option<Self>> {
        let mut handles = Vec::with_capacity(CARGO_LOCK_FILES.len());
        for name in CARGO_LOCK_FILES {
            let path = profile_dir.join(name);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)?;
            match file.try_lock() {
                Ok(()) => handles.push(file),
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(Some(Self { _handles: handles }))
    }
}

#[derive(Debug)]
pub struct IncrementalLockGuard {
    pub locked_paths: Vec<PathBuf>,
    _handles: Vec<File>,
}

impl IncrementalLockGuard {
    /// Attempts to lock every existing regular `s-*.lock` file inside an incremental crate dir.
    /// Returns `Ok(None)` if any lock is held by a running rustc / rust-analyzer.
    /// Returns an `Err` if `inc_crate_dir` does not exist or cannot be read.
    /// Symlinks and entries that vanish during scanning are skipped.
    pub fn try_acquire(inc_crate_dir: &Path) -> io::Result<Option<Self>> {
        let mut candidates = Vec::new();
        for entry in std::fs::read_dir(inc_crate_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("s-")
                && s.ends_with(".lock")
                && entry.file_type().map(|t| t.is_file()).unwrap_or(false)
            {
                candidates.push(entry.path());
            }
        }
        candidates.sort();
        let mut locked_paths = Vec::with_capacity(candidates.len());
        let mut handles = Vec::with_capacity(candidates.len());
        for path in candidates {
            let file = match OpenOptions::new().read(true).write(true).open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            match file.try_lock() {
                Ok(()) => {
                    locked_paths.push(path);
                    handles.push(file);
                }
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(Some(Self {
            locked_paths,
            _handles: handles,
        }))
    }
}

#[derive(Debug)]
pub struct WorkerLockGuard {
    _handle: File,
}

impl WorkerLockGuard {
    pub fn path(target_dir: &Path) -> PathBuf {
        target_dir.join(".targone").join("worker.lock")
    }

    pub fn try_acquire(target_dir: &Path) -> io::Result<Option<Self>> {
        let path = Self::path(target_dir);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _handle: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// Read-only check: returns `false` if `worker.lock` does not exist, is not a regular file
    /// (e.g. a symlink), or accepts a shared lock.
    /// Uses `try_lock_shared()` so concurrent read-only probes do not conflict with each other
    /// while still returning `true` when `try_acquire()` holds the exclusive lock.
    /// Kernel locks auto-release on process crash, so leftover 0-byte files return `false`.
    /// Fails open (returns `false`) on permission or other unexpected I/O errors.
    pub fn is_held_readonly(target_dir: &Path) -> bool {
        let path = Self::path(target_dir);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            _ => return false,
        }
        let Ok(file) = OpenOptions::new().read(true).open(&path) else {
            return false;
        };
        match file.try_lock_shared() {
            Ok(()) => false,
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(_)) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_lock_detects_any_single_held_cargo_lock() {
        let tmp = tempfile::tempdir().unwrap();
        for lock_name in CARGO_LOCK_FILES {
            let held = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(tmp.path().join(lock_name))
                .unwrap();
            held.try_lock().unwrap();
            assert!(ProfileLockGuard::try_acquire(tmp.path()).unwrap().is_none());
            drop(held);
            assert!(ProfileLockGuard::try_acquire(tmp.path()).unwrap().is_some());
        }
    }

    #[test]
    fn worker_lock_leftover_file_does_not_block() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir_all(target.join(".targone")).unwrap();
        std::fs::write(WorkerLockGuard::path(&target), b"").unwrap();
        assert!(!WorkerLockGuard::is_held_readonly(&target));
        let g = WorkerLockGuard::try_acquire(&target).unwrap().unwrap();
        assert!(WorkerLockGuard::is_held_readonly(&target));
        drop(g);
        assert!(!WorkerLockGuard::is_held_readonly(&target));
    }

    #[test]
    fn incremental_lock_detects_held_session_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_file = tmp.path().join("s-abc-123.lock");
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_file)
            .unwrap();
        held.try_lock().unwrap();
        assert!(IncrementalLockGuard::try_acquire(tmp.path()).unwrap().is_none());
        drop(held);
        let guard = IncrementalLockGuard::try_acquire(tmp.path())
            .unwrap()
            .unwrap();
        assert_eq!(guard.locked_paths, vec![lock_file]);
    }

    #[test]
    fn worker_lock_readonly_on_missing_target_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");
        assert!(!WorkerLockGuard::is_held_readonly(&missing));
        assert!(!missing.exists());
    }

    #[test]
    fn worker_lock_rejects_second_acquire_and_allows_concurrent_readonly_probes() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let guard = WorkerLockGuard::try_acquire(&target).unwrap().unwrap();
        assert!(WorkerLockGuard::try_acquire(&target).unwrap().is_none());
        assert!(WorkerLockGuard::is_held_readonly(&target));
        drop(guard);

        let shared = OpenOptions::new()
            .read(true)
            .open(WorkerLockGuard::path(&target))
            .unwrap();
        shared.try_lock_shared().unwrap();
        assert!(!WorkerLockGuard::is_held_readonly(&target));
        drop(shared);
    }

    #[test]
    fn profile_lock_partial_acquire_releases_earlier_locks() {
        let tmp = tempfile::tempdir().unwrap();
        let build_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(tmp.path().join(".cargo-build-lock"))
            .unwrap();
        build_lock.try_lock().unwrap();

        assert!(ProfileLockGuard::try_acquire(tmp.path()).unwrap().is_none());

        let artifact_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(tmp.path().join(".cargo-artifact-lock"))
            .unwrap();
        artifact_lock
            .try_lock()
            .expect(".cargo-artifact-lock should be released after partial acquire failure");
    }

    #[test]
    fn incremental_lock_empty_and_ignores_non_matching_files() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = IncrementalLockGuard::try_acquire(tmp.path())
            .unwrap()
            .unwrap();
        assert!(empty.locked_paths.is_empty());
        drop(empty);

        std::fs::write(tmp.path().join("foo.lock"), b"").unwrap();
        std::fs::write(tmp.path().join("s-foo.txt"), b"").unwrap();
        let session = tmp.path().join("s-valid-1.lock");
        std::fs::write(&session, b"").unwrap();

        let guard = IncrementalLockGuard::try_acquire(tmp.path())
            .unwrap()
            .unwrap();
        assert_eq!(guard.locked_paths, vec![session]);
    }
}
