use std::{
    cell::{Cell, RefCell},
    fs::File,
    io,
    io::{Read, Seek, SeekFrom},
    num::NonZeroUsize,
    rc::Rc,
    sync::OnceLock,
};

use crc32fast::Hasher;
use lzma_rust2::filter::bcj2::Bcj2Reader;

use crate::{
    ByteReader, Password,
    archive::*,
    bitset::BitSet,
    block::*,
    decoder::{DecoderMemory, add_decoder, charge_bcj2},
    error::Error,
};

pub(crate) const MAX_MEM_LIMIT_KB: usize = usize::MAX / 1024;
/// The size an inner coder of a block may declare beyond twice the block output.
const MAX_INNER_CODER_SURPLUS: u64 = 64 * 1024;
/// The header bytes an entry limit allows for each entry. A name holds at most 32,767 UTF-16
/// units on Windows.
const MAX_HEADER_BYTES_PER_ENTRY: usize = 64 * 1024;
/// The header bytes an entry limit allows in addition to those of the entries.
const MAX_HEADER_BYTES_BASE: usize = 1024 * 1024;
/// The memory an entry limit allows the decoders of an encoded header at least. A writer can
/// choose a dictionary larger than the header.
const MIN_HEADER_DECODER_BYTES: usize = 64 * 1024 * 1024;

/// Upper bound for eagerly pre-allocating an output buffer from an archive-declared
/// (untrusted) uncompressed size. The buffer still grows to the real size as data is
/// read; this only stops a tiny archive from forcing a huge up-front allocation.
const MAX_PREALLOC_BYTES: usize = 4 << 20;

/// The window at the end of an archive that the search for an end header reads.
const END_HEADER_SEARCH_LIMIT: u64 = 512;

/// The decoder nests one reader for each coder of a block. 7-Zip accepts at most 64 coders in a
/// block.
const MAX_BLOCK_CODERS: usize = 64;

/// The bind pair lookups of a block scan all of its streams. 7-Zip accepts at most 64 input
/// streams in a block.
const MAX_BLOCK_IN_STREAMS: u64 = 64;

/// Controls archive entry iteration after an entry callback returns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryDecision {
    /// Drain any unread data, validate the current entry, and continue
    /// with the next entry.
    Continue,
    /// Abandon the remainder of the current compression block and continue
    /// with the next independent block.
    ///
    /// Later entries in the same solid block are skipped. Unread data in the
    /// abandoned block is not drained or validated. For a streamless entry
    /// without an owning block, this has the same effect as `Continue`.
    SkipBlock,
    /// Stop iterating over the archive without draining or validating
    /// unread data.
    Stop,
}

pub struct BoundedReader<R: Read> {
    inner: R,
    remain: u64,
}

impl<R: Read> BoundedReader<R> {
    pub fn new(inner: R, max_size: u64) -> Self {
        Self {
            inner,
            remain: max_size,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remain == 0 {
            return Ok(0);
        }
        let bound = usize::try_from(self.remain).map_or(buf.len(), |r| buf.len().min(r));
        let size = self.inner.read(&mut buf[..bound])?;
        self.remain -= size as u64;
        Ok(size)
    }
}

/// The parts of a block that stay the same while the decoder resolves its coder graph.
struct CoderGraph<'a, 'r, R> {
    block: &'a Block,
    sources: &'a [SharedBoundedReader<'r, R>],
    coder_to_stream_map: &'a [usize],
    password: &'a Password,
    thread_count: u32,
    memory: DecoderMemory,
}

/// A special reader that shares it's inner reader with other instances and
/// needs to re-seek every read operation.
#[derive(Debug)]
pub(crate) struct SharedBoundedReader<'a, R> {
    inner: Rc<RefCell<&'a mut R>>,
    cur: u64,
    bounds: (u64, u64),
}

impl<'a, R> Clone for SharedBoundedReader<'a, R> {
    fn clone(&self) -> Self {
        Self {
            inner: Rc::clone(&self.inner),
            cur: self.cur,
            bounds: self.bounds,
        }
    }
}

impl<'a, R: Read + Seek> Seek for SharedBoundedReader<'a, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new_pos = match pos {
            SeekFrom::Start(pos) => self.bounds.0 as i64 + pos as i64,
            SeekFrom::End(pos) => self.bounds.1 as i64 + pos,
            SeekFrom::Current(pos) => self.cur as i64 + pos,
        };
        if new_pos < 0 {
            return Err(io::Error::other("SeekBeforeStart"));
        }
        self.cur = new_pos as u64;
        self.inner.borrow_mut().seek(SeekFrom::Start(self.cur))
    }
}

impl<'a, R: Read + Seek> Read for SharedBoundedReader<'a, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cur >= self.bounds.1 {
            return Ok(0);
        }

        let mut inner = self.inner.borrow_mut();

        inner.seek(SeekFrom::Start(self.cur))?;

        let remain = self.bounds.1 - self.cur;
        let bound = usize::try_from(remain).map_or(buf.len(), |r| buf.len().min(r));
        let size = inner.read(&mut buf[..bound])?;
        self.cur += size as u64;
        Ok(size)
    }
}

impl<'a, R: Read + Seek> SharedBoundedReader<'a, R> {
    fn new(inner: Rc<RefCell<&'a mut R>>, bounds: (u64, u64)) -> Self {
        Self {
            inner,
            cur: bounds.0,
            bounds,
        }
    }
}

struct Crc32VerifyingReader<R> {
    inner: R,
    crc_digest: Hasher,
    expected_value: u64,
    remaining: u64,
    mismatch: bool,
}

impl<R: Read> Crc32VerifyingReader<R> {
    fn new(inner: R, remaining: u64, expected_value: u64) -> Self {
        Self {
            inner,
            crc_digest: Hasher::new(),
            expected_value,
            remaining,
            mismatch: false,
        }
    }
}

impl<R: Read> Read for Crc32VerifyingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.mismatch {
            return Err(io::Error::other(Error::ChecksumVerificationFailed));
        }
        if self.remaining == 0 {
            return Ok(0);
        }
        let size = self.inner.read(buf)?;
        if size > 0 {
            self.remaining = self.remaining.saturating_sub(size as u64);
            self.crc_digest.update(&buf[..size]);
        }
        if self.remaining == 0 {
            let d = std::mem::replace(&mut self.crc_digest, Hasher::new()).finalize();
            if d as u64 != self.expected_value {
                self.mismatch = true;
                return Err(std::io::Error::other(Error::ChecksumVerificationFailed));
            }
        }
        Ok(size)
    }
}

/// Verify the CRC over an archive-declared prefix without using that declared
/// size as an output bound. A mismatch is reported only after the underlying
/// decoder reaches EOF so callers can consume and scan every byte first.
struct Crc32VerifyingPassthroughReader<R> {
    inner: R,
    crc_digest: Hasher,
    expected_value: u64,
    remaining: u64,
    mismatch: bool,
}

impl<R: Read> Crc32VerifyingPassthroughReader<R> {
    fn new(inner: R, remaining: u64, expected_value: u64) -> Self {
        Self {
            inner,
            crc_digest: Hasher::new(),
            expected_value,
            remaining,
            mismatch: false,
        }
    }
}

impl<R: Read> Read for Crc32VerifyingPassthroughReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = if self.remaining == 0 {
            self.inner.read(buf)?
        } else {
            let bound = buf
                .len()
                .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
            let size = self.inner.read(&mut buf[..bound])?;
            if size == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "decoded data shorter than declared CRC size",
                ));
            }
            self.remaining -= size as u64;
            self.crc_digest.update(&buf[..size]);
            if self.remaining == 0 {
                let digest = std::mem::replace(&mut self.crc_digest, Hasher::new()).finalize();
                self.mismatch = digest as u64 != self.expected_value;
            }
            size
        };

        if size == 0 && self.mismatch {
            return Err(io::Error::other(Error::ChecksumVerificationFailed));
        }
        Ok(size)
    }
}

#[derive(Clone, Copy)]
enum DeclaredSizePolicy {
    /// Treat the declared size as the boundary between entries in a solid block.
    Bounded,
    /// Probe after the declared size and reject any surplus without exposing it.
    RejectSurplus,
    /// Expose surplus output, then report a size mismatch after decoder EOF.
    ExposeSurplus,
}

/// Read an entry according to its declared-size policy. An early end of the
/// decoder is always an error.
struct DeclaredSizeReader<'a, R> {
    inner: R,
    remaining: u64,
    policy: &'a Cell<DeclaredSizePolicy>,
    surplus_seen: bool,
}

impl<R: Read> Read for DeclaredSizeReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            match self.policy.get() {
                DeclaredSizePolicy::Bounded => return Ok(0),
                DeclaredSizePolicy::RejectSurplus => {
                    if self.surplus_seen {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "decoded data exceeds declared size",
                        ));
                    }
                    return match self.inner.read(&mut [0u8; 1])? {
                        0 => Ok(0),
                        _ => Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "decoded data exceeds declared size",
                        )),
                    };
                }
                DeclaredSizePolicy::ExposeSurplus => {
                    let size = self.inner.read(buf)?;
                    if size > 0 {
                        self.surplus_seen = true;
                        return Ok(size);
                    }
                    if self.surplus_seen {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "decoded data exceeds declared size",
                        ));
                    }
                    return Ok(0);
                }
            }
        }

        let bound = buf
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let size = self.inner.read(&mut buf[..bound])?;
        if size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "decoded data shorter than declared size",
            ));
        }
        self.remaining -= size as u64;
        Ok(size)
    }
}

struct CountingReader<R> {
    inner: R,
    count: u64,
    failure: Option<io::Error>,
}

impl<R> CountingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            count: 0,
            failure: None,
        }
    }
}

fn copy_io_error(error: &io::Error) -> io::Error {
    match error.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::new(error.kind(), error.to_string()),
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(error) = &self.failure {
            return Err(copy_io_error(error));
        }
        let size = match self.inner.read(buf) {
            Ok(size) => size,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(error) => {
                self.failure = Some(copy_io_error(&error));
                return Err(error);
            }
        };
        self.count = self
            .count
            .checked_add(size as u64)
            .ok_or_else(|| io::Error::other("decoded size overflow"))?;
        Ok(size)
    }
}

// BCJ2 needs its declared output length for framing. Verify complete input
// consumption before reporting EOF so that a falsely short declaration cannot
// silently discard buffered data or bytes in any of the four input streams.
struct Bcj2VerifyingReader<R> {
    inner: Option<Bcj2Reader<R>>,
    failure: Option<io::Error>,
}

impl<R> Bcj2VerifyingReader<R> {
    fn new(inputs: Vec<R>, uncompressed_size: u64) -> Self {
        Self {
            inner: Some(Bcj2Reader::new(inputs, uncompressed_size)),
            failure: None,
        }
    }
}

impl<R: Read> Read for Bcj2VerifyingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(error) = &self.failure {
            return Err(copy_io_error(error));
        }
        let Some(reader) = self.inner.as_mut() else {
            return Ok(0);
        };
        let size = reader.read(buf)?;
        if size != 0 {
            return Ok(size);
        }
        // Finish on the next read, after the last output has reached the
        // caller. Our inputs are already confined to their archive streams.
        if let Some(reader) = self.inner.take()
            && let Err(error) = reader.finish()
        {
            self.failure = Some(copy_io_error(&error));
            return Err(error);
        }
        Ok(0)
    }
}

impl Archive {
    /// Open 7z file under specified `path`.
    #[inline]
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Archive, Error> {
        Self::open_with_password(path, &Password::empty())
    }

    /// Open an encrypted 7z file under specified `path` with `password`.
    ///
    /// # Parameters
    /// - `reader`   - the path to the 7z file
    /// - `password` - archive password encoded in utf16 little endian
    #[inline]
    pub fn open_with_password(
        path: impl AsRef<std::path::Path>,
        password: &Password,
    ) -> Result<Archive, Error> {
        let mut file = File::open(path)?;
        Self::read(&mut file, password)
    }

    /// Read 7z file archive info use the specified `reader`.
    ///
    /// # Parameters
    /// - `reader`   - the reader of the 7z filr archive
    /// - `password` - archive password encoded in utf16 little endian
    ///
    /// # Example
    ///
    /// ```no_run
    /// use std::{
    ///     fs::File,
    ///     io::{Read, Seek},
    /// };
    ///
    /// use sevenz_rust2::*;
    ///
    /// let mut reader = File::open("example.7z").unwrap();
    ///
    /// let password = Password::from("the password");
    /// let archive = Archive::read(&mut reader, &password).unwrap();
    ///
    /// for entry in &archive.files {
    ///     println!("{}", entry.name());
    /// }
    /// ```
    pub fn read<R: Read + Seek>(reader: &mut R, password: &Password) -> Result<Archive, Error> {
        Self::read_with_memory_limit(reader, password, MAX_MEM_LIMIT_KB)
    }

    /// Reads archive metadata with a memory limit in KiB.
    ///
    /// The limit applies separately to the header with its parsed metadata
    /// and to each decoder dictionary/model. It is not a bound on total process memory.
    pub fn read_with_memory_limit<R: Read + Seek>(
        reader: &mut R,
        password: &Password,
        memory_limit_kb: usize,
    ) -> Result<Archive, Error> {
        Self::read_with_limits(reader, password, memory_limit_kb, usize::MAX)
    }

    /// Reads archive metadata with a memory limit in KiB and a limit on the number of
    /// entries. The entry limit is checked before the entries are allocated.
    pub(crate) fn read_with_limits<R: Read + Seek>(
        reader: &mut R,
        password: &Password,
        memory_limit_kb: usize,
        max_entries: usize,
    ) -> Result<Archive, Error> {
        let limits = HeaderLimits::new(memory_limit_kb, max_entries);
        let reader_len = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(0))?;

        let mut signature = [0; 6];
        reader.read_exact(&mut signature)?;
        if signature != SEVEN_Z_SIGNATURE {
            return Err(Error::BadSignature(signature));
        }
        let mut versions = [0; 2];
        reader.read_exact(&mut versions)?;
        let version_major = versions[0];
        let version_minor = versions[1];
        if version_major != 0 {
            return Err(Error::UnsupportedVersion {
                major: version_major,
                minor: version_minor,
            });
        }

        let start_header_crc = reader.read_u32()?;

        let header_valid = if start_header_crc == 0 {
            let current_position = reader.stream_position()?;
            let mut buf = [0; 20];
            reader.read_exact(&mut buf)?;
            reader.seek(SeekFrom::Start(current_position))?;
            buf.iter().any(|a| *a != 0)
        } else {
            true
        };
        if header_valid {
            let start_header = Self::read_start_header(reader, start_header_crc)?;
            Self::init_archive(reader, start_header, password, true, 1, limits)
        } else {
            Self::try_to_locate_end_header(reader, reader_len, password, 1, limits)
        }
    }

    fn read_start_header<R: Read>(
        reader: &mut R,
        start_header_crc: u32,
    ) -> Result<StartHeader, Error> {
        let mut buf = [0; 20];
        reader.read_exact(&mut buf)?;
        let crc32 = crc32fast::hash(&buf);
        if crc32 != start_header_crc {
            return Err(Error::ChecksumVerificationFailed);
        }
        let mut buf_read = buf.as_slice();
        let offset = buf_read.read_u64()?;

        let size = buf_read.read_u64()?;
        let crc = buf_read.read_u32()?;
        Ok(StartHeader {
            next_header_offset: offset,
            next_header_size: size,
            next_header_crc: crc as u64,
        })
    }

    fn read_header<R: Read + Seek>(
        header: &mut R,
        archive: &mut Archive,
        limits: &mut HeaderLimits,
    ) -> Result<(), Error> {
        let mut nid = header.read_u8()?;
        if nid == K_ARCHIVE_PROPERTIES {
            Self::read_archive_properties(header, limits)?;
            nid = header.read_u8()?;
        }

        if nid == K_ADDITIONAL_STREAMS_INFO {
            return Err(Error::other("Additional streams unsupported"));
        }
        if nid == K_MAIN_STREAMS_INFO {
            Self::read_streams_info(header, archive, limits)?;
            nid = header.read_u8()?;
        }
        if nid == K_FILES_INFO {
            Self::read_files_info(header, archive, limits)?;
            nid = header.read_u8()?;
        } else if !archive.blocks.is_empty() {
            // The stream map is built from the files info. Without it, blocks cannot be
            // mapped to entries.
            return Err(Error::other("Header has streams but no files info"));
        }
        if nid != K_END {
            return Err(Error::BadTerminatedHeader(nid));
        }

        Ok(())
    }

    fn read_archive_properties<R: Read + Seek>(
        header: &mut R,
        limits: &HeaderLimits,
    ) -> Result<(), Error> {
        let mut nid = header.read_u8()?;
        while nid != K_END {
            // Bound the skip length against the buffer: an unbounded value cast to `i64`
            // could go negative and seek backwards, re-reading the same bytes forever.
            let property_size = limits.count(
                read_variable_u64(header)?,
                "propertySize exceeds the available input",
            )?;
            header.seek(SeekFrom::Current(property_size as i64))?;
            nid = header.read_u8()?;
        }
        Ok(())
    }

    /// Locates the end header of an archive whose start header is zero. A writer leaves the
    /// start header zero when it stops after the end header and before it fills in the start
    /// header. The end header ends the file with `K_END`. It starts with `K_ENCODED_HEADER,
    /// K_PACK_INFO` or `K_HEADER, K_MAIN_STREAMS_INFO` within the last `END_HEADER_SEARCH_LIMIT`
    /// bytes. The last match is the only candidate. This bounds the work to one header parse.
    fn try_to_locate_end_header<R: Read + Seek>(
        reader: &mut R,
        reader_len: u64,
        password: &Password,
        thread_count: u32,
        limits: HeaderLimits,
    ) -> Result<Self, Error> {
        let not_found = || Error::other("Start header corrupt and unable to guess end header");

        let data_len = reader_len
            .checked_sub(SIGNATURE_HEADER_SIZE)
            .ok_or_else(not_found)?;
        let window_len = data_len.min(END_HEADER_SEARCH_LIMIT);
        let mut window = [0u8; END_HEADER_SEARCH_LIMIT as usize];
        let window = &mut window[..window_len as usize];
        reader.seek(SeekFrom::Start(reader_len - window_len))?;
        reader.read_exact(window)?;

        if window.last() != Some(&K_END) {
            return Err(not_found());
        }
        let start = window
            .windows(2)
            .rposition(|pair| {
                matches!(
                    (pair[0], pair[1]),
                    (K_ENCODED_HEADER, K_PACK_INFO) | (K_HEADER, K_MAIN_STREAMS_INFO)
                )
            })
            .ok_or_else(not_found)?;

        let next_header_size = window_len - start as u64;
        let start_header = StartHeader {
            next_header_offset: data_len - next_header_size,
            next_header_size,
            next_header_crc: 0,
        };
        Self::init_archive(reader, start_header, password, false, thread_count, limits)
    }

    fn init_archive<R: Read + Seek>(
        reader: &mut R,
        start_header: StartHeader,
        password: &Password,
        verify_crc: bool,
        thread_count: u32,
        mut limits: HeaderLimits,
    ) -> Result<Self, Error> {
        // Bound the declared next-header size against the actual file length before allocating.
        let reader_len = reader.seek(SeekFrom::End(0))?;
        if start_header.next_header_size > usize::MAX as u64
            || start_header.next_header_size > reader_len
        {
            return Err(Error::other("Cannot handle next_header_size"));
        }

        let next_header_size_int = start_header.next_header_size as usize;
        limits.check_header_size(next_header_size_int)?;
        limits.charge(next_header_size_int)?;

        // Bound the header position too: `next_header_offset` is an unbounded `u64`, so the
        // addition can overflow (a panic under overflow checks) and any value past the file
        // end is invalid anyway.
        let header_pos = SIGNATURE_HEADER_SIZE
            .checked_add(start_header.next_header_offset)
            .filter(|pos| *pos <= reader_len)
            .ok_or_else(|| Error::other("next header offset out of range"))?;
        reader.seek(SeekFrom::Start(header_pos))?;

        let mut buf = try_vec(next_header_size_int, 0)?;
        reader.read_exact(&mut buf)?;
        if verify_crc && crc32fast::hash(&buf) as u64 != start_header.next_header_crc {
            return Err(Error::NextHeaderCrcMismatch);
        }

        let mut archive = Archive {
            memory_limit_kb: limits.memory_limit_kb,
            ..Archive::default()
        };
        // 7-Zip writes no header for an archive without entries.
        if buf.is_empty() {
            return Ok(archive);
        }
        let mut buf_reader = buf.as_slice();
        let mut nid = buf_reader.read_u8()?;
        let mut header = if nid == K_ENCODED_HEADER {
            limits.len = next_header_size_int;
            let memory_limit_kb = limits.header_decoder_limit_kb();
            let (mut out_reader, buf_size) = Self::read_encoded_header(
                &mut buf_reader,
                reader,
                &mut archive,
                password,
                &mut limits,
                thread_count,
                memory_limit_kb,
            )?;
            buf = Vec::new();
            limits.release(next_header_size_int);
            let header_size = usize::try_from(buf_size).unwrap_or(usize::MAX);
            limits.check_header_size(header_size)?;
            limits.charge(header_size)?;
            read_decoded_header(&mut out_reader, header_size, &mut buf)
                .map_err(|e| Error::bad_password(e, !password.is_empty()))?;
            if buf.len() != header_size {
                return Err(Error::bad_password(
                    io::Error::from(io::ErrorKind::UnexpectedEof),
                    !password.is_empty(),
                ));
            }
            // The decoded header replaces the streams info of the encoded header.
            drop(out_reader);
            archive = Archive {
                memory_limit_kb: limits.memory_limit_kb,
                ..Archive::default()
            };
            limits.reset(buf.len());
            buf_reader = buf.as_slice();
            nid = buf_reader.read_u8()?;
            buf_reader
        } else {
            buf_reader
        };
        limits.len = header.len();
        let mut header = std::io::Cursor::new(&mut header);
        if nid == K_HEADER {
            Self::read_header(&mut header, &mut archive, &mut limits)?;
        } else {
            return Err(Error::other("Broken or unsupported archive: no Header"));
        }

        archive.is_solid = archive
            .blocks
            .iter()
            .any(|block| block.num_unpack_sub_streams > 1);

        Ok(archive)
    }

    fn read_encoded_header<'r, R: Read, RI: 'r + Read + Seek>(
        header: &mut R,
        reader: &'r mut RI,
        archive: &mut Archive,
        password: &Password,
        limits: &mut HeaderLimits,
        thread_count: u32,
        memory_limit_kb: usize,
    ) -> Result<(Box<dyn Read + 'r>, u64), Error> {
        Self::read_streams_info(header, archive, limits)?;
        let block = archive
            .blocks
            .first()
            .ok_or(Error::other("no blocks, can't read encoded header"))?;
        let first_pack_stream_index = 0;
        let block_offset = SIGNATURE_HEADER_SIZE
            .checked_add(archive.pack_pos)
            .ok_or_else(|| Error::other("pack position out of range"))?;
        if archive.pack_sizes.is_empty() {
            return Err(Error::other("no packed streams, can't read encoded header"));
        }

        reader.seek(SeekFrom::Start(block_offset))?;
        let coder_len = block.coders.len();
        let unpack_size = block.get_unpack_size();
        let pack_size = archive.pack_sizes[first_pack_stream_index];
        let input_reader = BoundedReader::new(reader, pack_size);
        let mut decoder: Box<dyn Read> = Box::new(input_reader);
        let memory = DecoderMemory::for_header(memory_limit_kb);
        let mut decoder = if coder_len > 0 {
            for (position, (index, coder)) in block.ordered_coder_iter().enumerate() {
                if coder.num_in_streams != 1 || coder.num_out_streams != 1 {
                    return Err(Error::other(
                        "Multi input/output stream coders are not yet supported",
                    ));
                }
                let coder_unpack_size = block.get_unpack_size_at_index(index);
                let next = add_decoder(
                    decoder,
                    coder_unpack_size,
                    coder,
                    password,
                    &memory,
                    thread_count,
                )?;
                decoder = bound_inner_coder(next, coder_unpack_size, position + 1 < coder_len);
            }
            decoder
        } else {
            decoder
        };
        // An encoded header stores its CRC in the block or in the SubStreamsInfo. A wrong password
        // can decrypt the header to bytes that decode without an error. The CRC then reports the
        // wrong password, and it also detects a damaged compressed header.
        let header_crc = if block.has_crc {
            Some(block.crc)
        } else {
            archive
                .sub_streams_info
                .as_ref()
                .filter(|info| block.num_unpack_sub_streams == 1 && info.has_crc.contains(0))
                .and_then(|info| info.crcs.first().copied())
        };
        if let Some(crc) = header_crc {
            decoder = Box::new(Crc32VerifyingReader::new(decoder, unpack_size, crc));
        }

        Ok((decoder, unpack_size))
    }

    fn read_streams_info<R: Read>(
        header: &mut R,
        archive: &mut Archive,
        limits: &mut HeaderLimits,
    ) -> Result<(), Error> {
        let mut nid = header.read_u8()?;
        if nid == K_PACK_INFO {
            Self::read_pack_info(header, archive, limits)?;
            nid = header.read_u8()?;
        }

        if nid == K_UNPACK_INFO {
            Self::read_unpack_info(header, archive, limits)?;
            nid = header.read_u8()?;
        } else {
            archive.blocks.clear();
        }
        if nid == K_SUB_STREAMS_INFO {
            Self::read_sub_streams_info(header, archive, limits)?;
            nid = header.read_u8()?;
        }
        if nid != K_END {
            return Err(Error::BadTerminatedStreamsInfo(nid));
        }

        Ok(())
    }

    fn read_files_info<R: Read + Seek>(
        header: &mut R,
        archive: &mut Archive,
        limits: &mut HeaderLimits,
    ) -> Result<(), Error> {
        let num_files = limits.count(
            read_variable_u64(header)?,
            "num files exceeds the available input",
        )?;
        if num_files > limits.max_entries {
            return Err(Error::EntryLimitExceeded {
                max: limits.max_entries,
                actual: num_files,
            });
        }
        let mut files: Vec<ArchiveEntry> = limits.vec(num_files, Default::default())?;

        let mut is_empty_stream: Option<BitSet> = None;
        // The number of set bits in `is_empty_stream`. A count of the bits on every empty file
        // or anti property would cost a pass over all files for each repeated property.
        let mut num_empty_streams = 0;
        let mut is_empty_file: Option<BitSet> = None;
        let mut is_anti: Option<BitSet> = None;
        loop {
            let prop_type = header.read_u8()?;
            if prop_type == 0 {
                break;
            }
            let size = read_variable_u64(header)?;
            match prop_type {
                K_EMPTY_STREAM => {
                    let bits = read_bits(header, num_files, limits)?;
                    num_empty_streams = bits.len();
                    is_empty_stream = Some(bits);
                }
                K_EMPTY_FILE => {
                    if is_empty_stream.is_none() {
                        return Err(Error::other(
                            "Header format error: kEmptyStream must appear before kEmptyFile",
                        ));
                    }
                    is_empty_file = Some(read_bits(header, num_empty_streams, limits)?);
                }
                K_ANTI => {
                    if is_empty_stream.is_none() {
                        return Err(Error::other(
                            "Header format error: kEmptyStream must appear before kEmptyFile",
                        ));
                    }
                    is_anti = Some(read_bits(header, num_empty_streams, limits)?);
                }
                K_NAME => {
                    let external = header.read_u8()?;
                    if external != 0 {
                        return Err(Error::other("Not implemented:external != 0"));
                    }
                    // A zero `size` would underflow `size - 1`; reject it explicitly.
                    if size == 0 || (size - 1) & 1 != 0 {
                        return Err(Error::other("file names length invalid"));
                    }

                    let size =
                        limits.count(size, "file names length exceeds the available input")?;
                    // let mut names = vec![0u8; size - 1];
                    // header.read_exact(&mut names)?;
                    let names_reader = NamesReader::new(header, size - 1, limits);

                    let mut next_file = 0;
                    for s in names_reader {
                        // The names blob is an independent length, so it can yield more
                        // names than `num_files`. Bail with an error instead of letting
                        // `files[next_file]` panic with an out-of-bounds index.
                        if next_file >= files.len() {
                            return Err(Error::other("Error parsing file names"));
                        }
                        files[next_file].name = s?;
                        next_file += 1;
                    }

                    if next_file != files.len() {
                        return Err(Error::other("Error parsing file names"));
                    }
                }
                K_C_TIME => {
                    let times_defined = read_all_or_bits(header, num_files, limits)?;
                    let external = header.read_u8()?;
                    if external != 0 {
                        return Err(Error::ExternalUnsupported);
                    }
                    for (i, file) in files.iter_mut().enumerate() {
                        file.has_creation_date = times_defined.contains(i);
                        if file.has_creation_date {
                            file.creation_date = header.read_u64()?.into();
                        }
                    }
                }
                K_A_TIME => {
                    let times_defined = read_all_or_bits(header, num_files, limits)?;
                    let external = header.read_u8()?;
                    if external != 0 {
                        return Err(Error::ExternalUnsupported);
                    }
                    for (i, file) in files.iter_mut().enumerate() {
                        file.has_access_date = times_defined.contains(i);
                        if file.has_access_date {
                            file.access_date = header.read_u64()?.into();
                        }
                    }
                }
                K_M_TIME => {
                    let times_defined = read_all_or_bits(header, num_files, limits)?;
                    let external = header.read_u8()?;
                    if external != 0 {
                        return Err(Error::ExternalUnsupported);
                    }
                    for (i, file) in files.iter_mut().enumerate() {
                        file.has_last_modified_date = times_defined.contains(i);
                        if file.has_last_modified_date {
                            file.last_modified_date = header.read_u64()?.into();
                        }
                    }
                }
                K_WIN_ATTRIBUTES => {
                    let times_defined = read_all_or_bits(header, num_files, limits)?;
                    let external = header.read_u8()?;
                    if external != 0 {
                        return Err(Error::ExternalUnsupported);
                    }
                    for (i, file) in files.iter_mut().enumerate() {
                        file.has_windows_attributes = times_defined.contains(i);
                        if file.has_windows_attributes {
                            file.windows_attributes = header.read_u32()?;
                        }
                    }
                }
                K_START_POS => return Err(Error::other("kStartPos is unsupported, please report")),
                K_DUMMY => {
                    // Bound the skip against the buffer: an unbounded value cast to `i64`
                    // could go negative and seek backwards, re-reading the same bytes forever.
                    let skip = limits
                        .count(size, "files-info property size exceeds the available input")?;
                    header.seek(SeekFrom::Current(skip as i64))?;
                }
                _ => {
                    let skip = limits
                        .count(size, "files-info property size exceeds the available input")?;
                    header.seek(SeekFrom::Current(skip as i64))?;
                }
            };
        }

        let mut non_empty_file_counter = 0;
        let mut empty_file_counter = 0;
        for (i, file) in files.iter_mut().enumerate() {
            file.has_stream = is_empty_stream
                .as_ref()
                .map(|s| !s.contains(i))
                .unwrap_or(true);
            if file.has_stream {
                let sub_stream_info = if let Some(s) = archive.sub_streams_info.as_ref() {
                    s
                } else {
                    return Err(Error::other(
                        "Archive contains file with streams but no subStreamsInfo",
                    ));
                };
                file.is_directory = false;
                file.is_anti_item = false;
                // The count of streamed files and `total_unpack_streams` are independent
                // header quantities. Reject a mismatch instead of indexing out of bounds.
                let (Some(&crc), Some(&size)) = (
                    sub_stream_info.crcs.get(non_empty_file_counter),
                    sub_stream_info.unpack_sizes.get(non_empty_file_counter),
                ) else {
                    return Err(Error::other(
                        "Archive declares more streamed files than sub-streams",
                    ));
                };
                file.has_crc = sub_stream_info.has_crc.contains(non_empty_file_counter);
                file.crc = crc;
                file.size = size;
                non_empty_file_counter += 1;
            } else {
                file.is_directory = if let Some(s) = &is_empty_file {
                    !s.contains(empty_file_counter)
                } else {
                    true
                };
                file.is_anti_item = is_anti
                    .as_ref()
                    .map(|s| s.contains(empty_file_counter))
                    .unwrap_or(false);
                file.has_crc = false;
                file.size = 0;
                empty_file_counter += 1;
            }
        }
        // Each sub-stream belongs to exactly one file with a stream, in order. A surplus
        // sub-stream shifts the data of every later file onto the wrong entry.
        let num_sub_streams = archive
            .sub_streams_info
            .as_ref()
            .map_or(0, |info| info.unpack_sizes.len());
        if non_empty_file_counter != num_sub_streams {
            return Err(Error::other(
                "Archive declares fewer streamed files than sub-streams",
            ));
        }
        archive.files = files;

        Self::calculate_stream_map(archive, limits)?;
        Ok(())
    }

    fn calculate_stream_map(archive: &mut Archive, limits: &mut HeaderLimits) -> Result<(), Error> {
        let mut stream_map = StreamMap::default();

        let mut next_block_pack_stream_index = 0;
        let num_blocks = archive.blocks.len();
        stream_map.block_first_pack_stream_index = limits.vec(num_blocks, 0)?;
        for i in 0..num_blocks {
            stream_map.block_first_pack_stream_index[i] = next_block_pack_stream_index;
            // A block's pack-stream span `[first .. first + packed_streams.len())` is later
            // used to slice `pack_stream_offsets`/`pack_sizes` in `build_decode_stack{,2}`.
            // Reject a block whose span runs past the available pack streams instead of
            // panicking there.
            next_block_pack_stream_index = next_block_pack_stream_index
                .checked_add(archive.blocks[i].packed_streams.len())
                .ok_or_else(|| Error::other("pack stream index overflow"))?;
            if next_block_pack_stream_index > archive.pack_sizes.len() {
                return Err(Error::other(
                    "block references pack streams beyond the available pack sizes",
                ));
            }
        }

        // `SubStreamsInfo` is indexed by the running sub-stream count over all
        // blocks. Record each block's first index here so `build_decode_stack`
        // does not re-sum the preceding blocks every time it opens one, which
        // made extracting an archive of many non-solid blocks quadratic.
        let mut next_sub_stream_index: usize = 0;
        stream_map.block_first_sub_stream_index = limits.vec(num_blocks, 0)?;
        for i in 0..num_blocks {
            stream_map.block_first_sub_stream_index[i] = next_sub_stream_index;
            next_sub_stream_index = next_sub_stream_index
                .checked_add(archive.blocks[i].num_unpack_sub_streams)
                .ok_or_else(|| Error::other("sub-stream index overflow"))?;
        }

        let mut next_pack_stream_offset: u64 = 0;
        let num_pack_sizes = archive.pack_sizes.len();
        stream_map.pack_stream_offsets = limits.vec(num_pack_sizes, 0)?;
        for i in 0..num_pack_sizes {
            stream_map.pack_stream_offsets[i] = next_pack_stream_offset;
            next_pack_stream_offset = next_pack_stream_offset
                .checked_add(archive.pack_sizes[i])
                .ok_or_else(|| Error::other("pack stream offset overflow"))?;
        }

        stream_map.block_first_file_index = limits.vec(num_blocks, 0)?;
        stream_map.block_end_file_index = limits.vec(num_blocks, 0)?;
        stream_map.file_block_index = limits.vec(archive.files.len(), None)?;
        let mut next_block_index = 0;
        let mut next_block_unpack_stream_index = 0;
        for i in 0..archive.files.len() {
            if !archive.files[i].has_stream && next_block_unpack_stream_index == 0 {
                stream_map.file_block_index[i] = None;
                continue;
            }
            if next_block_unpack_stream_index == 0 {
                while next_block_index < archive.blocks.len() {
                    stream_map.block_first_file_index[next_block_index] = i;
                    stream_map.block_end_file_index[next_block_index] = i;
                    if archive.blocks[next_block_index].num_unpack_sub_streams > 0 {
                        break;
                    }
                    next_block_index += 1;
                }
                if next_block_index >= archive.blocks.len() {
                    return Err(Error::other("Too few blocks in archive"));
                }
            }
            stream_map.file_block_index[i] = Some(next_block_index);
            stream_map.block_end_file_index[next_block_index] = i + 1;
            if !archive.files[i].has_stream {
                continue;
            }

            //set `compressed_size` of first file in block
            if stream_map.block_first_file_index[next_block_index] == i {
                let first_pack_stream_index =
                    stream_map.block_first_pack_stream_index[next_block_index];
                let pack_size =
                    *archive
                        .pack_sizes
                        .get(first_pack_stream_index)
                        .ok_or_else(|| {
                            Error::other("block references a pack stream index beyond pack_sizes")
                        })?;

                archive.files[i].compressed_size = pack_size;
            }

            next_block_unpack_stream_index += 1;
            if next_block_unpack_stream_index
                >= archive.blocks[next_block_index].num_unpack_sub_streams
            {
                next_block_index += 1;
                next_block_unpack_stream_index = 0;
            }
        }

        // The sub-stream count is an independent header quantity. Reject a block that
        // declares more sub-streams than there are files from its first file on.
        for (b, block) in archive.blocks.iter().enumerate() {
            let start = stream_map.block_first_file_index[b];
            let end = start
                .checked_add(block.num_unpack_sub_streams)
                .ok_or_else(|| Error::other("block file span overflow"))?;
            if end > archive.files.len() {
                return Err(Error::other(
                    "block declares more sub-streams than the archive has files",
                ));
            }
        }

        archive.stream_map = stream_map;
        Ok(())
    }

    fn read_pack_info<R: Read>(
        header: &mut R,
        archive: &mut Archive,
        limits: &mut HeaderLimits,
    ) -> Result<(), Error> {
        archive.pack_pos = read_variable_u64(header)?;
        let num_pack_streams = limits.count(
            read_variable_u64(header)?,
            "num pack streams exceeds the available input",
        )?;
        limits.check_streams(num_pack_streams, MAX_BLOCK_IN_STREAMS as usize)?;
        let mut nid = header.read_u8()?;
        if nid == K_SIZE {
            archive.pack_sizes = limits.vec(num_pack_streams, 0)?;
            for i in 0..archive.pack_sizes.len() {
                archive.pack_sizes[i] = read_variable_u64(header)?;
            }
            nid = header.read_u8()?;
        }

        if nid == K_CRC {
            archive.pack_crcs_defined = read_all_or_bits(header, num_pack_streams, limits)?;
            archive.pack_crcs = limits.vec(num_pack_streams, 0)?;
            for i in 0..num_pack_streams {
                if archive.pack_crcs_defined.contains(i) {
                    archive.pack_crcs[i] = header.read_u32()? as u64;
                }
            }
            nid = header.read_u8()?;
        }

        if nid != K_END {
            return Err(Error::BadTerminatedPackInfo(nid));
        }

        Ok(())
    }
    fn read_unpack_info<R: Read>(
        header: &mut R,
        archive: &mut Archive,
        limits: &mut HeaderLimits,
    ) -> Result<(), Error> {
        let nid = header.read_u8()?;
        if nid != K_FOLDER {
            return Err(Error::other("Expected kFolder"));
        }
        let num_blocks = limits.count(
            read_variable_u64(header)?,
            "num blocks exceeds the available input",
        )?;
        limits.check_streams(num_blocks, 1)?;

        archive.blocks = limits.with_capacity(num_blocks)?;
        let external = header.read_u8()?;
        if external != 0 {
            return Err(Error::ExternalUnsupported);
        }

        for _ in 0..num_blocks {
            archive.blocks.push(Self::read_block(header, limits)?);
        }

        let nid = header.read_u8()?;
        if nid != K_CODERS_UNPACK_SIZE {
            return Err(Error::other("Expected kCodersUnpackSize"));
        }

        for block in archive.blocks.iter_mut() {
            // `total_output_streams` is bounded in `read_block`, but clamp the eager
            // reservation to the header length as well so it can never over-allocate.
            let tos = block.total_output_streams;
            block.unpack_sizes = limits.with_capacity(tos.min(limits.len))?;
            for _ in 0..tos {
                block.unpack_sizes.push(read_variable_u64(header)?);
            }
            // Filters and encryption add little to the data they pass on. An inner coder that
            // declares far more than the block output decodes data no entry accounts for.
            let max_inner_size = block
                .get_unpack_size()
                .saturating_mul(2)
                .saturating_add(MAX_INNER_CODER_SURPLUS);
            if block.unpack_sizes.iter().any(|&size| size > max_inner_size) {
                return Err(Error::other(
                    "an inner coder declares more than its block output",
                ));
            }
        }

        let mut nid = header.read_u8()?;
        if nid == K_CRC {
            let crcs_defined = read_all_or_bits(header, num_blocks, limits)?;
            for (i, block) in archive.blocks.iter_mut().enumerate().take(num_blocks) {
                if crcs_defined.contains(i) {
                    block.has_crc = true;
                    block.crc = header.read_u32()? as u64;
                } else {
                    block.has_crc = false;
                }
            }
            nid = header.read_u8()?;
        }
        if nid != K_END {
            return Err(Error::BadTerminatedUnpackInfo);
        }

        Ok(())
    }

    fn read_sub_streams_info<R: Read>(
        header: &mut R,
        archive: &mut Archive,
        limits: &mut HeaderLimits,
    ) -> Result<(), Error> {
        for block in archive.blocks.iter_mut() {
            block.num_unpack_sub_streams = 1;
        }
        let mut total_unpack_streams = archive.blocks.len();

        let mut nid = header.read_u8()?;
        if nid == K_NUM_UNPACK_STREAM {
            total_unpack_streams = 0;
            for block in archive.blocks.iter_mut() {
                let num_streams = limits.count(
                    read_variable_u64(header)?,
                    "numStreams exceeds the available input",
                )?;
                block.num_unpack_sub_streams = num_streams;
                // Each sub-stream still consumes header bytes downstream, so the running
                // total stays bounded by the header length. Reject anything larger up front.
                total_unpack_streams += num_streams;
                if total_unpack_streams > limits.len {
                    return Err(Error::other("total unpack streams exceeds available input"));
                }
                limits.check_streams(total_unpack_streams, 1)?;
            }
            nid = header.read_u8()?;
        }

        let mut sub_streams_info = SubStreamsInfo {
            unpack_sizes: limits.vec(total_unpack_streams, 0)?,
            has_crc: limits.bit_set(total_unpack_streams)?,
            crcs: limits.vec(total_unpack_streams, 0)?,
        };

        let mut next_unpack_stream = 0;
        for block in archive.blocks.iter() {
            if block.num_unpack_sub_streams == 0 {
                continue;
            }
            let mut sum: u64 = 0;
            if nid == K_SIZE {
                for _i in 0..block.num_unpack_sub_streams - 1 {
                    let size = read_variable_u64(header)?;
                    sub_streams_info.unpack_sizes[next_unpack_stream] = size;
                    next_unpack_stream += 1;
                    sum = sum
                        .checked_add(size)
                        .ok_or_else(|| Error::other("sub-stream size sum overflow"))?;
                }
            }
            if sum > block.get_unpack_size() {
                return Err(Error::other(
                    "sum of unpack sizes of block exceeds total unpack size",
                ));
            }
            // Calculate the last size from the total minus the sum of N-1 sizes.
            sub_streams_info.unpack_sizes[next_unpack_stream] = block.get_unpack_size() - sum;
            next_unpack_stream += 1;
        }
        if nid == K_SIZE {
            nid = header.read_u8()?;
        }

        let mut num_digests = 0;
        for block in archive.blocks.iter() {
            if block.num_unpack_sub_streams != 1 || !block.has_crc {
                num_digests += block.num_unpack_sub_streams;
            }
        }

        if nid == K_CRC {
            let has_missing_crc = read_all_or_bits(header, num_digests, limits)?;
            let mut missing_crcs = limits.vec(num_digests, 0)?;
            for (i, missing_crc) in missing_crcs.iter_mut().enumerate() {
                if has_missing_crc.contains(i) {
                    *missing_crc = header.read_u32()? as u64;
                }
            }
            let mut next_crc = 0;
            let mut next_missing_crc = 0;
            for block in archive.blocks.iter() {
                if block.num_unpack_sub_streams == 1 && block.has_crc {
                    sub_streams_info.has_crc.insert(next_crc);
                    sub_streams_info.crcs[next_crc] = block.crc;
                    next_crc += 1;
                } else {
                    for _i in 0..block.num_unpack_sub_streams {
                        if has_missing_crc.contains(next_missing_crc) {
                            sub_streams_info.has_crc.insert(next_crc);
                        } else {
                            sub_streams_info.has_crc.remove(next_crc);
                        }
                        sub_streams_info.crcs[next_crc] = missing_crcs[next_missing_crc];
                        next_crc += 1;
                        next_missing_crc += 1;
                    }
                }
            }

            nid = header.read_u8()?;
        }

        if nid != K_END {
            return Err(Error::BadTerminatedSubStreamsInfo);
        }

        archive.sub_streams_info = Some(sub_streams_info);
        Ok(())
    }

    fn read_block<R: Read>(header: &mut R, limits: &mut HeaderLimits) -> Result<Block, Error> {
        let mut block = Block::default();

        let num_coders = limits.count(
            read_variable_u64(header)?,
            "num coders exceeds the available input",
        )?;
        if num_coders > MAX_BLOCK_CODERS {
            return Err(Error::other("Block has too many coders"));
        }
        let mut coders = limits.with_capacity(num_coders)?;
        let mut total_in_streams: u64 = 0;
        let mut total_out_streams: u64 = 0;
        for _i in 0..num_coders {
            let mut coder = Coder::default();
            let bits = header.read_u8()?;
            let id_size = bits & 0xF;
            let is_simple = (bits & 0x10) == 0;
            let has_attributes = (bits & 0x20) != 0;
            let more_alternative_methods = (bits & 0x80) != 0;

            coder.id_size = id_size as usize;

            header.read_exact(coder.decompression_method_id_mut())?;
            if is_simple {
                coder.num_in_streams = 1;
                coder.num_out_streams = 1;
            } else {
                coder.num_in_streams = read_variable_u64(header)?;
                coder.num_out_streams = read_variable_u64(header)?;
                // The block keeps one unpack size for each coder. 7-Zip rejects other
                // output stream counts as well.
                if coder.num_out_streams != 1 {
                    return Err(Error::other("Coder must have exactly one output stream"));
                }
            }
            // Each stream is referenced by a bind-pair/packed-stream entry that consumes
            // header bytes, so the totals cannot exceed the header length. The counts are
            // unbounded attacker-controlled varints, so the sums are checked: an overflowing
            // addition must be rejected rather than wrap past the bound below.
            total_in_streams = total_in_streams
                .checked_add(coder.num_in_streams)
                .ok_or_else(|| Error::other("coder stream counts exceed available input"))?;
            total_out_streams = total_out_streams
                .checked_add(coder.num_out_streams)
                .ok_or_else(|| Error::other("coder stream counts exceed available input"))?;
            if total_in_streams > limits.len as u64 || total_out_streams > limits.len as u64 {
                return Err(Error::other("coder stream counts exceed available input"));
            }
            if total_in_streams > MAX_BLOCK_IN_STREAMS {
                return Err(Error::other("Block has too many input streams"));
            }
            if has_attributes {
                let properties_size = limits.count(
                    read_variable_u64(header)?,
                    "properties size exceeds the available input",
                )?;
                let mut props = limits.vec(properties_size, 0u8)?;
                header.read_exact(&mut props)?;
                coder.properties = props;
            }
            coders.push(coder);
            // would need to keep looping as above:
            if more_alternative_methods {
                return Err(Error::other(
                    "Alternative methods are unsupported, please report. The reference implementation doesn't support them either.",
                ));
            }
        }
        block.coders = coders;
        let total_in_streams = total_in_streams as usize;
        let total_out_streams = total_out_streams as usize;
        block.total_input_streams = total_in_streams;
        block.total_output_streams = total_out_streams;

        if total_out_streams == 0 {
            return Err(Error::other("Total output streams can't be 0"));
        }
        let num_bind_pairs = total_out_streams - 1;
        // The decoder builds the coders behind a stream once for every use of it. 7-Zip
        // rejects a block that uses a stream twice as well.
        let mut in_stream_used = limits.vec(total_in_streams, false)?;
        let mut out_stream_used = limits.vec(total_out_streams, false)?;
        let mut bind_pairs = limits.with_capacity(num_bind_pairs)?;
        for _ in 0..num_bind_pairs {
            let bp = BindPair {
                in_index: read_variable_u64(header)?,
                out_index: read_variable_u64(header)?,
            };
            // Bind-pair indices are later used to index fixed-size coder arrays and the
            // coder graph. Validate them at parse time so decoding cannot panic on an
            // out-of-range index.
            if bp.in_index >= total_in_streams as u64 || bp.out_index >= total_out_streams as u64 {
                return Err(Error::other("bind pair references an out-of-range stream"));
            }
            let (in_index, out_index) = (bp.in_index as usize, bp.out_index as usize);
            if in_stream_used[in_index] || out_stream_used[out_index] {
                return Err(Error::other("bind pair references a stream used before"));
            }
            in_stream_used[in_index] = true;
            out_stream_used[out_index] = true;
            bind_pairs.push(bp);
        }
        block.bind_pairs = bind_pairs;

        if total_in_streams < num_bind_pairs {
            return Err(Error::other(
                "Total input streams can't be less than the number of bind pairs",
            ));
        }
        let num_packed_streams = total_in_streams - num_bind_pairs;
        // Decoding a block reads its first packed stream.
        if num_packed_streams == 0 {
            return Err(Error::other("Block has no packed streams"));
        }
        let mut packed_streams = limits.vec(num_packed_streams, 0)?;
        if num_packed_streams == 1 {
            let mut index = u64::MAX;
            for i in 0..total_in_streams {
                if block.find_bind_pair_for_in_stream(i as u64).is_none() {
                    index = i as u64;
                    break;
                }
            }
            if index == u64::MAX {
                return Err(Error::other("Couldn't find stream's bind pair index"));
            }
            packed_streams[0] = index;
        } else {
            for packed_stream in packed_streams.iter_mut() {
                let index = read_variable_u64(header)?;
                if index >= total_in_streams as u64 || in_stream_used[index as usize] {
                    return Err(Error::other(
                        "packed stream references an out-of-range or used stream",
                    ));
                }
                in_stream_used[index as usize] = true;
                *packed_stream = index;
            }
        }
        block.packed_streams = packed_streams;

        Ok(block)
    }
}

/// Reads a decoded header of `size` bytes into `buf`. The buffer grows with the data read and
/// holds at most `size` bytes. The declared size is untrusted, so the buffer never reserves it
/// up front.
fn read_decoded_header(reader: &mut impl Read, size: usize, buf: &mut Vec<u8>) -> io::Result<()> {
    while buf.len() < size {
        let additional = buf.len().max(64 << 10).min(size - buf.len());
        buf.try_reserve_exact(additional)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        let read = (&mut *reader).take(additional as u64).read_to_end(buf)?;
        if read < additional {
            break;
        }
    }
    Ok(())
}

/// Bounds the output of an inner coder of a block to its declared unpack size. The next coder
/// reads the output of an inner coder. The last coder of a block keeps its output, so the
/// block can detect a surplus.
fn bound_inner_coder<'r>(
    decoder: impl Read + 'r,
    unpack_size: u64,
    inner: bool,
) -> Box<dyn Read + 'r> {
    if inner {
        Box::new(InnerCoderReader {
            inner: decoder,
            remaining: unpack_size,
        })
    } else {
        Box::new(decoder)
    }
}

/// Reads the output of an inner coder. The output ends at the declared unpack size, and more
/// output is an error.
struct InnerCoderReader<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for InnerCoderReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "an inner coder has more output than it declares",
                )),
            };
        }
        let bound = buf
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let size = self.inner.read(&mut buf[..bound])?;
        self.remaining -= size as u64;
        Ok(size)
    }
}

/// The bounds for parsing a header buffer.
///
/// A count from the header (of entries, pack streams, coders, sub-streams, name bytes, ...)
/// never exceeds the length of the header buffer. Rejecting anything larger stops a small
/// archive from declaring a huge count.
///
/// One header byte can still describe a parsed structure of many bytes. Eight entries without
/// a stream take one byte, and each allocates an [`ArchiveEntry`]. The header buffer and the
/// structures parsed from it are therefore charged against the memory limit together.
struct HeaderLimits {
    /// The length of the header buffer.
    len: usize,
    /// The most entries the files info may declare.
    max_entries: usize,
    memory_limit_kb: usize,
    /// The bytes the header buffers and the parsed header may hold.
    max_bytes: usize,
    /// The bytes the header buffers and the parsed header hold.
    used_bytes: usize,
}

impl HeaderLimits {
    fn new(memory_limit_kb: usize, max_entries: usize) -> Self {
        Self {
            len: 0,
            max_entries,
            memory_limit_kb,
            max_bytes: memory_limit_kb.saturating_mul(1024),
            used_bytes: 0,
        }
    }

    /// Validates a count or size from the header against the length of the header buffer.
    ///
    /// The `error` message is static. Memory can be exhausted when the count is rejected, and
    /// an error must not allocate.
    fn count(&self, value: u64, error: &'static str) -> Result<usize, Error> {
        if value > self.len as u64 {
            return Err(Error::other(error));
        }
        Ok(value as usize)
    }

    /// Validates a count of blocks, pack streams or sub-streams against the entry limit. A
    /// valid archive has at most `per_entry` of them for each entry. The streams of an encoded
    /// header belong to no entry, and one entry is always allowed.
    fn check_streams(&self, count: usize, per_entry: usize) -> Result<(), Error> {
        if count > self.max_entries.max(1).saturating_mul(per_entry) {
            return Err(Error::EntryLimitExceeded {
                max: self.max_entries,
                actual: count,
            });
        }
        Ok(())
    }

    /// Returns the largest header size the entry limit allows.
    fn max_header_size(&self) -> usize {
        self.max_entries
            .max(1)
            .saturating_mul(MAX_HEADER_BYTES_PER_ENTRY)
            .saturating_add(MAX_HEADER_BYTES_BASE)
    }

    /// Returns the memory limit in KiB for the decoders of an encoded header. Under an entry
    /// limit a dictionary needs no more than the largest header.
    fn header_decoder_limit_kb(&self) -> usize {
        if self.max_entries == usize::MAX {
            return self.memory_limit_kb;
        }
        let max_kb = self.max_header_size().max(MIN_HEADER_DECODER_BYTES) / 1024;
        self.memory_limit_kb.min(max_kb)
    }

    /// Validates the size of a header against the entry limit.
    fn check_header_size(&self, size: usize) -> Result<(), Error> {
        if size > self.max_header_size() {
            return Err(Error::other("header is larger than the entry limit allows"));
        }
        Ok(())
    }

    /// Charges `bytes` against the memory limit.
    fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        match self.used_bytes.checked_add(bytes) {
            Some(used) if used <= self.max_bytes => {
                self.used_bytes = used;
                Ok(())
            }
            used => Err(Error::MaxMemLimited {
                max_kb: self.memory_limit_kb,
                actaul_kb: used.unwrap_or(usize::MAX).div_ceil(1024),
            }),
        }
    }

    /// Charges `count` values of `T` against the memory limit.
    fn charge_items<T>(&mut self, count: usize) -> Result<(), Error> {
        self.charge(count.saturating_mul(size_of::<T>()))
    }

    /// Returns `bytes` that were charged and are freed.
    fn release(&mut self, bytes: usize) {
        self.used_bytes = self.used_bytes.saturating_sub(bytes);
    }

    /// Sets the charged bytes to `bytes`, after everything else charged was freed.
    fn reset(&mut self, bytes: usize) {
        self.used_bytes = bytes;
    }

    /// Allocates an empty vector with room for `capacity` entries and charges it.
    fn with_capacity<T>(&mut self, capacity: usize) -> Result<Vec<T>, Error> {
        self.charge_items::<T>(capacity)?;
        try_with_capacity(capacity)
    }

    /// Allocates `len` copies of `value` and charges them.
    fn vec<T: Clone>(&mut self, len: usize, value: T) -> Result<Vec<T>, Error> {
        self.charge_items::<T>(len)?;
        try_vec(len, value)
    }

    /// Allocates a bit set of `bit_count` bits and charges it.
    fn bit_set(&mut self, bit_count: usize) -> Result<BitSet, Error> {
        self.charge_items::<usize>(bit_count.div_ceil(usize::BITS as usize))?;
        try_bit_set(bit_count)
    }
}

/// Allocates an empty vector with room for `capacity` entries for a count from the archive
/// header. Returns an error when the entries exceed the address space or the allocator fails.
///
/// The allocation errors of the reader carry static messages. Memory can be exhausted when
/// they occur, and an error must not allocate.
fn try_with_capacity<T>(capacity: usize) -> Result<Vec<T>, Error> {
    let mut vec = Vec::new();
    vec.try_reserve_exact(capacity)
        .map_err(|_| Error::other("cannot allocate header entries"))?;
    Ok(vec)
}

/// Allocates `len` copies of `value` for a count from the archive header. Returns an error
/// when the entries exceed the address space or the allocator fails.
fn try_vec<T: Clone>(len: usize, value: T) -> Result<Vec<T>, Error> {
    let mut vec = try_with_capacity(len)?;
    vec.resize(len, value);
    Ok(vec)
}

fn read_variable_u64<R: Read>(reader: &mut R) -> io::Result<u64> {
    let first = reader.read_u8()? as u64;
    let mut mask = 0x80_u64;
    let mut value = 0;
    for i in 0..8 {
        if (first & mask) == 0 {
            return Ok(value | ((first & (mask - 1)) << (8 * i)));
        }
        let b = reader.read_u8()? as u64;
        value |= b << (8 * i);
        mask >>= 1;
    }
    Ok(value)
}

/// Allocates a bit set of `bit_count` bits for a count from the archive header. Returns an
/// error when the bits exceed the address space or the allocator fails.
fn try_bit_set(bit_count: usize) -> Result<BitSet, Error> {
    BitSet::try_with_capacity(bit_count).map_err(|_| Error::other("cannot allocate a bit set"))
}

fn read_all_or_bits<R: Read>(
    header: &mut R,
    size: usize,
    limits: &mut HeaderLimits,
) -> Result<BitSet, Error> {
    let all = header.read_u8()?;
    if all != 0 {
        let mut bits = limits.bit_set(size)?;
        for i in 0..size {
            bits.insert(i);
        }
        Ok(bits)
    } else {
        read_bits(header, size, limits)
    }
}

fn read_bits<R: Read>(
    header: &mut R,
    size: usize,
    limits: &mut HeaderLimits,
) -> Result<BitSet, Error> {
    let mut bits = limits.bit_set(size)?;
    let mut mask = 0u32;
    let mut cache = 0u32;
    for i in 0..size {
        if mask == 0 {
            mask = 0x80;
            cache = header.read_u8()? as u32;
        }
        if (cache & mask) != 0 {
            bits.insert(i);
        }
        mask >>= 1;
    }
    Ok(bits)
}

/// Reads the names of the entries. The names and the buffer for the name being read are
/// charged against the memory limit. The buffer is released when the reader is dropped.
struct NamesReader<'a, R: Read> {
    max_bytes: usize,
    read_bytes: usize,
    cache: Vec<u16>,
    reader: &'a mut R,
    limits: &'a mut HeaderLimits,
}

impl<'a, R: Read> NamesReader<'a, R> {
    fn new(reader: &'a mut R, max_bytes: usize, limits: &'a mut HeaderLimits) -> Self {
        Self {
            max_bytes,
            reader,
            read_bytes: 0,
            cache: Vec::new(),
            limits,
        }
    }
}

impl<R: Read> Drop for NamesReader<'_, R> {
    fn drop(&mut self) {
        self.limits
            .release(self.cache.capacity().saturating_mul(size_of::<u16>()));
    }
}

impl<R: Read> Iterator for NamesReader<'_, R> {
    type Item = Result<String, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.max_bytes <= self.read_bytes {
            return None;
        }
        self.cache.clear();
        let mut buf = [0; 2];
        while self.read_bytes < self.max_bytes {
            let r = self.reader.read_exact(&mut buf);
            self.read_bytes += 2;
            if let Err(e) = r {
                return Some(Err(e.into()));
            }
            let u = u16::from_le_bytes(buf);
            if u == 0 {
                break;
            }
            // A name can be as long as the header. Grow the buffer with fallible allocation.
            if self.cache.len() == self.cache.capacity() {
                let additional = self.cache.len().max(16);
                if let Err(error) = self.limits.charge_items::<u16>(additional) {
                    return Some(Err(error));
                }
                if self.cache.try_reserve_exact(additional).is_err() {
                    self.limits
                        .release(additional.saturating_mul(size_of::<u16>()));
                    return Some(Err(Error::other("cannot allocate an entry name")));
                }
            }
            self.cache.push(u);
        }

        Some(utf16_to_string(&self.cache, self.limits))
    }
}

/// Decodes a UTF-16 name. The name is charged and allocated with fallible allocation at its
/// exact length.
fn utf16_to_string(units: &[u16], limits: &mut HeaderLimits) -> Result<String, Error> {
    let mut len = 0;
    for c in char::decode_utf16(units.iter().copied()) {
        len += c
            .map_err(|_| Error::other("entry name is invalid UTF-16"))?
            .len_utf8();
    }
    limits.charge(len)?;
    let mut name = String::new();
    name.try_reserve_exact(len)
        .map_err(|_| Error::other("cannot allocate an entry name"))?;
    name.extend(char::decode_utf16(units.iter().copied()).flatten());
    Ok(name)
}

/// Reads a 7z archive file.
pub struct ArchiveReader<R: Read + Seek> {
    source: R,
    archive: Archive,
    password: Password,
    thread_count: u32,
    memory_limit_kb: usize,
    /// The indices of the entries, sorted by name. Entries with the same name keep their
    /// order.
    index: OnceLock<Vec<usize>>,
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
impl ArchiveReader<File> {
    /// Opens a 7z archive file at the given `path` and creates a [`ArchiveReader`] to read it.
    #[inline]
    pub fn open(path: impl AsRef<std::path::Path>, password: Password) -> Result<Self, Error> {
        let file = File::open(path.as_ref())
            .map_err(|e| Error::file_open(e, path.as_ref().to_string_lossy().to_string()))?;
        Self::new(file, password)
    }
}

impl<R: Read + Seek> ArchiveReader<R> {
    /// Creates a [`ArchiveReader`] to read a 7z archive file from the given `source` reader.
    #[inline]
    pub fn new(source: R, password: Password) -> Result<Self, Error> {
        Self::new_with_memory_limit(source, password, MAX_MEM_LIMIT_KB)
    }

    /// Creates a reader with a memory limit in KiB.
    ///
    /// The limit applies separately to the header with its parsed metadata
    /// and to each decoder dictionary/model. It does not bound total process memory or the
    /// amount of extracted output.
    pub fn new_with_memory_limit(
        source: R,
        password: Password,
        memory_limit_kb: usize,
    ) -> Result<Self, Error> {
        Self::new_with_limits(source, password, memory_limit_kb, usize::MAX)
    }

    /// Creates a reader with a memory limit in KiB and a limit on the number of entries. The
    /// entry limit is checked before the entries are allocated.
    pub(crate) fn new_with_limits(
        mut source: R,
        password: Password,
        memory_limit_kb: usize,
        max_entries: usize,
    ) -> Result<Self, Error> {
        let archive =
            Archive::read_with_limits(&mut source, &password, memory_limit_kb, max_entries)?;

        let mut reader = Self {
            source,
            archive,
            password,
            thread_count: 1,
            memory_limit_kb,
            index: OnceLock::new(),
        };

        let thread_count =
            std::thread::available_parallelism().unwrap_or(NonZeroUsize::new(1).unwrap());
        reader.set_thread_count(thread_count.get() as u32);

        Ok(reader)
    }

    /// Creates an [`ArchiveReader`] from an existing [`Archive`] instance.
    ///
    /// This is useful when you already have a parsed archive and want to create a reader
    /// without re-parsing the archive structure.
    ///
    /// # Arguments
    /// * `archive` - An existing parsed archive instance
    /// * `source` - The reader providing access to the archive data
    /// * `password` - Password for encrypted archives
    #[inline]
    pub fn from_archive(archive: Archive, source: R, password: Password) -> Self {
        let mut reader = Self {
            source,
            memory_limit_kb: archive.memory_limit_kb,
            archive,
            password,
            thread_count: 1,
            index: OnceLock::new(),
        };

        let thread_count =
            std::thread::available_parallelism().unwrap_or(NonZeroUsize::new(1).unwrap());
        reader.set_thread_count(thread_count.get() as u32);

        reader
    }

    /// Sets the thread count to use when multi-threading is supported by the de-compression
    /// (currently only LZMA2 if encoded with MT support). LZMA2 decodes with one thread under
    /// a memory limit.
    ///
    /// Defaults to `std::thread::available_parallelism()` if not set manually.
    pub fn set_thread_count(&mut self, thread_count: u32) {
        self.thread_count = thread_count.clamp(1, 256);
    }

    /// Returns the index of the last entry named `name`. The first call sorts the entry
    /// indices by name. A failed allocation returns an error.
    fn find_file(&self, name: &str) -> Result<usize, Error> {
        let files = &self.archive.files;
        let index = match self.index.get() {
            Some(index) => index,
            None => {
                // The entries with their names and block indices and the name index fit the
                // memory limit together.
                let entry_bytes =
                    size_of::<ArchiveEntry>() + size_of::<Option<usize>>() + size_of::<usize>();
                let bytes = files.iter().map(|file| file.name.capacity()).fold(
                    files.len().saturating_mul(entry_bytes),
                    usize::saturating_add,
                );
                if bytes > self.memory_limit_kb.saturating_mul(1024) {
                    return Err(Error::MaxMemLimited {
                        max_kb: self.memory_limit_kb,
                        actaul_kb: bytes.div_ceil(1024),
                    });
                }
                let mut index = Vec::new();
                index
                    .try_reserve_exact(files.len())
                    .map_err(|_| Error::other("cannot allocate the name index"))?;
                index.extend(0..files.len());
                // The unstable sort allocates nothing. The index breaks ties in names.
                index.sort_unstable_by(|&a, &b| files[a].name.cmp(&files[b].name).then(a.cmp(&b)));
                self.index.get_or_init(|| index)
            }
        };
        let end = index.partition_point(|&i| files[i].name.as_str() <= name);
        match end.checked_sub(1).map(|last| index[last]) {
            Some(file_index) if files[file_index].name == name => Ok(file_index),
            _ => Err(Error::FileNotFound),
        }
    }

    /// Returns a reference to the underlying [`Archive`] structure.
    ///
    /// This provides access to the archive metadata including files, blocks,
    /// and compression information.
    #[inline]
    pub fn archive(&self) -> &Archive {
        &self.archive
    }

    fn build_decode_stack<'r>(
        source: &'r mut R,
        archive: &Archive,
        block_index: usize,
        password: &Password,
        thread_count: u32,
        memory_limit_kb: usize,
    ) -> Result<Box<dyn Read + 'r>, Error> {
        let block = &archive.blocks[block_index];
        if block.total_input_streams > block.total_output_streams {
            return Self::build_decode_stack2(
                source,
                archive,
                block_index,
                password,
                thread_count,
                memory_limit_kb,
            );
        }
        let first_pack_stream_index = archive.stream_map.block_first_pack_stream_index[block_index];
        let block_offset = SIGNATURE_HEADER_SIZE
            .checked_add(archive.pack_pos)
            .and_then(|v| {
                v.checked_add(archive.stream_map.pack_stream_offsets[first_pack_stream_index])
            })
            .ok_or_else(|| Error::other("block offset out of range"))?;

        let (mut has_crc, mut crc) = (block.has_crc, block.crc);

        // Single stream blocks might have it's CRC stored in the single substream information.
        if !has_crc
            && block.num_unpack_sub_streams == 1
            && let Some(sub_streams_info) = archive.sub_streams_info.as_ref()
        {
            let substream_index = archive.stream_map.block_first_sub_stream_index[block_index];

            // Only when there is a single stream, we can use it's CRC to verify the compressed block data.
            // Multiple streams would contain the CRC of the compressed data for each file in the block.
            if sub_streams_info.has_crc.contains(substream_index) {
                has_crc = true;
                crc = sub_streams_info.crcs[substream_index];
            }
        }

        source.seek(SeekFrom::Start(block_offset))?;
        let pack_size = archive.pack_sizes[first_pack_stream_index];

        let mut decoder: Box<dyn Read> = Box::new(BoundedReader::new(source, pack_size));
        let block = &archive.blocks[block_index];
        let num_coders = block.coders.len();
        let memory = DecoderMemory::new(memory_limit_kb);
        for (position, (index, coder)) in block.ordered_coder_iter().enumerate() {
            if coder.num_in_streams != 1 || coder.num_out_streams != 1 {
                return Err(Error::unsupported(
                    "Multi input/output stream coders are not supported",
                ));
            }
            let coder_unpack_size = block.get_unpack_size_at_index(index);
            let next = add_decoder(
                decoder,
                coder_unpack_size,
                coder,
                password,
                &memory,
                thread_count,
            )?;
            decoder = bound_inner_coder(next, coder_unpack_size, position + 1 < num_coders);
        }
        if has_crc {
            decoder = Box::new(Crc32VerifyingPassthroughReader::new(
                decoder,
                block.get_unpack_size(),
                crc,
            ));
        }

        Ok(decoder)
    }

    fn build_decode_stack2<'r>(
        source: &'r mut R,
        archive: &Archive,
        block_index: usize,
        password: &Password,
        thread_count: u32,
        memory_limit_kb: usize,
    ) -> Result<Box<dyn Read + 'r>, Error> {
        const MAX_CODER_COUNT: usize = 32;
        let block = &archive.blocks[block_index];
        if block.coders.len() > MAX_CODER_COUNT {
            return Err(Error::unsupported("Block has too many coders"));
        }

        if block.total_input_streams <= block.total_output_streams {
            return Err(Error::other(
                "invalid multi-stream coder input/output relationship",
            ));
        }
        let shared_source = Rc::new(RefCell::new(source));
        let first_pack_stream_index = archive.stream_map.block_first_pack_stream_index[block_index];
        let start_pos = SIGNATURE_HEADER_SIZE
            .checked_add(archive.pack_pos)
            .ok_or_else(|| Error::other("pack position out of range"))?;
        let offsets = &archive.stream_map.pack_stream_offsets[first_pack_stream_index..];

        let mut sources = Vec::with_capacity(block.packed_streams.len());

        for (i, offset) in offsets[..block.packed_streams.len()].iter().enumerate() {
            let pack_pos = start_pos
                .checked_add(*offset)
                .ok_or_else(|| Error::other("pack stream offset out of range"))?;
            let pack_size = archive.pack_sizes[first_pack_stream_index + i];
            let pack_end = pack_pos
                .checked_add(pack_size)
                .ok_or_else(|| Error::other("pack stream size out of range"))?;

            let pack_reader =
                SharedBoundedReader::new(Rc::clone(&shared_source), (pack_pos, pack_end));

            sources.push(pack_reader);
        }

        let mut coder_to_stream_map = [usize::MAX; MAX_CODER_COUNT];

        let mut si = 0;
        for (i, coder) in block.coders.iter().enumerate() {
            coder_to_stream_map[i] = si;
            si += coder.num_in_streams as usize;
        }

        let main_coder_index = {
            let mut coder_used = [false; MAX_CODER_COUNT];
            for bp in block.bind_pairs.iter() {
                // `out_index` is validated `< total_output_streams` at parse time, but the
                // `coder_used` array indexes coders (max `MAX_CODER_COUNT`); reject an
                // index that would fall outside it instead of panicking.
                let out_index = bp.out_index as usize;
                if out_index >= block.coders.len() {
                    return Err(Error::other("bind pair out index exceeds coder count"));
                }
                coder_used[out_index] = true;
            }
            let mut mci = 0;
            for (i, used) in coder_used[..block.coders.len()].iter().enumerate() {
                if !used {
                    mci = i;
                    break;
                }
            }
            mci
        };

        // Build the decoder for the folder's final output by resolving the main coder's
        // output stream. `get_in_stream2` recursively wires up the whole coder graph,
        // so this also handles single-input filters (e.g. Delta) layered on top of a
        // BCJ2 coder's output, not just a bare BCJ2 main coder.
        let graph = CoderGraph {
            block,
            sources: &sources,
            coder_to_stream_map: &coder_to_stream_map,
            password,
            thread_count,
            memory: DecoderMemory::new(memory_limit_kb),
        };
        let mut decoder = Self::get_in_stream2(&graph, main_coder_index, 0)?;
        if block.has_crc {
            decoder = Box::new(Crc32VerifyingPassthroughReader::new(
                decoder,
                block.get_unpack_size(),
                block.crc,
            ));
        }
        Ok(decoder)
    }

    fn get_in_stream<'r>(
        graph: &CoderGraph<'_, 'r, R>,
        in_stream_index: usize,
        depth: usize,
    ) -> Result<Box<dyn Read + 'r>, Error>
    where
        R: 'r,
    {
        let block = graph.block;
        let index = block
            .packed_streams
            .iter()
            .position(|&i| i == in_stream_index as u64);
        if let Some(index) = index {
            return Ok(Box::new(graph.sources[index].clone()));
        }

        let bp = block
            .find_bind_pair_for_in_stream(in_stream_index as u64)
            .ok_or_else(|| Error::other("Couldn't find bind pair for stream"))?;
        let index = bp.out_index as usize;

        Self::get_in_stream2(graph, index, depth)
    }

    fn get_in_stream2<'r>(
        graph: &CoderGraph<'_, 'r, R>,
        in_stream_index: usize,
        depth: usize,
    ) -> Result<Box<dyn Read + 'r>, Error>
    where
        R: 'r,
    {
        let block = graph.block;
        // Each coder is visited at most once in an acyclic graph, so a traversal deeper
        // than the coder count means the bind pairs form a cycle. Bail out instead of
        // recursing until the stack overflows (an uncatchable abort).
        if depth > block.coders.len() {
            return Err(Error::other("cyclic coder bind-pair graph"));
        }
        let (Some(coder), Some(&start_index)) = (
            block.coders.get(in_stream_index),
            graph.coder_to_stream_map.get(in_stream_index),
        ) else {
            return Err(Error::other("in_stream_index out of range"));
        };
        if start_index == usize::MAX {
            return Err(Error::other("in_stream_index out of range"));
        }
        let uncompressed_len = *block
            .unpack_sizes
            .get(in_stream_index)
            .ok_or_else(|| Error::other("in_stream_index out of range"))?;
        if coder.num_in_streams == 1 {
            let input = Self::get_in_stream(graph, start_index, depth + 1)?;

            let decoder = add_decoder(
                input,
                uncompressed_len,
                coder,
                graph.password,
                &graph.memory,
                graph.thread_count,
            )?;
            return Ok(bound_inner_coder(decoder, uncompressed_len, depth > 0));
        }

        // BCJ2 is the only multi-input coder we support. It takes four input streams
        // (main, call, jump and range-coder) and produces a single output stream.
        if coder.encoder_method_id() == EncoderMethod::ID_BCJ2 {
            let num_in_streams = coder.num_in_streams as usize;
            // The BCJ2 decoder indexes exactly four input streams; reject a malformed count
            // up front instead of handing a short/long input list to the upstream decoder.
            if num_in_streams != 4 {
                return Err(Error::other(
                    "BCJ2 coder must declare exactly four input streams",
                ));
            }
            charge_bcj2(&graph.memory)?;
            let mut inputs: Vec<Box<dyn Read>> = Vec::with_capacity(num_in_streams);
            for i in start_index..start_index + num_in_streams {
                inputs.push(Self::get_in_stream(graph, i, depth + 1)?);
            }
            // The BCJ2 reader requires a finite output length. Also verify
            // complete input consumption: the declaration alone must not
            // establish that the block ended correctly.
            let decoder = Bcj2VerifyingReader::new(inputs, uncompressed_len);
            return Ok(bound_inner_coder(decoder, uncompressed_len, depth > 0));
        }

        Err(Error::unsupported("Unsupported multi-input coder"))
    }

    /// Takes a closure to decode each files in the archive.
    ///
    /// Returning `false` skips the remaining entries of the current block.
    ///
    /// Attention about solid archive:
    /// When decoding a solid archive, the data to be decompressed depends on the data in front of it,
    /// you cannot simply skip the previous data and only decompress the data in the back.
    /// The reader decodes and verifies the data a closure leaves unread before it continues with
    /// the next entry.
    pub fn for_each_entries<F: FnMut(&ArchiveEntry, &mut dyn Read) -> Result<bool, Error>>(
        &mut self,
        mut each: F,
    ) -> Result<(), Error> {
        self.for_each_entries_with_decision(|entry, reader| {
            Ok(if each(entry, reader)? {
                EntryDecision::Continue
            } else {
                EntryDecision::SkipBlock
            })
        })
    }

    /// Takes a closure to decode entries while allowing the caller to abandon
    /// one compression block without stopping iteration over later independent
    /// blocks.
    ///
    /// Returning [`EntryDecision::Continue`] drains any data the callback did
    /// not read and performs integrity checks. [`EntryDecision::SkipBlock`]
    /// skips the remaining entries in the same block, and
    /// [`EntryDecision::Stop`] ends iteration. These latter decisions do not
    /// drain or validate unread data. Errors from the callback or from
    /// decoding, draining, or validation end iteration.
    pub fn for_each_entries_with_decision<
        F: FnMut(&ArchiveEntry, &mut dyn Read) -> Result<EntryDecision, Error>,
    >(
        &mut self,
        each: F,
    ) -> Result<(), Error> {
        self.for_each_entries_with_decision_impl(each, false)
    }

    /// Like [`Self::for_each_entries_with_decision`], but exposes decoded
    /// output beyond the declared size of the final streamed entry in each
    /// block when the codec can identify the end of its stream. This is useful
    /// for scanners that need to inspect output from a malformed archive whose
    /// declared size is too small.
    ///
    /// Earlier entries in a solid block remain bounded by their declared
    /// sizes because those sizes define the boundaries between files. The
    /// callback is responsible for limiting any surplus output it reads.
    /// After it returns, unread data is drained only through the declared size;
    /// at most one additional decoded byte is probed to detect surplus. A size
    /// mismatch is reported if surplus output is found.
    pub fn for_each_entries_with_decision_allowing_surplus<
        F: FnMut(&ArchiveEntry, &mut dyn Read) -> Result<EntryDecision, Error>,
    >(
        &mut self,
        each: F,
    ) -> Result<(), Error> {
        self.for_each_entries_with_decision_impl(each, true)
    }

    fn for_each_entries_with_decision_impl<
        F: FnMut(&ArchiveEntry, &mut dyn Read) -> Result<EntryDecision, Error>,
    >(
        &mut self,
        mut each: F,
        allow_surplus: bool,
    ) -> Result<(), Error> {
        let block_count = self.archive.blocks.len();
        for block_index in 0..block_count {
            let forder_dec = BlockDecoder::new_with_memory_limit(
                self.thread_count,
                self.memory_limit_kb,
                block_index,
                &self.archive,
                &self.password,
                &mut self.source,
            );
            match forder_dec.for_each_entries_with_decision(&mut each, allow_surplus)? {
                EntryDecision::Continue | EntryDecision::SkipBlock => {}
                EntryDecision::Stop => return Ok(()),
            }
        }
        // decode empty files
        for file_index in 0..self.archive.files.len() {
            let block_index = self.archive.stream_map.file_block_index[file_index];
            if block_index.is_none() {
                let file = &self.archive.files[file_index];
                let empty_reader: &mut dyn Read = &mut ([0u8; 0].as_slice());
                match each(file, empty_reader)? {
                    EntryDecision::Continue | EntryDecision::SkipBlock => {}
                    EntryDecision::Stop => return Ok(()),
                }
            }
        }
        Ok(())
    }

    /// Returns the data of a file with the given path inside the archive.
    ///
    /// # Notice
    /// This function is very inefficient when used with solid archives, since
    /// it needs to decode all data before the actual file.
    pub fn read_file(&mut self, name: &str) -> Result<Vec<u8>, Error> {
        let file_index = self.find_file(name)?;
        let file = &self.archive.files[file_index];

        if !file.has_stream {
            return Ok(Vec::new());
        }

        let block_index = self.archive.stream_map.file_block_index[file_index]
            .ok_or_else(|| Error::other("File has no associated block"))?;

        match self.archive.is_solid {
            true => {
                let mut result = None;
                let target_file_ptr = file as *const _;

                BlockDecoder::new_with_memory_limit(
                    self.thread_count,
                    self.memory_limit_kb,
                    block_index,
                    &self.archive,
                    &self.password,
                    &mut self.source,
                )
                .for_each_entries(&mut |archive_entry, reader| {
                    if !std::ptr::eq(archive_entry, target_file_ptr) {
                        // The entries before the target are read through to verify their
                        // CRC. Their data is discarded.
                        io::copy(reader, &mut io::sink())?;
                        return Ok(true);
                    }
                    let mut data = Vec::with_capacity(
                        archive_entry.size.min(MAX_PREALLOC_BYTES as u64) as usize,
                    );
                    reader.read_to_end(&mut data)?;
                    result = Some(data);
                    Ok(false)
                })?;

                result.ok_or(Error::FileNotFound)
            }
            false => {
                let pack_index = self.archive.stream_map.block_first_pack_stream_index[block_index];
                let pack_offset = self.archive.stream_map.pack_stream_offsets[pack_index];
                let block_offset = SIGNATURE_HEADER_SIZE
                    .checked_add(self.archive.pack_pos)
                    .and_then(|v| v.checked_add(pack_offset))
                    .ok_or_else(|| Error::other("block offset out of range"))?;

                self.source.seek(SeekFrom::Start(block_offset))?;

                let mut block_reader = Self::build_decode_stack(
                    &mut self.source,
                    &self.archive,
                    block_index,
                    &self.password,
                    self.thread_count,
                    self.memory_limit_kb,
                )?;

                let mut data =
                    Vec::with_capacity(file.size.min(MAX_PREALLOC_BYTES as u64) as usize);
                // The entry is the only entry with data in its block. Reading it to the end of
                // the block verifies the block CRC and rejects surplus output.
                let policy = Cell::new(DeclaredSizePolicy::RejectSurplus);
                let mut decoder: Box<dyn Read> = Box::new(DeclaredSizeReader {
                    inner: &mut block_reader,
                    remaining: file.size,
                    policy: &policy,
                    surplus_seen: false,
                });

                if file.has_crc {
                    decoder = Box::new(Crc32VerifyingPassthroughReader::new(
                        decoder, file.size, file.crc,
                    ));
                }

                decoder.read_to_end(&mut data)?;

                Ok(data)
            }
        }
    }

    /// Get the compression method(s) used for a specific file in the archive.
    pub fn file_compression_methods(
        &self,
        file_name: &str,
        methods: &mut Vec<EncoderMethod>,
    ) -> Result<(), Error> {
        let file_index = self.find_file(file_name)?;
        let file = &self.archive.files[file_index];

        if !file.has_stream {
            return Ok(());
        }

        let block_index = self.archive.stream_map.file_block_index[file_index]
            .ok_or_else(|| Error::other("File has no associated block"))?;

        let block = self
            .archive
            .blocks
            .get(block_index)
            .ok_or_else(|| Error::other("Block not found"))?;

        block
            .coders
            .iter()
            .filter_map(|coder| EncoderMethod::by_id(coder.encoder_method_id()))
            .for_each(|method| {
                methods.push(method);
            });

        Ok(())
    }

    /// Returns the underlying reader
    pub fn into_inner(self) -> R {
        self.source
    }
}

/// Decoder for a specific block within a 7z archive.
///
/// Provides access to entries within a single compression block and allows
/// decoding files from that block.
pub struct BlockDecoder<'a, R: Read + Seek> {
    thread_count: u32,
    memory_limit_kb: usize,
    block_index: usize,
    archive: &'a Archive,
    password: &'a Password,
    source: &'a mut R,
}

impl<'a, R: Read + Seek> BlockDecoder<'a, R> {
    /// Creates a new [`BlockDecoder`] for decoding a specific block in the archive.
    ///
    /// # Arguments
    /// * `thread_count` - Number of threads to use for multi-threaded decompression (if supported
    ///   by the codec)
    /// * `block_index` - Index of the block to decode within the archive
    /// * `archive` - Reference to the archive containing the block
    /// * `password` - Password for encrypted blocks
    /// * `source` - Mutable reference to the reader providing archive data
    pub fn new(
        thread_count: u32,
        block_index: usize,
        archive: &'a Archive,
        password: &'a Password,
        source: &'a mut R,
    ) -> Self {
        Self {
            thread_count,
            memory_limit_kb: archive.memory_limit_kb,
            block_index,
            archive,
            password,
            source,
        }
    }

    /// Creates a block decoder with a dictionary/model memory limit in KiB.
    ///
    /// The limit applies separately to each decoder dictionary/model. It does
    /// not bound total process memory or the amount of extracted output.
    pub fn new_with_memory_limit(
        thread_count: u32,
        memory_limit_kb: usize,
        block_index: usize,
        archive: &'a Archive,
        password: &'a Password,
        source: &'a mut R,
    ) -> Self {
        Self {
            thread_count,
            memory_limit_kb,
            block_index,
            archive,
            password,
            source,
        }
    }

    /// Sets the thread count to use when multi-threading is supported by the de-compression
    /// (currently only LZMA2 if encoded with MT support). LZMA2 decodes with one thread under
    /// a memory limit.
    pub fn set_thread_count(&mut self, thread_count: u32) {
        self.thread_count = thread_count.clamp(1, 256);
    }

    /// Returns a slice of archive entries contained in this block.
    ///
    /// The entries are returned in the order they appear in the block.
    ///
    /// An empty entry between two entries with data is part of the block.
    pub fn entries(&self) -> &[ArchiveEntry] {
        let start = self.archive.stream_map.block_first_file_index[self.block_index];
        let end = self.archive.stream_map.block_end_file_index[self.block_index];
        &self.archive.files[start..end]
    }

    /// Returns the number of entries contained in this block.
    pub fn entry_count(&self) -> usize {
        self.entries().len()
    }

    /// Takes a closure to decode each files in this block.
    ///
    /// When decoding files in a block, the data to be decompressed depends on the data in front of
    /// it, you cannot simply skip the previous data and only decompress the data in the back.
    /// The decoder decodes and verifies the data a closure leaves unread before it continues with
    /// the next entry. Returning `false` skips the remaining entries of the block.
    ///
    /// Non-solid archives use one block per file and allow more effective decoding of single files.
    pub fn for_each_entries<F: FnMut(&ArchiveEntry, &mut dyn Read) -> Result<bool, Error>>(
        self,
        each: &mut F,
    ) -> Result<bool, Error> {
        let decision = self.for_each_entries_with_decision(
            &mut |entry, reader| {
                Ok(if each(entry, reader)? {
                    EntryDecision::Continue
                } else {
                    EntryDecision::SkipBlock
                })
            },
            false,
        )?;
        Ok(decision == EntryDecision::Continue)
    }

    fn for_each_entries_with_decision<
        F: FnMut(&ArchiveEntry, &mut dyn Read) -> Result<EntryDecision, Error>,
    >(
        self,
        each: &mut F,
        allow_surplus: bool,
    ) -> Result<EntryDecision, Error> {
        let Self {
            thread_count,
            memory_limit_kb,
            block_index,
            archive,
            password,
            source,
        } = self;
        if archive.blocks[block_index].num_unpack_sub_streams == 0 {
            return Ok(EntryDecision::Continue);
        }
        let block_reader = ArchiveReader::build_decode_stack(
            source,
            archive,
            block_index,
            password,
            thread_count,
            memory_limit_kb,
        )?;
        let mut block_reader = CountingReader::new(block_reader);
        let start = archive.stream_map.block_first_file_index[block_index];
        let end = archive.stream_map.block_end_file_index[block_index];
        let last_stream_index = (start..end).rev().find(|&i| archive.files[i].has_stream);
        let declared_block_size = archive.blocks[block_index].get_unpack_size();

        for (file_index, file) in archive.files.iter().enumerate().take(end).skip(start) {
            if file.has_stream {
                // Declared sizes preserve member boundaries in solid blocks.
                // The opt-in surplus mode only relaxes the final streamed
                // entry, whose remaining output cannot belong to another file.
                let is_last = Some(file_index) == last_stream_index;
                let policy = Cell::new(match (is_last, allow_surplus) {
                    (false, _) => DeclaredSizePolicy::Bounded,
                    (true, false) => DeclaredSizePolicy::RejectSurplus,
                    (true, true) => DeclaredSizePolicy::ExposeSurplus,
                });
                let mut decoder: Box<dyn Read> = Box::new(DeclaredSizeReader {
                    inner: &mut block_reader,
                    remaining: file.size,
                    policy: &policy,
                    surplus_seen: false,
                });
                if file.has_crc {
                    decoder = if is_last {
                        Box::new(Crc32VerifyingPassthroughReader::new(
                            decoder, file.size, file.crc,
                        ))
                    } else {
                        Box::new(Crc32VerifyingReader::new(decoder, file.size, file.crc))
                    };
                }
                let decision = each(file, &mut *decoder)
                    .map_err(|e| e.maybe_bad_password(!self.password.is_empty()))?;
                if decision != EntryDecision::Continue {
                    return Ok(decision);
                }
                if is_last && allow_surplus {
                    // The callback controls how much malformed surplus it
                    // inspects. The integrity drain must never decode all of
                    // the surplus from a potentially hostile stream.
                    policy.set(DeclaredSizePolicy::RejectSurplus);
                }
                // A callback may intentionally read only part of an entry.
                // Drain the remainder so solid-stream state, actual-output
                // accounting, CRC verification, and size validation cannot be
                // bypassed by early callback completion.
                io::copy(&mut decoder, &mut io::sink())
                    .map_err(|e| Error::bad_password(e, !self.password.is_empty()))?;
            } else {
                let empty_reader: &mut dyn Read = &mut ([0u8; 0].as_slice());
                let decision = each(file, empty_reader)?;
                if decision != EntryDecision::Continue {
                    return Ok(decision);
                }
            }
        }
        if block_reader.count != declared_block_size {
            return Err(Error::other(
                "decoded block size does not match its declared size",
            ));
        }
        Ok(EntryDecision::Continue)
    }
}

#[cfg(test)]
mod streaming_hardening_tests {
    use std::io::Cursor;

    use super::*;

    fn copy_archive(declared_size: u64, payload: &[u8]) -> (Archive, Cursor<Vec<u8>>) {
        let mut coder = Coder::default();
        coder.id_size = EncoderMethod::ID_COPY.len();
        coder.num_in_streams = 1;
        coder.num_out_streams = 1;
        coder
            .decompression_method_id_mut()
            .copy_from_slice(EncoderMethod::ID_COPY);

        let block = Block {
            coders: vec![coder],
            total_input_streams: 1,
            total_output_streams: 1,
            packed_streams: vec![0],
            unpack_sizes: vec![declared_size],
            num_unpack_sub_streams: 1,
            ..Default::default()
        };
        let mut entry = ArchiveEntry::new_file("payload");
        entry.size = declared_size;
        let archive = Archive {
            pack_sizes: vec![payload.len() as u64],
            blocks: vec![block],
            files: vec![entry],
            stream_map: StreamMap {
                block_first_pack_stream_index: vec![0],
                pack_stream_offsets: vec![0],
                block_first_file_index: vec![0],
                block_end_file_index: vec![1],
                block_first_sub_stream_index: vec![0],
                file_block_index: vec![Some(0)],
            },
            ..Default::default()
        };
        let mut source = vec![0; SIGNATURE_HEADER_SIZE as usize];
        source.extend_from_slice(payload);
        (archive, Cursor::new(source))
    }

    fn two_block_copy_archive(first: &[u8], second: &[u8]) -> (Archive, Cursor<Vec<u8>>) {
        let copy_coder = || {
            let mut coder = Coder::default();
            coder.id_size = EncoderMethod::ID_COPY.len();
            coder.num_in_streams = 1;
            coder.num_out_streams = 1;
            coder
                .decompression_method_id_mut()
                .copy_from_slice(EncoderMethod::ID_COPY);
            coder
        };
        let block = |size| Block {
            coders: vec![copy_coder()],
            total_input_streams: 1,
            total_output_streams: 1,
            packed_streams: vec![0],
            unpack_sizes: vec![size],
            num_unpack_sub_streams: 1,
            ..Default::default()
        };
        let entry = |name, size| {
            let mut entry = ArchiveEntry::new_file(name);
            entry.size = size;
            entry
        };
        let archive = Archive {
            pack_sizes: vec![first.len() as u64, second.len() as u64],
            blocks: vec![block(first.len() as u64), block(second.len() as u64)],
            files: vec![
                entry("oversized", first.len() as u64),
                entry("later", second.len() as u64),
            ],
            stream_map: StreamMap {
                block_first_pack_stream_index: vec![0, 1],
                pack_stream_offsets: vec![0, first.len() as u64],
                block_first_file_index: vec![0, 1],
                block_end_file_index: vec![1, 2],
                block_first_sub_stream_index: vec![0, 1],
                file_block_index: vec![Some(0), Some(1)],
            },
            ..Default::default()
        };
        let mut source = vec![0; SIGNATURE_HEADER_SIZE as usize];
        source.extend_from_slice(first);
        source.extend_from_slice(second);
        (archive, Cursor::new(source))
    }

    #[test]
    fn next_header_allocation_obeys_memory_limit() {
        let mut start_header = Vec::new();
        start_header.extend_from_slice(&0u64.to_le_bytes());
        start_header.extend_from_slice(&2048u64.to_le_bytes());
        start_header.extend_from_slice(&0u32.to_le_bytes());

        let mut archive = Vec::new();
        archive.extend_from_slice(SEVEN_Z_SIGNATURE);
        archive.extend_from_slice(&[0, 4]);
        archive.extend_from_slice(&crc32fast::hash(&start_header).to_le_bytes());
        archive.extend_from_slice(&start_header);
        archive.resize(SIGNATURE_HEADER_SIZE as usize + 2048, 0);

        let result =
            Archive::read_with_memory_limit(&mut Cursor::new(archive), &Password::empty(), 1);
        assert!(matches!(result, Err(Error::MaxMemLimited { .. })));
    }

    #[test]
    fn declared_small_block_rejects_surplus_output() {
        let payload = b"clean-prefix-MALICIOUS-SUFFIX";
        let (archive, mut source) = copy_archive(5, payload);
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, 0, &archive, &password, &mut source);
        let mut observed = Vec::new();

        let result = decoder.for_each_entries(&mut |_entry, reader| {
            reader.read_to_end(&mut observed)?;
            Ok(true)
        });

        assert_eq!(observed, &payload[..5]);
        assert!(result.is_err());
    }

    #[test]
    fn allowing_surplus_delivers_final_entry_output_before_rejection() {
        let payload = b"clean-prefix-MALICIOUS-SUFFIX";
        let (archive, source) = copy_archive(5, payload);
        let mut reader = ArchiveReader::from_archive(archive, source, Password::empty());
        let mut observed = Vec::new();

        let result = reader.for_each_entries_with_decision_allowing_surplus(|_entry, input| {
            input.read_to_end(&mut observed)?;
            Ok(EntryDecision::Continue)
        });

        assert_eq!(observed, payload);
        assert!(result.is_err());
    }

    #[test]
    fn surplus_output_after_an_empty_entry_in_a_solid_block_is_rejected() {
        let payload = b"firstlastSURPLUS";
        let (mut archive, mut source) = copy_archive(9, payload);
        archive.blocks[0].num_unpack_sub_streams = 2;
        archive.files = vec![
            ArchiveEntry::new_file("first"),
            ArchiveEntry::new_file("empty"),
            ArchiveEntry::new_file("last"),
        ];
        archive.files[0].size = 5;
        archive.files[1].has_stream = false;
        archive.files[2].size = 4;
        archive.stream_map.block_end_file_index = vec![3];
        archive.stream_map.file_block_index = vec![Some(0), None, Some(0)];
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, 0, &archive, &password, &mut source);
        let mut observed = Vec::new();

        let result = decoder.for_each_entries(&mut |_entry, reader| {
            reader.read_to_end(&mut observed)?;
            Ok(true)
        });

        assert_eq!(observed, &payload[..9]);
        assert!(result.is_err());
    }

    #[test]
    fn declared_large_block_is_rejected_after_actual_output_is_observed() {
        let payload = b"complete payload";
        let (archive, mut source) = copy_archive(10_000, payload);
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, 0, &archive, &password, &mut source);
        let mut observed = Vec::new();

        let result = decoder.for_each_entries(&mut |_entry, reader| {
            reader.read_to_end(&mut observed)?;
            Ok(true)
        });

        assert_eq!(observed, payload);
        assert!(result.is_err());
    }

    #[test]
    fn skipping_one_block_preserves_later_independent_entries() {
        let (archive, source) = two_block_copy_archive(b"too large", b"later malicious entry");
        let mut reader = ArchiveReader::from_archive(archive, source, Password::empty());
        let mut visited = Vec::new();
        let mut later_output = Vec::new();

        reader
            .for_each_entries_with_decision(|entry, input| {
                visited.push(entry.name.clone());
                if entry.name == "oversized" {
                    return Ok(EntryDecision::SkipBlock);
                }
                input.read_to_end(&mut later_output)?;
                Ok(EntryDecision::Continue)
            })
            .unwrap();

        assert_eq!(visited, ["oversized", "later"]);
        assert_eq!(later_output, b"later malicious entry");
    }

    #[test]
    fn ordinary_false_decision_skips_the_block() {
        let (archive, source) = two_block_copy_archive(b"first", b"second");
        let mut reader = ArchiveReader::from_archive(archive, source, Password::empty());
        let mut visited = Vec::new();

        reader
            .for_each_entries(|entry, _input| {
                visited.push(entry.name.clone());
                Ok(false)
            })
            .unwrap();

        assert_eq!(visited, ["oversized", "later"]);
    }

    #[test]
    fn checksum_mismatch_is_reported_on_every_read() {
        let payload = b"abc";
        let mut reader = Crc32VerifyingReader::new(
            &payload[..],
            payload.len() as u64,
            (!crc32fast::hash(payload)) as u64,
        );
        assert!(reader.read_to_end(&mut Vec::new()).is_err());
        assert!(reader.read(&mut [0]).is_err());

        let mut reader = Crc32VerifyingPassthroughReader::new(
            &payload[..],
            payload.len() as u64,
            (!crc32fast::hash(payload)) as u64,
        );
        assert_eq!(reader.read(&mut [0; 3]).unwrap(), 3);
        assert!(reader.read(&mut [0]).is_err());
        assert!(reader.read(&mut [0]).is_err());
    }

    #[test]
    fn read_file_verifies_the_block_crc_of_a_non_solid_entry() {
        let payload = b"data";
        let (mut archive, source) = copy_archive(4, payload);
        archive.blocks[0].has_crc = true;
        archive.blocks[0].crc = (!crc32fast::hash(payload)) as u64;
        let mut reader = ArchiveReader::from_archive(archive, source, Password::empty());

        let result = reader.read_file("payload");

        assert!(
            matches!(&result, Err(Error::Io(e, _)) if e.to_string().contains("ChecksumVerificationFailed")),
            "a block CRC mismatch must be an error, got {result:?}"
        );
    }

    fn is_checksum_error(error: &io::Error) -> bool {
        matches!(
            error.get_ref().and_then(|e| e.downcast_ref::<Error>()),
            Some(Error::ChecksumVerificationFailed)
        )
    }

    #[test]
    fn block_errors_keep_their_type() {
        let payload = b"data";
        let (mut archive, mut source) = copy_archive(4, payload);
        archive.blocks[0].has_crc = true;
        archive.blocks[0].crc = (!crc32fast::hash(payload)) as u64;
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, 0, &archive, &password, &mut source);
        let mut errors = Vec::new();

        let _ = decoder.for_each_entries(&mut |_entry, reader| {
            errors.extend(reader.read_to_end(&mut Vec::new()).err());
            errors.extend(reader.read(&mut [0]).err());
            Ok(true)
        });

        let [first, repeated] = errors.as_slice() else {
            panic!("both reads must fail, got {errors:?}");
        };
        assert!(is_checksum_error(first), "got {first:?}");
        assert_eq!(repeated.kind(), first.kind());
    }

    /// A solid block that declares a first entry of 10 bytes and a last entry of 2 bytes. Its
    /// packed stream holds only 6 bytes.
    fn truncated_solid_archive() -> (Archive, Cursor<Vec<u8>>) {
        let payload = b"short!";
        let (mut archive, source) = copy_archive(12, payload);
        archive.is_solid = true;
        archive.blocks[0].num_unpack_sub_streams = 2;
        archive.files = vec![
            ArchiveEntry::new_file("first"),
            ArchiveEntry::new_file("last"),
        ];
        archive.files[0].size = 10;
        archive.files[1].size = 2;
        archive.stream_map.block_end_file_index = vec![2];
        archive.stream_map.file_block_index = vec![Some(0), Some(0)];
        (archive, source)
    }

    #[test]
    fn read_file_rejects_a_truncated_entry_before_the_last_one() {
        let (mut archive, source) = truncated_solid_archive();
        archive.files[0].has_crc = true;
        archive.files[0].crc = crc32fast::hash(b"short!") as u64;
        let mut reader = ArchiveReader::from_archive(archive, source, Password::empty());

        let result = reader.read_file("first");

        assert!(
            matches!(&result, Err(Error::Io(e, _)) if e.kind() == io::ErrorKind::UnexpectedEof),
            "a truncated entry must be an error, got {result:?}"
        );
    }

    #[test]
    fn a_truncated_entry_before_the_last_one_is_an_error_for_the_closure() {
        let (archive, mut source) = truncated_solid_archive();
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, 0, &archive, &password, &mut source);
        let mut first = None;

        let _ = decoder.for_each_entries(&mut |_entry, reader| {
            first.get_or_insert(reader.read_to_end(&mut Vec::new()).map_err(|e| e.kind()));
            Ok(false)
        });

        assert_eq!(first, Some(Err(io::ErrorKind::UnexpectedEof)));
    }

    #[test]
    fn block_without_substreams_does_not_build_a_decoder() {
        let (mut archive, mut source) = copy_archive(4, b"data");
        archive.blocks[0].num_unpack_sub_streams = 0;
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, 0, &archive, &password, &mut source);
        let mut called = false;

        let result = decoder.for_each_entries(&mut |_entry, _reader| {
            called = true;
            Ok(true)
        });

        assert!(matches!(result, Ok(true)));
        assert!(!called);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn shared_bounded_reader_reads_with_4_gib_remaining() {
        let mut inner = Cursor::new(vec![0x5Au8; 16]);
        let shared = Rc::new(RefCell::new(&mut inner));
        let mut reader = SharedBoundedReader::new(shared, (0, 1 << 32));

        let mut buf = [0u8; 16];
        assert_eq!(reader.read(&mut buf).unwrap(), 16);
        assert_eq!(buf, [0x5A; 16]);
    }

    /// An archive with an empty header.
    fn empty_archive() -> Cursor<Vec<u8>> {
        let header = [K_HEADER, K_END];
        let mut start = Vec::new();
        start.extend_from_slice(&0u64.to_le_bytes());
        start.extend_from_slice(&(header.len() as u64).to_le_bytes());
        start.extend_from_slice(&crc32fast::hash(&header).to_le_bytes());
        let mut bytes = SEVEN_Z_SIGNATURE.to_vec();
        bytes.extend_from_slice(&[0, 4]);
        bytes.extend_from_slice(&crc32fast::hash(&start).to_le_bytes());
        bytes.extend_from_slice(&start);
        bytes.extend_from_slice(&header);
        Cursor::new(bytes)
    }

    #[test]
    fn readers_from_an_archive_keep_its_memory_limit() {
        let mut source = empty_archive();
        let archive =
            Archive::read_with_memory_limit(&mut source, &Password::empty(), 1024).unwrap();
        let password = Password::empty();

        let block_decoder = BlockDecoder::new(1, 0, &archive, &password, &mut source);
        assert_eq!(block_decoder.memory_limit_kb, 1024);

        let reader = ArchiveReader::from_archive(archive, source, Password::empty());
        assert_eq!(reader.memory_limit_kb, 1024);
    }
}

#[cfg(test)]
mod bcj2_completion_tests {
    use std::io::Cursor;

    use super::*;

    fn literal_streams(payload: &[u8]) -> [Vec<u8>; 4] {
        // No branch markers: MAIN contains the payload and RC contains only
        // the five-byte range-coder initialization/flush sequence.
        [payload.to_vec(), Vec::new(), Vec::new(), vec![0; 5]]
    }

    fn archive_with_bcj2_streams(
        declared_size: u64,
        streams: [Vec<u8>; 4],
    ) -> (Archive, Cursor<Vec<u8>>) {
        let mut coder = Coder::default();
        coder.id_size = EncoderMethod::ID_BCJ2.len();
        coder.num_in_streams = 4;
        coder.num_out_streams = 1;
        coder
            .decompression_method_id_mut()
            .copy_from_slice(EncoderMethod::ID_BCJ2);
        let mut entry = ArchiveEntry::new_file("payload");
        entry.size = declared_size;
        let mut offset = 0;
        let offsets = streams
            .iter()
            .map(|stream| {
                let start = offset;
                offset += stream.len() as u64;
                start
            })
            .collect();
        let archive = Archive {
            pack_sizes: streams.iter().map(|stream| stream.len() as u64).collect(),
            blocks: vec![Block {
                coders: vec![coder],
                total_input_streams: 4,
                total_output_streams: 1,
                packed_streams: vec![0, 1, 2, 3],
                unpack_sizes: vec![declared_size],
                num_unpack_sub_streams: 1,
                ..Default::default()
            }],
            files: vec![entry],
            stream_map: StreamMap {
                block_first_pack_stream_index: vec![0],
                pack_stream_offsets: offsets,
                block_first_file_index: vec![0],
                block_end_file_index: vec![1],
                block_first_sub_stream_index: vec![0],
                file_block_index: vec![Some(0)],
            },
            ..Default::default()
        };
        let mut source = vec![0; SIGNATURE_HEADER_SIZE as usize];
        for stream in streams {
            source.extend_from_slice(&stream);
        }
        (archive, Cursor::new(source))
    }

    fn decode_block(declared_size: u64, streams: [Vec<u8>; 4]) -> (Vec<u8>, Result<bool, Error>) {
        let (archive, mut source) = archive_with_bcj2_streams(declared_size, streams);
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, 0, &archive, &password, &mut source);
        let mut output = Vec::new();
        let result = decoder.for_each_entries(&mut |_entry, reader| {
            reader.read_to_end(&mut output)?;
            Ok(true)
        });
        (output, result)
    }

    #[test]
    fn bcj2_valid_and_empty_blocks_complete() {
        for payload in [&b""[..], &b"plain payload"[..]] {
            let (output, result) = decode_block(payload.len() as u64, literal_streams(payload));
            assert!(result.unwrap());
            assert_eq!(output, payload);
        }
    }

    #[test]
    fn bcj2_short_declaration_is_rejected_after_framed_output() {
        let payload = b"clean-prefix-hidden-suffix";
        let (output, result) = decode_block(5, literal_streams(payload));
        assert_eq!(output, &payload[..5]);
        assert!(result.is_err());
    }

    #[test]
    fn bcj2_long_declaration_is_rejected_after_available_output() {
        let payload = b"plain payload";
        let (output, result) = decode_block(payload.len() as u64 + 1, literal_streams(payload));
        assert_eq!(output, payload);
        assert!(result.is_err());
    }

    #[test]
    fn bcj2_trailing_data_is_rejected_in_each_input_stream() {
        let payload = b"plain payload";
        for index in 0..4 {
            let mut streams = literal_streams(payload);
            streams[index].extend_from_slice(&[1, 2, 3, 4]);
            let (output, result) = decode_block(payload.len() as u64, streams);
            assert_eq!(output, payload, "stream {index}");
            assert!(result.is_err(), "stream {index}");
        }
    }

    #[test]
    fn bcj2_empty_block_requires_a_complete_range_coder() {
        for size in 0..5 {
            let mut streams = literal_streams(b"");
            streams[3].truncate(size);
            let (output, result) = decode_block(0, streams);
            assert!(output.is_empty());
            assert!(result.is_err(), "RC length {size}");
        }
    }

    #[test]
    fn bcj2_completion_error_repeats_after_output_and_empty_reads() {
        let payload = b"plain payload";
        let mut streams = literal_streams(payload);
        streams[1].extend_from_slice(&[1, 2, 3, 4]);
        let mut reader = Bcj2VerifyingReader::new(
            streams.into_iter().map(Cursor::new).collect(),
            payload.len() as u64,
        );
        let mut output = vec![0; payload.len()];
        reader.read_exact(&mut output).unwrap();
        assert_eq!(output, payload);
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        for _ in 0..3 {
            let error = reader.read(&mut [0]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "trailing BCJ2 input");
        }
    }

    #[test]
    fn bcj2_completion_preserves_input_errors() {
        struct Input<'a> {
            remaining: &'a [u8],
            fail_at_end: bool,
        }
        impl Read for Input<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !buf.is_empty() && self.remaining.is_empty() && self.fail_at_end {
                    Err(io::Error::from_raw_os_error(5))
                } else {
                    self.remaining.read(buf)
                }
            }
        }
        let payload = b"plain payload";
        let streams = literal_streams(payload);
        let inputs = streams
            .iter()
            .enumerate()
            .map(|(index, stream)| Input {
                remaining: stream,
                fail_at_end: index == 1,
            })
            .collect();
        let mut reader = Bcj2VerifyingReader::new(inputs, payload.len() as u64);
        let mut output = vec![0; payload.len()];
        reader.read_exact(&mut output).unwrap();
        assert_eq!(output, payload);
        for _ in 0..3 {
            assert_eq!(reader.read(&mut [0]).unwrap_err().raw_os_error(), Some(5));
        }
    }

    #[test]
    fn bcj2_completion_errors_keep_their_type() {
        struct Input<'a> {
            remaining: &'a [u8],
            fail_at_end: bool,
        }
        impl Read for Input<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !buf.is_empty() && self.remaining.is_empty() && self.fail_at_end {
                    Err(io::Error::other(Error::ChecksumVerificationFailed))
                } else {
                    self.remaining.read(buf)
                }
            }
        }
        let payload = b"plain payload";
        let streams = literal_streams(payload);
        let inputs = streams
            .iter()
            .enumerate()
            .map(|(index, stream)| Input {
                remaining: stream,
                fail_at_end: index == 1,
            })
            .collect();
        let mut reader = Bcj2VerifyingReader::new(inputs, payload.len() as u64);
        let mut output = vec![0; payload.len()];
        reader.read_exact(&mut output).unwrap();

        let error = reader.read(&mut [0]).unwrap_err();

        assert!(
            matches!(
                error.get_ref().and_then(|e| e.downcast_ref::<Error>()),
                Some(Error::ChecksumVerificationFailed)
            ),
            "got {error:?}"
        );
        assert_eq!(reader.read(&mut [0]).unwrap_err().kind(), error.kind());
    }

    #[test]
    fn bcj2_trailing_main_data_beyond_the_input_buffer_is_rejected() {
        // Match the BCJ2 reader's 256 KiB input buffer so that the surplus
        // byte remains in the source instead of being buffered already.
        let declared_size = 1 << 18;
        let payload = vec![b'a'; declared_size + 1];
        let (output, result) = decode_block(declared_size as u64, literal_streams(&payload));
        assert_eq!(output, payload[..declared_size]);
        assert!(result.is_err());
    }

    #[test]
    fn bcj2_partially_read_entries_still_validate_completion() {
        let payload = b"plain payload";
        let mut streams = literal_streams(payload);
        streams[2].extend_from_slice(&[1, 2, 3, 4]);
        let (archive, mut source) = archive_with_bcj2_streams(payload.len() as u64, streams);
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, 0, &archive, &password, &mut source);
        let result = decoder.for_each_entries(&mut |_entry, reader| {
            let mut prefix = [0];
            reader.read_exact(&mut prefix)?;
            assert_eq!(prefix[0], payload[0]);
            Ok(true)
        });
        assert!(result.is_err());
    }
}
