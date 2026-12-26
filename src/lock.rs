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
    /// Attempts to lock every existing `s-*.lock` file inside an incremental crate dir.
    /// Returns `Ok(None)` if any lock is held by a running rustc / rust-analyzer.
    pub fn try_acquire(inc_crate_dir: &Path) -> io::Result<Option<Self>> {
        let mut lock_paths = Vec::new();
        for entry in std::fs::read_dir(inc_crate_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("s-") && s.ends_with(".lock") && entry.path().is_file() {
                lock_paths.push(entry.path());
            }
        }
        lock_paths.sort();
        let mut handles = Vec::with_capacity(lock_paths.len());
        for path in &lock_paths {
            let file = OpenOptions::new().read(true).write(true).open(path)?;
            match file.try_lock() {
                Ok(()) => handles.push(file),
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(Some(Self {
            locked_paths: lock_paths,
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

    /// Read-only check: returns `false` if `worker.lock` does not exist or can be locked.
    /// Kernel locks auto-release on process crash, so leftover 0-byte files return `false`.
    pub fn is_held_readonly(target_dir: &Path) -> bool {
        let path = Self::path(target_dir);
        if !path.is_file() {
            return false;
        }
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            return false;
        };
        match file.try_lock() {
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
        assert!(IncrementalLockGuard::try_acquire(tmp.path()).unwrap().is_some());
    }
}
