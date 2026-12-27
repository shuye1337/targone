use crate::model::{CompressionAlgo, FileMeta, FsCapabilities};
use std::io::IsTerminal;
use std::path::Path;
use std::process::Command;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompressionCapability {
    Supported,
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompressOutcome {
    Compressed { before: u64, after: u64 },
    AlreadyCompressed,
    Skipped { reason: String },
}

pub trait FsProbe: Send + Sync {
    fn capabilities(&self, dir: &Path) -> FsCapabilities;
    fn file_meta(&self, path: &Path) -> std::io::Result<FileMeta>;
}

pub trait Compressor: Send + Sync {
    fn capabilities(&self, dir: &Path) -> CompressionCapability;
    fn compress_file(&self, path: &Path, algo: CompressionAlgo) -> CompressOutcome;
}

pub fn default_probe() -> Box<dyn FsProbe> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsPlatform)
    }
    #[cfg(unix)]
    {
        Box::new(unix::UnixPlatform)
    }
}

pub fn default_compressor() -> Box<dyn Compressor> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsPlatform)
    }
    #[cfg(unix)]
    {
        Box::new(unix::UnixPlatform)
    }
}

pub fn is_terminal_stdin() -> bool {
    std::io::stdin().is_terminal()
}

pub fn configure_detached(cmd: &mut Command) {
    #[cfg(windows)]
    windows::configure_detached(cmd);
    #[cfg(unix)]
    unix::configure_detached(cmd);
}

/// Lowers the current process scheduling priority to reduce foreground impact.
/// Returns `true` if the OS accepted the priority change.
pub fn lower_current_process_priority() -> bool {
    #[cfg(windows)]
    {
        windows::lower_current_process_priority()
    }
    #[cfg(unix)]
    {
        unix::lower_current_process_priority()
    }
}
