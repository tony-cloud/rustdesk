use super::{FileDirectory, FileEntry, FileTransferBlock, FileType, TransferJob, FILE_BLOCK_SIZE};
use hbb_common::{anyhow::anyhow, bail, ResultType};
use protobuf::{rt::compute_raw_varint64_size, Message as _};
use std::{
    fs::{self, Metadata, ReadDir},
    io::Read,
    mem::size_of,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

const MAX_OPEN_DIRS: usize = 64;
const MAX_VISITED_ENTRIES: usize = 256 * 1024;
// musl's DIR includes a fixed 2 KiB dirent buffer.
#[cfg(all(target_os = "linux", target_env = "musl"))]
const NATIVE_DIR_BYTES: usize = 4096;
// On ordinary macOS mounts, libc can briefly hold its 2 KiB and 8 KiB buffers together.
#[cfg(target_os = "macos")]
const NATIVE_DIR_BYTES: usize = 16 * 1024;
// Includes the directory ID and the surrounding FileResponse and Message fields.
const ENVELOPE_BYTES: u64 = 32;

/// Limits for one native filesystem scan. The caller reserves serialization and
/// any additional copies outside the scan's retained-memory allowance.
#[derive(Clone, Copy)]
pub struct ScanLimits<'a> {
    max_encoded_bytes: usize,
    max_retained_bytes: usize,
    max_entries: Option<usize>,
    cancelled: Option<&'a (dyn Fn() -> bool + Sync)>,
}

impl<'a> ScanLimits<'a> {
    pub fn new(
        max_encoded_bytes: usize,
        max_retained_bytes: usize,
        max_entries: Option<usize>,
    ) -> Self {
        Self {
            max_encoded_bytes,
            max_retained_bytes,
            max_entries,
            cancelled: None,
        }
    }

    pub fn with_cancel(mut self, cancelled: &'a (dyn Fn() -> bool + Sync)) -> Self {
        self.cancelled = Some(cancelled);
        self
    }
}

struct Scan<'a> {
    limits: ScanLimits<'a>,
    encoded: u64,
    retained: usize,
    visited: usize,
}

impl<'a> Scan<'a> {
    fn new(path: &Path, limits: ScanLimits<'a>) -> ResultType<Self> {
        #[cfg(any(target_os = "android", test))]
        if super::android::is_path(path) {
            bail!("Bounded file scans require a native filesystem path");
        }
        let mut scan = Self {
            limits,
            encoded: 0,
            retained: 0,
            visited: 0,
        };
        scan.check_cancelled()?;
        scan.charge_encoded(ENVELOPE_BYTES + string_size(path.to_str().unwrap_or("")))?;
        Ok(scan)
    }

    fn check_cancelled(&self) -> ResultType<()> {
        if self.limits.cancelled.is_some_and(|cancelled| cancelled()) {
            bail!("File metadata scan cancelled");
        }
        Ok(())
    }

    fn visited_entry(&mut self) -> ResultType<()> {
        if self.visited == MAX_VISITED_ENTRIES {
            bail!("File metadata scan exceeds traversal entry limit ({MAX_VISITED_ENTRIES})");
        }
        self.visited += 1;
        Ok(())
    }

    fn charge_encoded(&mut self, bytes: u64) -> ResultType<()> {
        if bytes > self.limits.max_encoded_bytes as u64 - self.encoded {
            bail!("File metadata exceeds encoded size limit");
        }
        self.encoded += bytes;
        Ok(())
    }

    fn charge_retained(&mut self, bytes: usize) -> ResultType<()> {
        if bytes > self.limits.max_retained_bytes - self.retained {
            bail!("File metadata exceeds retained memory limit");
        }
        self.retained += bytes;
        Ok(())
    }

    fn with_workspace<T>(
        &mut self,
        bytes: usize,
        run: impl FnOnce(&mut Self) -> ResultType<T>,
    ) -> ResultType<T> {
        self.charge_retained(bytes)?;
        let result = run(self);
        self.retained -= bytes;
        result
    }

    fn with_joined_path<T>(
        &mut self,
        parent: &Path,
        name: &str,
        run: impl FnOnce(&mut Self, &Path) -> ResultType<T>,
    ) -> ResultType<T> {
        let bytes = parent
            .as_os_str()
            .len()
            .saturating_add(name.len())
            .saturating_add(1);
        #[cfg(windows)]
        let workspace = {
            use std::path::Component;
            if matches!(parent.components().next(), Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim())
            {
                // PathBuf::push rebuilds a verbatim path through a component vector.
                let components = parent.components().count().saturating_add(1).max(4);
                bytes.saturating_add(
                    components
                        .saturating_mul(4 * size_of::<Component>())
                        .saturating_add(bytes.saturating_mul(4)),
                )
            } else {
                bytes
            }
        };
        #[cfg(not(windows))]
        let workspace = bytes;
        let path = self.with_workspace(workspace, |_| {
            let mut path = PathBuf::new();
            path.try_reserve_exact(bytes)?;
            path.push(parent);
            path.push(name);
            Ok(path)
        })?;
        self.with_workspace(path.capacity(), |scan| run(scan, &path))
    }

    fn reserve_entry<T>(
        &mut self,
        entries: &mut Vec<T>,
        owned: usize,
        encoded: u64,
    ) -> ResultType<()> {
        let max_entries = self.limits.max_entries.unwrap_or(usize::MAX);
        if entries.len() >= max_entries {
            bail!("File transfer rejected: too many files (limit of {max_entries})");
        }
        self.charge_encoded(embedded_size(encoded))?;
        self.charge_retained(owned)?;
        let previous = entries.capacity();
        if entries.len() == previous {
            let available = self.limits.max_retained_bytes - self.retained;
            // Allow both buffers to exist while the allocator moves the vector.
            let capacity = previous
                .saturating_mul(2)
                .max(4)
                .min(available / size_of::<T>())
                .min(max_entries);
            if capacity <= previous {
                bail!("File metadata exceeds retained memory limit");
            }
            self.charge_retained(capacity * size_of::<T>())?;
            entries.try_reserve_exact(capacity - entries.len())?;
            self.retained -= previous * size_of::<T>();
        }
        Ok(())
    }

    fn push_file(
        &mut self,
        files: &mut Vec<FileEntry>,
        mut entry: FileEntry,
        name: &str,
    ) -> ResultType<()> {
        self.reserve_entry(files, name.len(), entry.compute_size() + string_size(name))?;
        entry.name = name.to_owned();
        files.push(entry);
        Ok(())
    }

    fn push_empty_dir(&mut self, dirs: &mut Vec<FileDirectory>, path: &Path) -> ResultType<()> {
        let path = path.to_str().unwrap_or("");
        self.reserve_entry(dirs, path.len(), string_size(path))?;
        dirs.push(FileDirectory {
            path: path.to_owned(),
            ..Default::default()
        });
        Ok(())
    }
}

fn embedded_size(payload: u64) -> u64 {
    1 + compute_raw_varint64_size(payload) + payload
}

fn string_size(value: &str) -> u64 {
    if value.is_empty() {
        0
    } else {
        embedded_size(value.len() as u64)
    }
}

fn modified_time(metadata: &Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs())
}

fn inspect_entry(path: &Path, _name: &str, include_hidden: bool) -> Option<FileEntry> {
    let metadata = fs::symlink_metadata(path).ok()?;
    #[cfg(windows)]
    let is_hidden = metadata.file_attributes() & 0x2 != 0;
    #[cfg(not(windows))]
    let is_hidden = _name.starts_with('.');
    if is_hidden && !include_hidden {
        return None;
    }
    let (entry_type, size) = match (path.is_dir(), metadata.file_type().is_symlink()) {
        (true, true) => (FileType::DirLink, 0),
        (true, false) => (FileType::Dir, 0),
        (false, true) => (FileType::FileLink, 0),
        (false, false) => (FileType::File, metadata.len()),
    };
    Some(FileEntry {
        entry_type: entry_type.into(),
        size,
        is_hidden,
        modified_time: modified_time(&metadata),
        ..Default::default()
    })
}

enum Output<'a> {
    Listing(&'a mut Vec<FileEntry>),
    Files(&'a mut Vec<FileEntry>),
    EmptyDirs(&'a mut Vec<FileDirectory>),
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn glibc_dir_bytes(path: &Path) -> usize {
    use std::os::unix::fs::MetadataExt;

    const MAX_BUFFER: u64 = 1024 * 1024;
    // glibc clamps the opened directory's st_blksize before allocating. The
    // pre-open hint assumes the path and mount stay stable through read_dir.
    let block_size = fs::metadata(path).map_or(MAX_BUFFER, |metadata| metadata.blksize());
    block_size.clamp(32 * 1024, MAX_BUFFER) as usize + 4096
}

#[cfg(target_os = "macos")]
fn is_union_mount(path: &Path) -> ResultType<bool> {
    use std::{ffi::CString, io, mem::MaybeUninit, os::unix::ffi::OsStrExt};

    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { stat.assume_init() }.f_flags & libc::MNT_UNION as u32 != 0)
}

fn walk(
    scan: &mut Scan<'_>,
    output: &mut Output<'_>,
    path: &Path,
    relative: &Path,
    include_hidden: bool,
    depth: usize,
) -> ResultType<()> {
    scan.check_cancelled()?;
    if depth == MAX_OPEN_DIRS {
        bail!("File metadata scan exceeds directory depth limit ({MAX_OPEN_DIRS})");
    }
    #[cfg(windows)]
    if path.as_os_str() == "/" {
        if let Output::Listing(entries) = output {
            let drives = unsafe { winapi::um::fileapi::GetLogicalDrives() };
            for i in 0..32 {
                if drives & (1 << i) != 0 {
                    let name = format!("{}:", char::from(b'A' + i));
                    let entry = FileEntry {
                        entry_type: FileType::DirDrive.into(),
                        ..Default::default()
                    };
                    scan.push_file(entries, entry, &name)?;
                }
            }
        }
        return Ok(());
    }

    // A parent keeps its iterator and shared path until the child returns.
    // On Windows, this covers the inline search handle and result record.
    // Windows-managed search state is opaque and the depth limit caps its handle count.
    let iterator_bytes = (size_of::<ReadDir>() + size_of::<PathBuf>() + 2 * size_of::<usize>())
        .saturating_add(path.as_os_str().len());
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let iterator_bytes = {
        let path_bytes = path.as_os_str().len().saturating_add(1);
        let dir_bytes = scan.with_workspace(path_bytes, |_| Ok(glibc_dir_bytes(path)))?;
        iterator_bytes.saturating_add(dir_bytes)
    };
    #[cfg(any(all(target_os = "linux", target_env = "musl"), target_os = "macos"))]
    let iterator_bytes = iterator_bytes.saturating_add(NATIVE_DIR_BYTES);
    scan.with_workspace(iterator_bytes, |scan| {
        #[cfg(target_os = "macos")]
        // libc preloads union directories. This check assumes the path and mount
        // stay stable until read_dir opens the directory.
        match is_union_mount(path) {
            Ok(true) => bail!("Bounded file scans do not support union mounts"),
            Ok(false) => {}
            Err(_) if depth > 0 => return Ok(()),
            Err(error) => return Err(error),
        }
        let mut entries = match path.read_dir() {
            Ok(entries) => entries,
            Err(_) if depth > 0 => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let mut empty = true;
        loop {
            scan.check_cancelled()?;
            let Some(entry) = entries.next() else {
                break;
            };
            scan.visited_entry()?;
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            drop(entry);
            let Some(name_str) = name.to_str().filter(|name| !name.is_empty()) else {
                continue;
            };
            scan.with_workspace(name.capacity(), |scan| {
                scan.with_joined_path(path, name_str, |scan, child| {
                    let Some(entry) = inspect_entry(child, name_str, include_hidden) else {
                        return Ok(());
                    };
                    empty = false;
                    match (&mut *output, entry.entry_type.enum_value()) {
                        (Output::Listing(files), _) => scan.push_file(files, entry, name_str),
                        (Output::Files(files), Ok(FileType::File)) => {
                            scan.with_joined_path(relative, name_str, |scan, relative| {
                                scan.push_file(files, entry, relative.to_str().unwrap_or(""))
                            })
                        }
                        (output, Ok(FileType::Dir)) => {
                            scan.with_joined_path(relative, name_str, |scan, relative| {
                                walk(scan, output, child, relative, include_hidden, depth + 1)
                            })
                        }
                        _ => Ok(()),
                    }
                })
            })?;
        }
        if let Output::EmptyDirs(dirs) = output {
            if empty {
                scan.push_empty_dir(dirs, path)?;
            }
        }
        Ok(())
    })
}

pub fn read_dir_bounded(
    path: &Path,
    include_hidden: bool,
    limits: ScanLimits<'_>,
) -> ResultType<FileDirectory> {
    let mut scan = Scan::new(path, limits)?;
    let path_str = path.to_str().unwrap_or("");
    scan.charge_retained(path_str.len())?;
    let mut entries = Vec::new();
    walk(
        &mut scan,
        &mut Output::Listing(&mut entries),
        path,
        Path::new(""),
        include_hidden,
        0,
    )?;
    Ok(FileDirectory {
        path: path_str.to_owned(),
        entries,
        ..Default::default()
    })
}

pub fn get_recursive_files_bounded(
    path: &str,
    include_hidden: bool,
    limits: ScanLimits<'_>,
) -> ResultType<Vec<FileEntry>> {
    let path = Path::new(path);
    let mut scan = Scan::new(path, limits)?;
    let mut files = Vec::new();
    if path.is_dir() {
        walk(
            &mut scan,
            &mut Output::Files(&mut files),
            path,
            Path::new(""),
            include_hidden,
            0,
        )?;
    } else if path.is_file() {
        let (size, modified_time) = fs::metadata(path)
            .map(|metadata| (metadata.len(), modified_time(&metadata)))
            .unwrap_or_default();
        let entry = FileEntry {
            entry_type: FileType::File.into(),
            size,
            modified_time,
            ..Default::default()
        };
        scan.push_file(&mut files, entry, "")?;
    } else {
        bail!("Not exists");
    }
    Ok(files)
}

pub fn get_empty_dirs_recursive_bounded(
    path: &str,
    include_hidden: bool,
    limits: ScanLimits<'_>,
) -> ResultType<Vec<FileDirectory>> {
    let path = Path::new(path);
    let mut scan = Scan::new(path, limits)?;
    let mut dirs = Vec::new();
    if path.is_dir() {
        walk(
            &mut scan,
            &mut Output::EmptyDirs(&mut dirs),
            path,
            Path::new(""),
            include_hidden,
            0,
        )?;
    } else if !path.is_file() {
        bail!("Not exists");
    }
    Ok(dirs)
}

impl TransferJob {
    /// Accept a V1 block only after checking the wire, expanded and decoder limits.
    pub async fn write_bounded(&mut self, mut block: FileTransferBlock) -> ResultType<()> {
        let wire_size = block.data.len();
        if wire_size > FILE_BLOCK_SIZE {
            bail!("File block exceeds wire size limit");
        }
        if !block.compressed {
            return self.write(block).await;
        }
        let decoded = decode_block(&block.data)?;
        let decoded_size = decoded.len();
        block.data = decoded.into();
        block.compressed = false;
        self.write(block).await?;
        // The existing writer counts its input bytes as transferred bytes.
        self.transferred = self.transferred - decoded_size as u64 + wire_size as u64;
        Ok(())
    }
}

fn decode_block(data: &[u8]) -> ResultType<Vec<u8>> {
    const ZSTD_MAGIC: [u8; 4] = 0xfd2f_b528_u32.to_le_bytes();
    // The legacy zstd decoder can allocate its window outside window_log_max.
    if !data.starts_with(&ZSTD_MAGIC) {
        bail!("Compressed file block requires a standard Zstandard frame");
    }
    let frame_size = zstd::zstd_safe::find_frame_compressed_size(data).map_err(|error| {
        anyhow!(
            "Invalid compressed file block: {}",
            zstd::zstd_safe::get_error_name(error)
        )
    })?;
    if frame_size != data.len() {
        bail!("Compressed file block requires exactly one Zstandard frame");
    }
    let mut decoder = zstd::stream::read::Decoder::with_buffer(data)?;
    decoder.window_log_max(FILE_BLOCK_SIZE.ilog2())?;
    let mut decoded = vec![0; FILE_BLOCK_SIZE];
    let mut len = 0;
    while len < decoded.len() {
        let count = decoder.read(&mut decoded[len..])?;
        if count == 0 {
            break;
        }
        len += count;
    }
    if len == FILE_BLOCK_SIZE && decoder.read(&mut [0])? != 0 {
        bail!("File block exceeds decompressed size limit");
    }
    decoded.truncate(len);
    Ok(decoded)
}
