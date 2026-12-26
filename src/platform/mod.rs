use crate::model::{CompressionAlgo, FileMeta, FsCapabilities};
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
    #[cfg(windows)]
    {
        windows::is_terminal_stdin()
    }
    #[cfg(unix)]
    {
        unix::is_terminal_stdin()
    }
}

pub fn configure_detached(cmd: &mut Command) {
    #[cfg(windows)]
    windows::configure_detached(cmd);
    #[cfg(unix)]
    unix::configure_detached(cmd);
}
