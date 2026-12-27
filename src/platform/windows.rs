use super::{CompressOutcome, CompressionCapability, Compressor, FsProbe};
use crate::model::{CompressionAlgo, FileId, FileMeta, FsCapabilities, system_time_to_ns};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

const FSCTL_SET_EXTERNAL_BACKING: u32 = 0x0009_030C;
const FSCTL_GET_EXTERNAL_BACKING: u32 = 0x0009_0310;
const WOF_CURRENT_VERSION: u32 = 1;
const WOF_PROVIDER_FILE: u32 = 2;
const FILE_PROVIDER_CURRENT_VERSION: u32 = 1;

const ERROR_OBJECT_NOT_EXTERNALLY_BACKED: i32 = 342;
const ERROR_COMPRESSION_NOT_BENEFICIAL: i32 = 344;
const ERROR_MORE_DATA: i32 = 234;
const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_INVALID_FUNCTION: i32 = 1;

const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x0000_0200;
const FILE_ATTRIBUTE_COMPRESSED: u32 = 0x0000_0800;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

type Handle = *mut std::ffi::c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct FileTime {
    low: u32,
    high: u32,
}

#[repr(C)]
struct ByHandleFileInformation {
    file_attributes: u32,
    creation_time: FileTime,
    last_access_time: FileTime,
    last_write_time: FileTime,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[repr(C)]
struct WofFileProviderInput {
    wof_version: u32,
    wof_provider: u32,
    provider_version: u32,
    algorithm: u32,
    flags: u32,
}

extern "system" {
    fn SetLastError(err: u32);
    fn GetFileInformationByHandle(h: Handle, info: *mut ByHandleFileInformation) -> i32;
    fn GetCompressedFileSizeW(path: *const u16, high: *mut u32) -> u32;
    fn GetVolumeInformationW(
        root_path: *const u16,
        volume_name: *mut u16,
        volume_name_size: u32,
        serial: *mut u32,
        max_component_len: *mut u32,
        flags: *mut u32,
        fs_name: *mut u16,
        fs_name_size: u32,
    ) -> i32;
    fn GetVolumePathNameW(
        file_name: *const u16,
        volume_path_name: *mut u16,
        buffer_length: u32,
    ) -> i32;
    fn DeviceIoControl(
        device: Handle,
        control_code: u32,
        in_buf: *const std::ffi::c_void,
        in_len: u32,
        out_buf: *mut std::ffi::c_void,
        out_len: u32,
        bytes_returned: *mut u32,
        overlapped: *mut std::ffi::c_void,
    ) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn SetPriorityClass(process: Handle, priority_class: u32) -> i32;
    #[cfg(test)]
    fn GetPriorityClass(process: Handle) -> u32;
}

pub struct WindowsPlatform;

fn to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn filetime_to_system_time(ft: FileTime) -> Option<SystemTime> {
    // NTFS epoch: 1601-01-01; Unix epoch delta in 100ns ticks: 116444736000000000
    const NTFS_UNIX_DIFF_100NS: u64 = 116_444_736_000_000_000;
    let ticks = ((ft.high as u64) << 32) | (ft.low as u64);
    if ticks >= NTFS_UNIX_DIFF_100NS {
        let delta = ticks - NTFS_UNIX_DIFF_100NS;
        let secs = delta / 10_000_000;
        let nanos = ((delta % 10_000_000) * 100) as u32;
        Some(SystemTime::UNIX_EPOCH + Duration::new(secs, nanos))
    } else {
        let delta = NTFS_UNIX_DIFF_100NS - ticks;
        let secs = delta / 10_000_000;
        let nanos = ((delta % 10_000_000) * 100) as u32;
        SystemTime::UNIX_EPOCH.checked_sub(Duration::new(secs, nanos))
    }
}

fn volume_root_for(dir: &Path) -> Option<String> {
    let canon = std::fs::canonicalize(dir).ok()?;
    let wide = to_wide(canon.as_os_str());
    let mut buf = vec![0u16; 512];
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let root = String::from_utf16_lossy(&buf[..len]);
    if root.is_empty() {
        None
    } else {
        Some(root)
    }
}

fn get_fs_name(dir: &Path) -> Option<String> {
    let root = volume_root_for(dir)?;
    let root_w = to_wide(OsStr::new(&root));
    let mut fs_buf = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(
            root_w.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_buf.as_mut_ptr(),
            fs_buf.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
    Some(String::from_utf16_lossy(&fs_buf[..len]))
}

fn is_wof_backed(file: &File) -> Result<bool, i32> {
    let mut out_buf = [0u8; 64];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as Handle,
            FSCTL_GET_EXTERNAL_BACKING,
            std::ptr::null(),
            0,
            out_buf.as_mut_ptr().cast(),
            out_buf.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let code = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if code == ERROR_OBJECT_NOT_EXTERNALLY_BACKED || code == ERROR_INVALID_FUNCTION {
        // On some NTFS volumes where WOF has not yet attached (e.g. secondary drives
        // like D:\), FSCTL_GET_EXTERNAL_BACKING returns ERROR_INVALID_FUNCTION (1) on
        // uncompressed files, while FSCTL_SET_EXTERNAL_BACKING succeeds (and subsequent
        // GET calls return Ok(true)). Truly unsupported volumes still fail SET with err=1.
        Ok(false)
    } else if code == ERROR_MORE_DATA {
        Ok(true)
    } else {
        Err(code)
    }
}

fn get_compressed_size(path: &Path, fallback: u64) -> u64 {
    let wide = to_wide(path.as_os_str());
    let mut high = 0u32;
    let low = unsafe {
        SetLastError(0);
        GetCompressedFileSizeW(wide.as_ptr(), &mut high)
    };
    if low == u32::MAX && io::Error::last_os_error().raw_os_error().unwrap_or(0) != 0 {
        fallback
    } else {
        ((high as u64) << 32) | (low as u64)
    }
}

impl FsProbe for WindowsPlatform {
    fn capabilities(&self, dir: &Path) -> FsCapabilities {
        let fs_name = get_fs_name(dir).unwrap_or_else(|| "unknown".to_string());
        let is_ntfs = fs_name.eq_ignore_ascii_case("NTFS");
        // GetFileInformationByHandle 64-bit FileIndex is unreliable on ReFS without FileIdInfo.
        let supports_hardlinks = is_ntfs;
        let (supports_transparent_compression, compression_note) = if is_ntfs {
            (true, None)
        } else {
            (
                false,
                Some(format!(
                    "filesystem '{fs_name}' does not support NTFS WOF compression"
                )),
            )
        };
        FsCapabilities {
            fs_name,
            supports_hardlinks,
            supports_transparent_compression,
            compression_note,
        }
    }

    fn file_meta(&self, path: &Path) -> io::Result<FileMeta> {
        // Avoid following symlinks outside target_dir; WOF uses IO_REPARSE_TAG_WOF so is_symlink() is false.
        if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "symlink"));
        }
        let file = OpenOptions::new().read(true).open(path)?;
        let mut info = ByHandleFileInformation {
            file_attributes: 0,
            creation_time: FileTime { low: 0, high: 0 },
            last_access_time: FileTime { low: 0, high: 0 },
            last_write_time: FileTime { low: 0, high: 0 },
            volume_serial_number: 0,
            file_size_high: 0,
            file_size_low: 0,
            number_of_links: 0,
            file_index_high: 0,
            file_index_low: 0,
        };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as Handle, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let logical_size = ((info.file_size_high as u64) << 32) | (info.file_size_low as u64);
        let is_sparse_or_compressed =
            (info.file_attributes & (FILE_ATTRIBUTE_SPARSE_FILE | FILE_ATTRIBUTE_COMPRESSED)) != 0;
        let (allocated_size, wof_backed) = if logical_size == 0 {
            (0, false)
        } else if logical_size < 4096 {
            let alloc = if is_sparse_or_compressed {
                get_compressed_size(path, logical_size)
            } else {
                logical_size
            };
            (alloc, false)
        } else {
            let wof = is_wof_backed(&file).unwrap_or(false);
            let alloc = if wof || is_sparse_or_compressed {
                get_compressed_size(path, logical_size)
            } else {
                logical_size
            };
            (alloc, wof)
        };
        let mtime = filetime_to_system_time(info.last_write_time);
        let mtime_ns = mtime.map(system_time_to_ns);
        Ok(FileMeta {
            id: FileId {
                volume: info.volume_serial_number as u64,
                index: (((info.file_index_high as u128) << 32) | (info.file_index_low as u128)),
            },
            link_count: info.number_of_links as u64,
            logical_size,
            allocated_size,
            wof_backed,
            mtime,
            mtime_ns,
        })
    }
}

impl Compressor for WindowsPlatform {
    fn capabilities(&self, dir: &Path) -> CompressionCapability {
        let fs_name = get_fs_name(dir).unwrap_or_else(|| "unknown".to_string());
        if fs_name.eq_ignore_ascii_case("NTFS") {
            CompressionCapability::Supported
        } else {
            CompressionCapability::Unsupported(format!(
                "filesystem '{fs_name}' does not support NTFS WOF compression"
            ))
        }
    }

    fn compress_file(&self, path: &Path, algo: CompressionAlgo) -> CompressOutcome {
        // Skip symlinks explicitly without checking FILE_ATTRIBUTE_REPARSE_POINT,
        // because WOF itself uses IO_REPARSE_TAG_WOF on compressed files.
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return CompressOutcome::Skipped {
                    reason: "symlink skipped".to_string(),
                };
            }
            Ok(_) => {}
            Err(e) => {
                return CompressOutcome::Skipped {
                    reason: format!("metadata failed: {e}"),
                };
            }
        }
        // Check WOF backing on a read-only handle first: opening a WOF-backed file
        // with GENERIC_WRITE causes NTFS to transparently decompress (unback) it.
        let before = {
            let ro = match OpenOptions::new().read(true).open(path) {
                Ok(f) => f,
                Err(e) => {
                    return CompressOutcome::Skipped {
                        reason: format!("open failed: {e}"),
                    };
                }
            };
            match is_wof_backed(&ro) {
                Ok(true) => return CompressOutcome::AlreadyCompressed,
                Ok(false) => {}
                Err(code) => {
                    return CompressOutcome::Skipped {
                        reason: format!("wof query failed (win32 error {code})"),
                    };
                }
            }
            match ro.metadata() {
                Ok(m) => get_compressed_size(path, m.len()),
                Err(e) => {
                    return CompressOutcome::Skipped {
                        reason: format!("metadata failed: {e}"),
                    };
                }
            }
        };
        // FSCTL_SET_EXTERNAL_BACKING requires read-write handle (read-only returns err=5).
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(f) => f,
            Err(e) => {
                return CompressOutcome::Skipped {
                    reason: format!("open failed: {e}"),
                };
            }
        };
        let input = WofFileProviderInput {
            wof_version: WOF_CURRENT_VERSION,
            wof_provider: WOF_PROVIDER_FILE,
            provider_version: FILE_PROVIDER_CURRENT_VERSION,
            algorithm: algo.win_wof_id(),
            flags: 0,
        };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle() as Handle,
                FSCTL_SET_EXTERNAL_BACKING,
                (&input as *const WofFileProviderInput).cast(),
                std::mem::size_of::<WofFileProviderInput>() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let code = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            let reason = match code {
                ERROR_COMPRESSION_NOT_BENEFICIAL => "incompressible (err=344)".to_string(),
                ERROR_SHARING_VIOLATION => "file in use (err=32)".to_string(),
                ERROR_ACCESS_DENIED => "access denied (err=5)".to_string(),
                ERROR_INVALID_FUNCTION => "wof unsupported on volume (err=1)".to_string(),
                other => format!("wof compress failed (win32 error {other})"),
            };
            return CompressOutcome::Skipped { reason };
        }
        let after = get_compressed_size(path, before);
        CompressOutcome::Compressed { before, after }
    }
}

pub fn configure_detached(cmd: &mut Command) {
    // CREATE_NO_WINDOW is ignored when combined with DETACHED_PROCESS per Win32 docs.
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
}

pub fn lower_current_process_priority() -> bool {
    unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wof_roundtrip_preserves_bytes_mtime_file_id_and_hardlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let probe = WindowsPlatform;
        if !FsProbe::capabilities(&probe, tmp.path()).supports_transparent_compression {
            return;
        }
        let file = tmp.path().join("sample.bin");
        let link = tmp.path().join("sample_hl.bin");
        let payload = b"rust-targone-wof-test-block-".repeat(8192); // ~224 KiB highly compressible
        std::fs::write(&file, &payload).unwrap();
        std::fs::hard_link(&file, &link).unwrap();

        let before = probe.file_meta(&file).unwrap();
        assert!(!before.wof_backed);
        assert_eq!(before.link_count, 2);

        let outcome = probe.compress_file(&file, CompressionAlgo::Xpress8k);
        match outcome {
            CompressOutcome::Compressed {
                before: b,
                after: a,
            } => assert!(a < b, "expected shrinkage: {a} < {b}"),
            other => panic!("expected Compressed, got {other:?}"),
        }

        let after = probe.file_meta(&file).unwrap();
        let after_hl = probe.file_meta(&link).unwrap();
        assert!(after.wof_backed);
        assert!(after_hl.wof_backed);
        assert!(
            !std::fs::symlink_metadata(&file)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(after.id, before.id);
        assert_eq!(after.mtime_ns, before.mtime_ns);
        assert_eq!(after.link_count, 2);
        assert_eq!(after.allocated_size, after_hl.allocated_size);
        assert_eq!(
            after.allocated_size,
            get_compressed_size(&file, after.logical_size)
        );
        assert_eq!(std::fs::read(&file).unwrap(), payload);

        // Idempotent re-compression
        assert_eq!(
            probe.compress_file(&file, CompressionAlgo::Xpress8k),
            CompressOutcome::AlreadyCompressed
        );
    }

    #[test]
    fn lower_current_process_priority_sets_below_normal_and_restores() {
        let orig = unsafe { GetPriorityClass(GetCurrentProcess()) };
        assert_ne!(orig, 0);
        assert!(lower_current_process_priority());
        assert_eq!(
            unsafe { GetPriorityClass(GetCurrentProcess()) },
            BELOW_NORMAL_PRIORITY_CLASS
        );
        unsafe {
            SetPriorityClass(GetCurrentProcess(), orig);
        }
    }

    #[test]
    fn file_meta_reports_exact_sizes_for_small_and_empty_files() {
        let tmp = tempfile::tempdir().unwrap();
        let probe = WindowsPlatform;

        let empty = tmp.path().join("empty.bin");
        std::fs::write(&empty, b"").unwrap();
        let empty_meta = probe.file_meta(&empty).unwrap();
        assert_eq!(empty_meta.logical_size, 0);
        assert_eq!(empty_meta.allocated_size, 0);
        assert!(!empty_meta.wof_backed);

        let small = tmp.path().join("small.bin");
        let payload = vec![0x42u8; 123];
        std::fs::write(&small, &payload).unwrap();
        let small_meta = probe.file_meta(&small).unwrap();
        assert_eq!(small_meta.logical_size, 123);
        assert_eq!(
            small_meta.allocated_size,
            get_compressed_size(&small, small_meta.logical_size)
        );
        assert!(!small_meta.wof_backed);
    }

    #[test]
    fn wof_skips_incompressible_data_gracefully() {
        let tmp = tempfile::tempdir().unwrap();
        let probe = WindowsPlatform;
        if !FsProbe::capabilities(&probe, tmp.path()).supports_transparent_compression {
            return;
        }
        let file = tmp.path().join("random.bin");
        // Deterministic pseudo-random (xorshift64)
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut data = Vec::with_capacity(512 * 1024);
        for _ in 0..(512 * 1024 / 8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            data.extend_from_slice(&x.to_le_bytes());
        }
        std::fs::write(&file, &data).unwrap();

        match probe.compress_file(&file, CompressionAlgo::Xpress8k) {
            CompressOutcome::Skipped { reason } => {
                assert!(reason.contains("344"), "unexpected reason: {reason}")
            }
            other => panic!("expected Skipped(344), got {other:?}"),
        }
        assert!(!probe.file_meta(&file).unwrap().wof_backed);
        assert_eq!(std::fs::read(&file).unwrap(), data);
    }

    #[test]
    fn compress_file_skips_readonly_file() {
        let tmp = tempfile::tempdir().unwrap();
        let probe = WindowsPlatform;
        let file = tmp.path().join("readonly.bin");
        let payload = b"rust-targone-readonly-".repeat(4096);
        std::fs::write(&file, &payload).unwrap();

        let mut perms = std::fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&file, perms.clone()).unwrap();

        let outcome = probe.compress_file(&file, CompressionAlgo::Xpress8k);

        // Restore write permission before assertions so tempdir cleanup succeeds on Windows.
        perms.set_readonly(false);
        std::fs::set_permissions(&file, perms).unwrap();

        match outcome {
            CompressOutcome::Skipped { reason } => {
                assert!(reason.contains("open failed"), "unexpected reason: {reason}");
            }
            other => panic!("expected Skipped, got {other:?}"),
        }
    }
}
