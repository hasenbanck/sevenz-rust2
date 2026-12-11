use std::io::{Read, Seek};

use crate::{Archive, ArchiveReader, Error, Password};

/// Limits for the extraction helpers, for extracting untrusted archives.
///
/// The size and entry limits are checked against what the archive header declares, before
/// anything is written to the destination. The decoder never hands out more data for an entry
/// than its declared size, so the declared total size bounds the file data that is extracted.
/// Parent directories that are created for nested entry names are not counted as entries.
///
/// The memory limit bounds the header with its parsed metadata and the decoder dictionaries
/// and models, see [`ArchiveReader::new_with_memory_limit`]. It is applied while the header is
/// read, so it also protects the size and entry checks.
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

    /// Sets the maximum memory in KiB for the header with its parsed metadata and for each
    /// decoder's dictionary or model.
    pub const fn max_memory_kb(mut self, kb: usize) -> Self {
        self.max_memory_kb = Some(kb);
        self
    }

    pub(crate) fn open<R: Read + Seek>(
        &self,
        src_reader: R,
        password: Password,
    ) -> Result<ArchiveReader<R>, Error> {
        let reader = ArchiveReader::new_with_limits(
            src_reader,
            password,
            self.max_memory_kb
                .unwrap_or(crate::reader::MAX_MEM_LIMIT_KB),
            self.max_entries.unwrap_or(usize::MAX),
        )?;
        self.check(reader.archive())?;
        Ok(reader)
    }

    fn check(&self, archive: &Archive) -> Result<(), Error> {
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
