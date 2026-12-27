use super::{CompressOutcome, CompressionCapability, Compressor, FsProbe};
use crate::model::{CompressionAlgo, FileId, FileMeta, FsCapabilities, system_time_to_ns};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};

pub struct UnixPlatform;

impl FsProbe for UnixPlatform {
    fn capabilities(&self, _dir: &Path) -> FsCapabilities {
        FsCapabilities {
            fs_name: "unix".to_string(),
            supports_hardlinks: true,
            supports_transparent_compression: false,
            compression_note: Some(
                "transparent compression backend not implemented on Unix in v1".to_string(),
            ),
        }
    }

    fn file_meta(&self, path: &Path) -> io::Result<FileMeta> {
        let meta = std::fs::symlink_metadata(path)?;
        let mtime = meta.modified().ok();
        let mtime_ns = mtime.map(system_time_to_ns);
        Ok(FileMeta {
            id: FileId {
                volume: meta.dev(),
                index: meta.ino() as u128,
            },
            link_count: meta.nlink(),
            logical_size: meta.len(),
            allocated_size: meta.blocks().saturating_mul(512),
            wof_backed: false,
            mtime,
            mtime_ns,
        })
    }
}

impl Compressor for UnixPlatform {
    fn capabilities(&self, _dir: &Path) -> CompressionCapability {
        CompressionCapability::Unsupported(
            "transparent compression backend not implemented on Unix in v1".to_string(),
        )
    }

    fn compress_file(&self, _path: &Path, _algo: CompressionAlgo) -> CompressOutcome {
        CompressOutcome::Skipped {
            reason: "unsupported on Unix in v1".to_string(),
        }
    }
}

extern "C" {
    fn setpriority(which: i32, who: u32, prio: i32) -> i32;
}

const PRIO_PROCESS: i32 = 0;

pub fn configure_detached(cmd: &mut Command) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
}

pub fn lower_current_process_priority() -> bool {
    unsafe { setpriority(PRIO_PROCESS, 0, 10) == 0 }
}
