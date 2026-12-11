#[cfg(target_os = "macos")]
use std::os::macos::fs::FileTimesExt;
#[cfg(windows)]
use std::os::windows::fs::FileTimesExt;
use std::{
    fs::FileTimes,
    io::{Read, Seek},
    path::{Path, PathBuf},
};

use crate::{Error, Password, *};

/// Decompresses an archive file to a destination directory.
///
/// This is a convenience function for decompressing archive files directly from the filesystem.
///
/// The extracted output is only bounded by the sizes the archive declares. Use
/// [`decompress_file_with_limits`] or [`decompress_with_limits`] to extract untrusted archives.
///
/// # Arguments
/// * `src_path` - Path to the source archive file
/// * `dest` - Path to the destination directory where files will be extracted
pub fn decompress_file(src_path: impl AsRef<Path>, dest: impl AsRef<Path>) -> Result<(), Error> {
    let file = std::fs::File::open(src_path.as_ref())
        .map_err(|e| Error::file_open(e, src_path.as_ref().to_string_lossy().to_string()))?;
    decompress(file, dest)
}

/// Decompresses an archive file to a destination directory with a custom extraction function.
///
/// The extraction function is called for each entry in the archive, allowing custom handling
/// of individual files and directories during extraction.
///
/// # Arguments
/// * `src_path` - Path to the source archive file
/// * `dest` - Path to the destination directory where files will be extracted
/// * `extract_fn` - Custom function to handle each archive entry during extraction
pub fn decompress_file_with_extract_fn(
    src_path: impl AsRef<Path>,
    dest: impl AsRef<Path>,
    extract_fn: impl FnMut(&ArchiveEntry, &mut dyn Read, &PathBuf) -> Result<bool, Error>,
) -> Result<(), Error> {
    let file = std::fs::File::open(src_path.as_ref())
        .map_err(|e| Error::file_open(e, src_path.as_ref().to_string_lossy().to_string()))?;
    decompress_with_extract_fn(file, dest, extract_fn)
}

/// Decompresses an archive from a reader to a destination directory.
///
/// The extracted output is only bounded by the sizes the archive declares. Use
/// [`decompress_file_with_limits`] or [`decompress_with_limits`] to extract untrusted archives.
///
/// # Arguments
/// * `src_reader` - Reader containing the archive data
/// * `dest` - Path to the destination directory where files will be extracted
pub fn decompress<R: Read + Seek>(src_reader: R, dest: impl AsRef<Path>) -> Result<(), Error> {
    decompress_with_extract_fn(src_reader, dest, default_entry_extract_fn)
}

/// Decompresses an archive from a reader to a destination directory with a custom extraction function.
///
/// This provides the most flexibility, allowing both custom input sources and custom extraction logic.
///
/// # Arguments
/// * `src_reader` - Reader containing the archive data
/// * `dest` - Path to the destination directory where files will be extracted
/// * `extract_fn` - Custom function to handle each archive entry during extraction
#[cfg(not(target_arch = "wasm32"))]
pub fn decompress_with_extract_fn<R: Read + Seek>(
    src_reader: R,
    dest: impl AsRef<Path>,
    extract_fn: impl FnMut(&ArchiveEntry, &mut dyn Read, &PathBuf) -> Result<bool, Error>,
) -> Result<(), Error> {
    decompress_impl(
        src_reader,
        dest,
        Password::empty(),
        ExtractLimits::new(),
        extract_fn,
    )
}

/// Decompresses an encrypted archive file with the given password.
///
/// # Arguments
/// * `src_path` - Path to the encrypted source archive file
/// * `dest` - Path to the destination directory where files will be extracted
/// * `password` - Password to decrypt the archive
#[cfg(all(feature = "aes256", not(target_arch = "wasm32")))]
pub fn decompress_file_with_password(
    src_path: impl AsRef<Path>,
    dest: impl AsRef<Path>,
    password: Password,
) -> Result<(), Error> {
    let file = std::fs::File::open(src_path.as_ref())
        .map_err(|e| Error::file_open(e, src_path.as_ref().to_string_lossy().to_string()))?;
    decompress_with_password(file, dest, password)
}

/// Decompresses an encrypted archive from a reader with the given password.
///
/// # Arguments
/// * `src_reader` - Reader containing the encrypted archive data
/// * `dest` - Path to the destination directory where files will be extracted
/// * `password` - Password to decrypt the archive
#[cfg(all(feature = "aes256", not(target_arch = "wasm32")))]
pub fn decompress_with_password<R: Read + Seek>(
    src_reader: R,
    dest: impl AsRef<Path>,
    password: Password,
) -> Result<(), Error> {
    decompress_impl(
        src_reader,
        dest,
        password,
        ExtractLimits::new(),
        default_entry_extract_fn,
    )
}

/// Decompresses an encrypted archive from a reader with a custom extraction function and password.
///
/// This provides maximum flexibility for encrypted archives, allowing custom input sources,
/// custom extraction logic, and password decryption.
///
/// # Arguments
/// * `src_reader` - Reader containing the encrypted archive data
/// * `dest` - Path to the destination directory where files will be extracted
/// * `password` - Password to decrypt the archive
/// * `extract_fn` - Custom function to handle each archive entry during extraction
#[cfg(all(feature = "aes256", not(target_arch = "wasm32")))]
pub fn decompress_with_extract_fn_and_password<R: Read + Seek>(
    src_reader: R,
    dest: impl AsRef<Path>,
    password: Password,
    extract_fn: impl FnMut(&ArchiveEntry, &mut dyn Read, &PathBuf) -> Result<bool, Error>,
) -> Result<(), Error> {
    decompress_impl(src_reader, dest, password, ExtractLimits::new(), extract_fn)
}

/// Limits for the extraction helpers, for extracting untrusted archives.
///
/// The size and entry limits are checked against what the archive header declares, before
/// anything is written to the destination. The decoder never hands out more data for an entry
/// than its declared size, so the declared total size bounds the file data that is extracted.
/// Parent directories that are created for nested entry names are not counted as entries.
///
/// The memory limit bounds the header buffers and the decoder dictionaries and models, see
/// [`ArchiveReader::new_with_memory_limit`]. It is applied while the header is read, so it also
/// protects the size and entry checks.
///
/// All limits are unset by default.
///
/// # Example
/// ```no_run
/// use sevenz_rust2::{ExtractLimits, decompress_file_with_limits};
///
/// let limits = ExtractLimits::new()
///     .max_total_size(1024 * 1024 * 1024)
///     .max_entries(10_000)
///     .max_memory_kb(256 * 1024);
/// decompress_file_with_limits("archive.7z", "output", limits).expect("extraction failed");
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtractLimits {
    max_total_size: Option<u64>,
    max_entries: Option<usize>,
    max_memory_kb: Option<usize>,
}

impl ExtractLimits {
    /// Creates limits with no limit set.
    pub const fn new() -> Self {
        Self {
            max_total_size: None,
            max_entries: None,
            max_memory_kb: None,
        }
    }

    /// Sets the maximum total size in bytes of all entries in the archive.
    pub const fn max_total_size(mut self, bytes: u64) -> Self {
        self.max_total_size = Some(bytes);
        self
    }

    /// Sets the maximum number of entries (files and directories) in the archive.
    pub const fn max_entries(mut self, count: usize) -> Self {
        self.max_entries = Some(count);
        self
    }

    /// Sets the maximum memory in KiB for the header buffers and for each decoder's dictionary
    /// or model.
    pub const fn max_memory_kb(mut self, kb: usize) -> Self {
        self.max_memory_kb = Some(kb);
        self
    }

    fn open<R: Read + Seek>(
        &self,
        src_reader: R,
        password: Password,
    ) -> Result<ArchiveReader<R>, Error> {
        let reader = match self.max_memory_kb {
            Some(kb) => ArchiveReader::new_with_memory_limit(src_reader, password, kb)?,
            None => ArchiveReader::new(src_reader, password)?,
        };
        self.check(reader.archive())?;
        Ok(reader)
    }

    fn check(&self, archive: &Archive) -> Result<(), Error> {
        if let Some(max) = self.max_entries {
            let actual = archive.files.len();
            if actual > max {
                return Err(Error::EntryLimitExceeded { max, actual });
            }
        }
        if let Some(max) = self.max_total_size {
            let actual = archive
                .files
                .iter()
                .try_fold(0u64, |total, file| total.checked_add(file.size()));
            match actual {
                Some(actual) if actual <= max => {}
                actual => {
                    return Err(Error::TotalSizeLimitExceeded {
                        max,
                        actual: actual.unwrap_or(u64::MAX),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Decompresses an archive file to a destination directory, enforcing the given limits.
///
/// The archive is rejected before anything is written if it exceeds a limit.
///
/// # Arguments
/// * `src_path` - Path to the source archive file
/// * `dest` - Path to the destination directory where files will be extracted
/// * `limits` - Limits the archive must stay within
pub fn decompress_file_with_limits(
    src_path: impl AsRef<Path>,
    dest: impl AsRef<Path>,
    limits: ExtractLimits,
) -> Result<(), Error> {
    let file = std::fs::File::open(src_path.as_ref())
        .map_err(|e| Error::file_open(e, src_path.as_ref().to_string_lossy().to_string()))?;
    decompress_with_limits(file, dest, limits)
}

/// Decompresses an archive from a reader to a destination directory, enforcing the given limits.
///
/// The archive is rejected before anything is written if it exceeds a limit.
///
/// # Arguments
/// * `src_reader` - Reader containing the archive data
/// * `dest` - Path to the destination directory where files will be extracted
/// * `limits` - Limits the archive must stay within
pub fn decompress_with_limits<R: Read + Seek>(
    src_reader: R,
    dest: impl AsRef<Path>,
    limits: ExtractLimits,
) -> Result<(), Error> {
    decompress_impl(
        src_reader,
        dest,
        Password::empty(),
        limits,
        default_entry_extract_fn,
    )
}

/// Decompresses an archive from a reader to a destination directory with a custom extraction
/// function, enforcing the given limits.
///
/// The archive is rejected before `extract_fn` is called if it exceeds a limit. The limits
/// apply to all entries in the archive, including the ones `extract_fn` skips.
///
/// # Arguments
/// * `src_reader` - Reader containing the archive data
/// * `dest` - Path to the destination directory where files will be extracted
/// * `limits` - Limits the archive must stay within
/// * `extract_fn` - Custom function to handle each archive entry during extraction
pub fn decompress_with_extract_fn_and_limits<R: Read + Seek>(
    src_reader: R,
    dest: impl AsRef<Path>,
    limits: ExtractLimits,
    extract_fn: impl FnMut(&ArchiveEntry, &mut dyn Read, &PathBuf) -> Result<bool, Error>,
) -> Result<(), Error> {
    decompress_impl(src_reader, dest, Password::empty(), limits, extract_fn)
}

/// Decompresses an encrypted archive from a reader with a custom extraction function and
/// password, enforcing the given limits.
///
/// The archive is rejected before `extract_fn` is called if it exceeds a limit. The limits
/// apply to all entries in the archive, including the ones `extract_fn` skips.
///
/// # Arguments
/// * `src_reader` - Reader containing the encrypted archive data
/// * `dest` - Path to the destination directory where files will be extracted
/// * `password` - Password to decrypt the archive
/// * `limits` - Limits the archive must stay within
/// * `extract_fn` - Custom function to handle each archive entry during extraction
#[cfg(all(feature = "aes256", not(target_arch = "wasm32")))]
pub fn decompress_with_extract_fn_password_and_limits<R: Read + Seek>(
    src_reader: R,
    dest: impl AsRef<Path>,
    password: Password,
    limits: ExtractLimits,
    extract_fn: impl FnMut(&ArchiveEntry, &mut dyn Read, &PathBuf) -> Result<bool, Error>,
) -> Result<(), Error> {
    decompress_impl(src_reader, dest, password, limits, extract_fn)
}

#[cfg(not(target_arch = "wasm32"))]
fn decompress_impl<R: Read + Seek>(
    mut src_reader: R,
    dest: impl AsRef<Path>,
    password: Password,
    limits: ExtractLimits,
    mut extract_fn: impl FnMut(&ArchiveEntry, &mut dyn Read, &PathBuf) -> Result<bool, Error>,
) -> Result<(), Error> {
    use std::io::SeekFrom;

    let pos = src_reader.stream_position()?;
    src_reader.seek(SeekFrom::Start(pos))?;
    let mut seven = limits.open(src_reader, password)?;
    let dest = PathBuf::from(dest.as_ref());
    if !dest.exists() {
        std::fs::create_dir_all(&dest)?;
    }
    seven.for_each_entries(|entry, reader| {
        // A directory entry such as `.` names the destination, which already exists.
        let dest_path =
            if entry.is_directory() && super::entry_path::names_destination(entry.name()) {
                dest.clone()
            } else {
                safe_join(&dest, entry.name())?
            };
        extract_fn(entry, reader, &dest_path)
    })?;

    Ok(())
}

/// Joins an untrusted archive entry name onto `dest` and returns the path to extract the
/// entry to. Use it to build the path for [`default_entry_extract_fn`] or for your own
/// extraction code, for example with a [`BlockDecoder`]. Never join `entry.name()` onto
/// `dest` directly.
///
/// The [`decompress`] helpers call this function for every entry.
///
/// # Errors
/// Returns an error for an entry name that could lead a write outside `dest`
/// (Zip-Slip / CWE-22):
/// - a `..`, root or prefix component. Both `/` and `\` are treated as separators on every
///   platform.
/// - a name without a normal component, such as `""` or `.`, as it names `dest` itself.
/// - on Windows, a component with a colon (drive prefix or alternate data stream), with a
///   trailing dot or space or with a reserved device name such as `CON` or `aux.c`.
/// - a path that names or passes a symbolic link or junction that already exists below
///   `dest`.
///
/// Also returns the I/O error when the metadata of an existing path component below `dest`
/// cannot be read, for example when a component is a file and not a directory.
///
/// # Example
/// ```no_run
/// use std::path::Path;
///
/// use sevenz_rust2::{ArchiveReader, Password, default_entry_extract_fn, safe_join};
///
/// let dest = Path::new("output");
/// let mut reader = ArchiveReader::open("archive.7z", Password::empty()).unwrap();
/// reader
///     .for_each_entries(|entry, data| {
///         let path = safe_join(dest, entry.name())?;
///         default_entry_extract_fn(entry, data, &path)
///     })
///     .unwrap();
/// ```
#[cfg(not(target_arch = "wasm32"))]
pub fn safe_join(dest: &Path, entry_name: &str) -> Result<PathBuf, Error> {
    let relative =
        super::entry_path::entry_relative_path(entry_name, cfg!(windows)).map_err(Error::other)?;
    let path = dest.join(&relative);
    if !path.starts_with(dest) {
        return Err(Error::other(format!(
            "unsafe entry path escapes destination: {entry_name}"
        )));
    }

    let mut current = dest.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(Error::other(format!(
                    "entry path contains a link: {}",
                    current.to_string_lossy()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(path)
}

/// Default extraction function that handles standard file and directory extraction.
///
/// # Security
/// `dest` must already be a path you have validated as staying inside your destination
/// directory. Build it with [`safe_join`]. This function only rejects `..` components as a
/// last line of defense. It receives the already-joined path and cannot detect an entry
/// name that discarded the destination root (`root.join("/etc/x")` == `/etc/x`).
///
/// # Arguments
/// * `entry` - Archive entry being processed
/// * `reader` - Reader for the entry's data
/// * `dest` - Destination path for the entry (already validated by the caller)
#[cfg(not(target_arch = "wasm32"))]
pub fn default_entry_extract_fn(
    entry: &ArchiveEntry,
    reader: &mut dyn Read,
    dest: &PathBuf,
) -> Result<bool, Error> {
    use std::{fs::OpenOptions, io::BufWriter, path::Component};

    // Reject any `..` component so a relative-traversal path can never reach a write.
    // (An absolute escape cannot be detected here, as the destination root is unknown.)
    if dest.components().any(|c| c == Component::ParentDir) {
        return Err(Error::other(format!(
            "unsafe entry path contains a parent-directory component: {}",
            dest.to_string_lossy()
        )));
    }

    if entry.is_directory() {
        let dir = dest;
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
        }
    } else {
        let path = dest;
        path.parent().and_then(|p| {
            if !p.exists() {
                std::fs::create_dir_all(p).ok()
            } else {
                None
            }
        });
        if std::fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_dir()) {
            std::fs::remove_file(path)
                .map_err(|e| Error::file_open(e, path.to_string_lossy().to_string()))?;
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        // 7-Zip on Unix stores st_mode in the high 16 bits, flagged by 0x8000.
        #[cfg(unix)]
        if entry.has_windows_attributes && entry.windows_attributes & 0x8000 != 0 {
            use std::os::unix::fs::OpenOptionsExt;
            let st_mode = entry.windows_attributes >> 16;
            // Regular files only; the umask applies and setuid, setgid and sticky bits are dropped.
            if st_mode & 0o170000 == 0o100000 {
                options.mode(st_mode & 0o777);
            }
        }
        let file = options
            .open(path)
            .map_err(|e| Error::file_open(e, path.to_string_lossy().to_string()))?;
        if entry.size() > 0 {
            let mut writer = BufWriter::new(file);
            std::io::copy(reader, &mut writer)?;

            let file = writer.get_mut();
            // The platform's `SystemTime` cannot hold every file time. A time it cannot hold
            // stays unset.
            let mut file_times = FileTimes::new();
            if let Some(time) = entry.access_date().checked_system_time() {
                file_times = file_times.set_accessed(time);
            }
            if let Some(time) = entry.last_modified_date().checked_system_time() {
                file_times = file_times.set_modified(time);
            }
            #[cfg(any(windows, target_os = "macos"))]
            if let Some(time) = entry.creation_date().checked_system_time() {
                file_times = file_times.set_created(time);
            }

            let _ = file.set_times(file_times);
        }
    }

    Ok(true)
}
