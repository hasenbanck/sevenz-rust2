# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/en/1.0.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

### Changed

- Breaking change: The JavaScript bindings and the `wasm-bindgen` and `js-sys` dependencies are
  limited to `wasm32-unknown-unknown`. On WASI targets `compress()`, `decompress()` and
  `decompress_with_limits()` are the file system helpers of native targets (#175).

### Added

- Emscripten and WASI targets have the file system API, such as `ArchiveReader::open()`,
  `ArchiveWriter::create()` and the compression and extraction helpers (#175). Compressing a
  directory on WASI needs Rust 1.94 or newer.

### Fixed

- Programs for Emscripten targets link. The linker failed on undefined `__wbindgen_*` symbols
  (#175).
- `NtTime::try_from()` converts a `SystemTime` on targets whose `SystemTime` starts at the Unix
  epoch. `NtTime::now()` and `ArchiveEntry::from_path()` panicked there, for example on WASI with
  Rust 1.93.
- An `NtTime` from 1970 on converts to a `SystemTime` on these targets. The conversion panicked for
  every time.

## 0.30.0 - 2026-12-22

### Changed

- Bumped `lzma-rust2` to 0.27.
- `AesEncoderOptions::new()` sets `num_cycles_power` to 19, the value 7-Zip writes. The key
  derivation of a new encrypted archive runs 2^19 rounds of SHA-256, which raises the cost of a
  password guess. Archives written by earlier releases used 2^8 rounds. The derivation runs once
  for each archive that is written or opened and takes about 10 ms on a CPU with SHA extensions.
- A `Password` keeps up to 16 AES keys derived from it, and its clones share them. Several encrypted
  archives that are written or read in turns each derive their key once. A single process-wide
  slot held the last key before, and such archives derived the key again for each block. Create
  one `Password` and clone it to open an archive several times. A new `Password` derives the key
  again.
- A dropped `Password` overwrites its bytes with zeros. The AES keys derived from it are
  overwritten when its last clone is dropped.
- Breaking change: `compress_encrypted()` and `compress_to_path_encrypted()` return
  `Error::PasswordRequired` for an empty password. They wrote an archive without encryption
  before.
- Breaking change: Removed the public field `AesEncoderOptions::iv`. The writer draws the IV.
  `AesEncoderOptions` holds a private field and is created with `AesEncoderOptions::new()`. A
  struct literal no longer compiles.
- Breaking change: `Password` and `AesEncoderOptions` no longer implement `Debug`. Formatted
  output of them, of `EncoderConfiguration` and of `PreparedBlock` contained the password bytes.
  `EncoderOptions::Aes` is formatted as `Aes`.

### Fixed

- `ArchiveWriter` and `prepare_block()` encrypt each block and the encrypted header with a random
  IV of their own. Blocks with the same content shared one IV and produced the same encrypted
  data, which revealed that the files are identical.
- `ArchiveWriter` and `prepare_block()` return an error for an `AesEncoderOptions::num_cycles_power`
  above 24. The value 63 wrote an archive whose key is the unhashed password, and values from 64
  on were written as the value of their lower six bits, for example 64 as a single round.
- `ArchiveWriter` encrypts the header with the AES options of the first block that
  `prepare_block()` encrypted when the content methods hold no AES method. Such an archive had a
  header in clear, with readable entry names, unless the writer got the AES method through
  `set_content_methods()` too. The password of that block is now needed to open the archive,
  also for entries without encryption and for blocks with another password.
  `set_encrypt_header(false)` keeps the header in clear. A block copied with `push_raw_block()`
  carries no AES options and leaves the header as the content methods define it.
- The AES encoder accepts more than 4 GiB of data for one block in a build with overflow checks.
  It panicked there on an unused byte counter.

## 0.29.0 - 2026-12-20

### Added

- `Block::bind_pairs()` and `Block::packed_streams()` return how a block's coders and packed
  streams are connected, and `Coder::num_in_streams()` and `Coder::num_out_streams()` return a
  coder's stream counts, so callers can tell which packed stream feeds each input of a coder
  such as BCJ2.

## 0.28.0 - 2026-12-11

### Changed

- Bumped `ppmd-rust` to 1.6.

### Added

- `Lzma2Options::set_progress()` sets a shared counter for the bytes passed to the LZMA2 encoder.
- `Lzma2Options::set_cancellation()` sets a shared flag that cancels LZMA2 encoding.
- `EncoderCancelled` is re-exported from `lzma-rust2`.
- `safe_join()` joins an untrusted entry name onto a destination directory with the checks of the
  extraction helpers for code that extracts entries itself.
- The WASM `decompress_with_limits()` applies the limits of `ExtractLimits`.

### Fixed

- `ArchiveWriter` restores the position of its output when `push_archive_entry()` or
  `push_archive_entries()` fails. Entries that are pushed afterwards are readable.
- The reader verifies the CRC of an encoded header that is stored in the SubStreamsInfo. A wrong
  password that decrypts the header to valid LZMA data returns `Error::MaybeBadPassword` (#171).
- `ArchiveWriter` stores the CRC of an encoded header in its block.
- On Windows the extraction helpers reject an entry name with a drive prefix in a later
  component such as `a/C:x`, which `PathBuf::push` resolves to the current directory of that
  drive. They also reject a component with a colon, a trailing dot or space or a reserved device
  name such as `CON` or `nul.txt`.
- The extraction helpers reject a file entry with an empty name or another name that resolves to
  the destination itself, such as `.`. A directory entry with such a name is extracted to the
  destination.
- The extraction helpers reject an entry whose path passes a symbolic link or junction that
  already exists in the destination.
- The WASM `decompress()` applies the Windows rules for entry names on every host.
- `ExtractLimits::max_entries()` rejects an archive when its header declares the entry count,
  before the entries are allocated. It also bounds the blocks, pack streams and sub-streams the
  header declares, the size of the header and the memory of its decoders.
- The memory limit of `Archive::read_with_memory_limit()`, `ArchiveReader::new_with_memory_limit()`
  and `ExtractLimits::max_memory_kb()` covers the header buffers and the metadata parsed from
  them together. A small header that declares millions of entries, blocks or sub-streams
  returns `Error::MaxMemLimited`.
- The reader rejects a block whose inner coder declares more than twice the block output plus
  64 KiB, and an inner coder whose output exceeds its declared size.
- LZMA2 decodes with one thread under a memory limit.
- The dictionaries and models of the decoders of a block use at most four times the memory limit
  together. The Brotli and ZSTD decoders return `Error::MaxMemLimited` for a stream whose window
  exceeds the limit. Under a memory limit the ZSTD decoder rejects a frame of zstd v0.7 or older
  with `Error::Unsupported`.
- `ArchiveReader::from_archive()` and `BlockDecoder::new()` apply the memory limit the archive was
  read with.
- The reader opens an archive without a header, which 7-Zip writes when it has no entries.
- `ArchiveReader::read_file()` discards the entries before the requested entry in a solid block
  and keeps no copy of the entry names. Its name index counts against the memory limit.
- An LZMA or LZMA2 dictionary larger than the data of its coder counts against the memory limit
  with the size of the data.

## 0.27.0 - 2026-11-26

### Added

- `ExtractLimits` and the `decompress_*limits()` helpers reject an archive whose declared
  total size or entry count exceeds a limit before extracting it, and bound the memory used to
  read it.
- Breaking change: `Error::EntryLimitExceeded` and `Error::TotalSizeLimitExceeded` report an
  exceeded extraction limit.

## 0.26.0 - 2026-11-25

### Changed

- Bumped `lzma-rust2` to 0.26.

### Added

- `ArchiveReader::into_inner()` returns the underlying reader.

### Fixed

- Extracting a file applies its stored Unix file mode.
- Extracting a file replaces an existing file or symbolic link at its path and never writes
  through a symbolic link.
- Compressing from the filesystem stores the Unix file mode.
- Compressing a directory follows symbolic links.
- Recover an archive with a zeroed start header. A crafted archive can no longer make this
  recovery take very long.
- A crafted files info can no longer make the header parse take very long.

## 0.25.0 - 2026-11-06

### Changed

- Bumped `lzma-rust2` to 0.25.
- An LZMA entry hands out the data it decoded before a decoding error.

### Fixed

- Bound each decoded entry by its declared size and reject surplus output.
- `read_file` verifies the block CRC of an entry that is the only entry with data in its block.
- Reject an entry whose decoded data ends before its declared size. `for_each_entries`,
  `BlockDecoder::for_each_entries` and `read_file` returned such an entry as complete and skipped
  its CRC check. With a wrong password, `read_file` could return an empty entry.
- Restore BCJ2 block framing and reject unconsumed input streams after decoding.
- Keep reporting checksum and decoder errors when a callback ignores the first error.
- Decode and verify the unread data of the last entry of a block when iteration continues, and
  reject a block whose decoded size differs from its declared size.
- Reject at read time an archive whose number of files with a stream differs from its number of
  sub-streams.
- `ArchiveWriter::push_archive_entries` and `prepare_block` give a sub-stream only to an entry with
  a stream. A directory in a solid block shifted the data of every later entry onto the wrong
  entry. An entry without a stream whose reader returns data is now an error.

### Added

- `EntryDecision` and `ArchiveReader::for_each_entries_with_decision()` for continuing, skipping a block,
  or stopping archive iteration. Returning `false` from the existing `for_each_entries()` callback skips
  the remaining entries of the current block.
- `ArchiveReader::new_with_memory_limit()`, `Archive::read_with_memory_limit()`, and
  `BlockDecoder::new_with_memory_limit()` for limiting header and decoder dictionary/model allocations.
- `Archive::is_file_encrypted()` to report whether an entry's compression block uses 7z AES.
- `ArchiveReader::for_each_entries_with_decision_allowing_surplus()` for scanners of malformed archives.

## 0.24.2 - 2026-10-30

### Fixed

- Reading an archive whose header declares streams info but no files info panicked. The reader
  rejects such a header with an error, as 7-Zip does.
- An empty entry between the files of a solid block hid the last file of that block from
  `for_each_entries`, `read_file` and `BlockDecoder`. The block covers all of its entries now.
- The writer wrote the `kEmptyFile` and `kAnti` bit vectors too short when entries without a
  stream followed the last empty file or anti item. Readers then lost the entry names or failed
  to open the archive. Both vectors now hold one bit for every entry without a stream.
- Decoding an archive with a block without packed streams panicked. The reader rejects such a
  block with an error.
- A closure of `for_each_entries` that left an entry of a solid block unread or partly read
  broke the later entries of that block. The reader now decodes and verifies the unread data
  before it hands out the next entry with data. Skipping such an entry costs its decoding, and
  an error in its data ends the iteration.
- A coder without exactly one output stream made `Block::get_unpack_size_for_coder` panic. The
  reader rejects such a coder with an error.
- A block with a very long chain of coders overflowed the stack, and a block with very many
  streams took quadratic time to open. The reader rejects a block with more than 64 coders or
  more than 64 input streams.
- Opening an archive whose header declares so many files, blocks or streams that their entries
  exceed the address space or the allocator aborted the process on 64-bit targets and panicked
  on 32-bit targets. The reader returns an error for such a header.
- A block whose bind pairs or packed streams used a stream twice made the decoder build the
  coders behind that stream once for every use. This could exhaust memory and abort the
  process. The reader rejects a block that uses a stream twice.
- The WASM `decompress` function panicked when an archive pointed past the end of its data,
  and on some reads from an input larger than 2 GiB. Its stream now limits seeks and reads to
  the data.
- Extracting an entry with a file time beyond the range of the platform's `SystemTime`
  panicked in the `decompress` functions on Windows. The extraction leaves such a time unset.
- Opening a source larger than 2 GiB whose start header declares a next header beyond the
  address space panicked on 32-bit targets. The reader returns an error for such a header.
- Opening an archive whose encoded header decodes to more data than its next header holds
  panicked on 32-bit targets and could abort the process on 64-bit targets. The reader returns
  an error when the decoded header exceeds the address space or the allocator.
- The name index of `ArchiveReader` for an archive with very many entries could exceed the
  address space and abort the process on 32-bit targets. The reader builds the index on the
  first `read_file` or `file_compression_methods` call and returns an error when it does not
  fit.
- Opening an archive with a very long entry name could exceed the address space and panic or
  abort the process on 32-bit targets. The reader returns an error when a name does not fit.
- Opening an archive with very many blocks or with large coder properties could exceed the
  address space and abort the process on 32-bit targets. The reader returns an error when they
  do not fit.
- Opening an archive with very many entries, blocks or streams could abort the process on
  32-bit targets when a bit field of the header, such as the CRC, empty stream, time or
  attribute flags, did not fit in the address space. The reader returns an error when it does
  not fit.
- Opening an archive with entry names could abort the process when the allocator refused the
  buffer for the names. The reader returns an error in that case.
- Opening a malformed archive could abort the process when memory ran out before the reader
  formatted its error message. The reader creates its header parsing errors without
  allocation. The external flag of a time or attribute property now returns
  `Error::ExternalUnsupported`.
- Decoding a PPMd coder could abort the process when the allocator refused its model memory
  and no memory was left for the error message. The decoder creates its PPMd errors without
  allocation.
- Decoding a coder with an unknown or unsupported compression method could abort the process
  when memory ran out before the decoder named the method or its id in its error. The decoder
  allocates this text with fallible allocation and leaves it empty when memory is exhausted.
- Decoding a block with too many coders or with an unsupported coder with several inputs could
  abort the process when memory ran out before the decoder formatted its error message. The
  decoder creates these errors without allocation.

## 0.24.1 - 2026-10-18

### Changed

- Bumped `lzma-rust2` to 0.23.

### Fixed

- Fix decoding large files under 32-bit systems.

## 0.24.0 - 2026-10-11

### Changed

- Bumped `lzma-rust2` to 0.22.

### Added

- `ArchiveWriter::push_raw_block`, which copies a block of an existing archive into the one being
  written without decoding it, under new entry names. Renaming an entry, dropping one, or adding
  to an archive no longer means re-encoding the rest of it.

### Fixed

- Writing packed streams of which only some have a CRC wrote which ones did, but not their CRCs,
  leaving an archive neither this crate nor 7-Zip could open. A CRC of 0 was also taken for a
  missing one.

## 0.23.0 - 2026-09-18

### Changed

- Bumped `zstd` to 0.14.
- Bumped `lzma-rust2` to 0.21.

### Added

- `LzmaOptions::set_nice_len`, `LzmaOptions::set_dictionary_size` and `Lzma2Options::set_nice_len`.
- `EncoderConfiguration` can be built from `LzmaOptions` with `into()`.

### Fixed

- PPMd compression now produces archives accepted by 7-Zip and reports output errors when finalizing encrypted entries.
- Reject unsupported LZMA and LZMA2 encoder dictionary sizes with an error before allocating the encoder or starting
  compression workers, avoiding capacity-overflow panics.
- Improved decompression performance for non-solid 7z archives containing many files.

## 0.22.2 - 2026-08-25

### Fixed

- Fixed build process and tests for all cargo feature combinations (#126)

## 0.22.1 - 2026-08-25

### Fixed

- Fixed memory check on 32-bit systems when using PPMd (#134)

## 0.22.0 - 2026-08-23

### Changed

- Bumped `lzma_rust2` to 0.20.
- Expose coder's properties (#131, thanks @lukr54)
- Let a solid pack be compressed away from the writer (#132, thanks @lukr54)

## 0.21.5 - 2026-08-16

### Changed

- Bumped `lzma_rust2` to 0.19.
- Batch AES-CBC decryption to improve performance.

## 0.21.4 - 2026-08-01

### Fixed

- Fixed an integer overflow when summing attacker-controlled coder stream counts while parsing a block header. Malformed
  archives panicked in debug builds and bypassed the stream-count bound in release builds. They are now rejected with an
  error. (#127, thanks @tyrex-vberthier)

## 0.21.3 - 2026-07-05

### Changed

- Cache most recent AES key derivation to improve performance (#118, thanks @jdlien)

### Fixed

- Hardened the library against malicious or malformed archives that could otherwise cause a panic, an infinite loop, or
  an unbounded allocation while parsing or decoding.

## 0.21.2 - 2026-07-01

### Fixed

- Decode 7z folders that layer a single-input filter (e.g. Delta) on top of a BCJ2 coder (`Method = Delta BCJ2`). These
  folders previously failed to decode with an
  `Unsupported method` error because the decoder required the folder's final output coder to be BCJ2 itself. (#117,
  thanks @trevorWieland)

## 0.21.1 - 2026-06-23

### Fixed

- Fix security issue were malicious 7z files could write files outside the destination directory. Reported by @lintowe
  (#116)

## 0.21.0 - 2026-04-25

### Changed

- Bumped MSRV to 1.93 (required by `nt-time` 0.15)

### Updated

- Bumped `nt-time` to 0.15 (#105)
- Bumped `aes` to 0.9 and `cbc` to 0.2 (cipher 0.5) (#111, #110)

### Fixed

- `K_ANTI` property block was not written for archives containing only anti-items, so anti-items were extracted as
  0-byte files instead of acting as deletion markers (#112, thanks @uraf)
- `compress_path` no longer emits a spurious entry for the root directory itself when compressing a directory tree (#79,
  thanks @super1207)

## 0.20.2 - 2026-02-24

### Fixed

- Updated internal dependencies `lzma-rust2` to v0.16 and `getrandom` to v0.4

## 0.20.1 - 2026-01-01

### Fixed

- Fix bug where small headers of encrypted files were not encrypted (#98)

## 0.20.0 - 2025-12-07

### Changed

- Expose public getters for streaming archive data @vihu (#93)

### Fixed

- Brotli codec decompression is not working without compress (#95)

## 0.19.4 - 2025-11-26

### Fixed

- Fixed "AES256 properties too short" bug (#91)

## 0.19.3 - 2025-11-01

### Updated

- Target ppmd-rust v1. Since ppmd-rust is stable and has a major version, we will target it directly to reduce
  maintenance burden.

## 0.19.2 - 2025-10-29

### Updated

- Target lzma-rust2 v0.15.

## 0.19.1 - 2025-09-23

### Fixed

- Removed too strict debug_assert as reported in #81
- Removed incompatibility issues when using the `ArchiveWriter::push_source_path()` with single files. We now properly
  handle both cases were a file or a directory is given to the function.

## 0.19.0 - 2025-09-20

### Changed

- Breaking change: Rename identifiers to follow Rust API Guidelines @sorairolake (#59)

### Updated

- Target lzma-rust2 v0.14.
- Updated the documentation to include the BCJ2 codec again. It was never gone, only overlooked.

### Fixed

- Improved compatibility with third party utilities when creating 7z files (esp. Windows's Explorer and macOS's Finder).
- Improve docs.rs feature compatibility @sorairolake (#56)

### Removed

- Removed the dependency to `byteorder`.

## 0.18.0 - 2025-08-25

### Added

- Add support for BCJ IA64 filter.
- Add support for BCJ RISC-V filter.
- Added encoder support for all BCJ filter.

### Updated

- Target lzma-rust2 v0.10.

### Changed

- Changed one of LZMA2Options::from_level_mt's parameter name.

## 0.17.1 - 2025-07-26

### Updated

- Target lzma-rust2 v0.6.

## 0.17.0 - 2025-07-25

### Added

- Added muti-threading support for LZMA2 compression & decompression.
- Added `ArchiveReader::set_thread_count()` to set the thread count when decoding with multiple threads. Only LZMA2 is
  supported right now. `ArchiveReader` will set the thread_count with the help of
  `std::thread::available_parallelism` as default.
- Added missing documentation for the public API.

### Changed

- Split `LZMA2Option` into `LZMAOptions` and `LZMA2Options` to better support multi-threading encoding for LZMA2.
- Removed `EncoderOptions::Num` enum, which means encoders needs to be configured with their respected option struct.

## 0.16.2 - 2025-07-16

### Updated

- Target lzma-rust2 v0.4 which increases the encoding speed.

## 0.16.1 - 2025-07-12

### Updated

- Target lzma-rust2 v0.3 which increases the decoding speed dramatically (around 50% on x86_64).

## 0.16.0 - 2025-07-04

### Changed

- Removed a lot of exports that were not used in the public facing API.
- Expose all compression and filter method options via the `encoder_options` module.
- Renamed the following structs in an attempt to make the API easier to navigate:
    - `SevenZArchiveEntry` -> `ArchiveEntry`
    - `SevenZReader` -> `ArchiveReader`
    - `SevenZWriter` -> `ArchiveWriter`
    - `SevenZMethod` -> `EncoderMethod`
    - `SevenZMethodConfiguration` -> `EncoderConfiguration`
    - `MethodOptions` -> `EncoderOptions`
    - `Folder` -> `Block`
- Renamed all instances of "folder" in the API to "directory" instead to clearly distinct from the "folder" in the 7z
  format specification and align with the std fs module.
- Internal `Archive`, `SteamMap`, `Coder` and `Block` fields are removed from the public API.
- What the 7z specification calls "folders" are a false friend and we instead call them "blocks".
- Every API that takes a password now uses the `Password` struct instead. Added helper functions to create password from
  strings and raw bytes.
- The needed features for WASM changed. Please use the "default_wasm" feature.
- Removed the hard dependency to `nt-time` by creating our own time struct `NtTime`. The feature can be used to convert
  to and from `nt-time::FileTime`.

### Removed

- Removed the dependency to `bit-set` and `filetime_creation`.
- `nt-time` dependency is now optional.

### Updated

- PPMd crate to version v1.2, which fixes the compatibility issues with existing 7z files using PPMd7.

## 0.15.3 - 2025-06-28

### Fixed

- Properly finish PPMd files.

## 0.15.2 - 2025-06-27

### Fixed

- No functional updates.
- Moved lzma-rust2 and ppmd-rust into their own crates.

## 0.15.1 - 2025-06-22

### Fixed

- Updated outdated documentation.

## 0.15.0 - 2025-06-22

### Updated

- Target optional dependency bzip2 v0.6.

### Changed

- The PPMd crate is using a native Rust version that is validated with Miri. All 7zip supported compression algorithms
  (LZMA, LZMA2, BZIP2 and PPMd) have now Rust native implementations and don't need a C compiler.
- All standard compression algorithms of 7zip are enabled by default.
- Use default feature of lz4_flex

## 0.14.1 - 2025-06-02

### Added

- Added support for ARM64 BCJ filter (by Benkol003).
- Add support for encoding LZ4 with skippable frames.

### Fixed

- Fixed decompressing LZ4 that contain skippable frames.

### Changed

- Use lz4_flex instead of lz4, which is a faster Rust native implementation. The only downside is, that only one
  compression level is supported.

## 0.13.2 - 2025-05-01

### Fixed

- Loose version restrictions on some dependencies.

## 0.13.1 - 2025-04-05

### Fixed

- Fix broken WASM build.

## 0.13.0 - 2025-03-31

### Fixed

- Fix the bug where the optional compression methods did not finish properly and created invalid entries when writing 7z
  archives.

### Changed

- Moved `CountingWriter` from lzma to sevenz crate, since it was an internal implementation detail of the sevenz crate.
- Remove implicit way to call `finish()` by `calling write(&[])` on the lzma and lzma2 writer. This was again an
  implementation detail of the sevenz. `finish()` now also takes `self`, like other compression libraries.

### Added

- `LZMAWriter` and `LZMA2Writer` now expose the inner writer and also return it when calling `finish(self)`.

## 0.12.1 - 2025-03-10

### Fixed

- Fix broken LZ4 feature compilation

## 0.12.0 - 2025-02-28

### Added

- Support for Delta filter compression
- Support for PPDm compression / decompression

## 0.11.0 - 2025-02-26

### Updated

- Updated dependency nt-time to 0.11

### Changed

- Introduced a new feature "util", so that users can deactivate those functionality, if not needed
- Added a lot of documentation tags for docs.rs
- Update of nt-time introduce the need to increase MSRV to 1.85

## 0.10.0 - 2025-02-26

### Changed

- The Brotli codec now supports the skippable frame encoding found in zstdmt (used by 7zip ZS and NanaZip). This is the
  default format, since it seems to be the default for user facing programs. The default data a frame contains is 128
  KiB.

## 0.9.0 - 2025-02-25

### Added

- Add `SevenZReader::file_compression_methods()`.

### Fixed

- Improve compatibility with third party programs (tested with 7-Zip ZS 1.5.6)
  bzip2, LZ4 and ZSTD now work flawless. BROTLI isn't compatible right now.

## 0.8.0 - 2025-02-25

### Added

- Optional support for compressing / decompressing with BROTLI
- Optional support for compressing with bzip2
- Optional support for compressing / decompressing with DEFLATE
- Optional support for compressing / decompressing with LZ4
- Optional support for compressing with ZStandard

### Changed

- Replaced all unsafe code from sevenz-rust2 and lzma-rust2 with safe alternatives
- sha2 is now an optional dependency that is activated when using the aes256 features
- Update of the documentation
- Removed the need to provide the length of a reader when reading an archive file

## 0.7.0 - 2025-02-24

This release should be mostly compatible with the old 0.6.1. The breaking changes are:

- Previously deprecated functionality were removed
- Spelling issues were fixed in some API names

### Added

- `SevenZReader::readFile()` added
- `SevenZArchiveEntry::new_file()` and `SevenZArchiveEntry::new_folder()` factory functions added
- Compression method COPY is now supported

### Changed

- Updated dependency bit-set v0.8
- Updated dependency bzip2 v0.5
- Updated dependency nt-time v0.10
- Use crc32fast instead of crc

### Fixed

- Replaces insecure usage of rand with getrandom
- Renamed `get_memery_usage()` into `get_memory_usage()`
- Renamed `compress_encypted()` into `compress_encrypted()`

### Removed

- Removed deprecated `FolderDecoder`. Use `BlockDecoder` instead
- Removed deprecated `SevenZWriter::create_archive_entry()`. Use `SevenZArchiveEntry::from_path()` instead

## 0.6.1 - 2024-07-17

- Fixed 'unsafe precondition (s) violated'. Closed #63

## 0.6.0 - 2024-04-05

- Added support for encrypted headers - close #55
- Return a consistent error in case the password is invalid - close #53

## 0.5.4 - 2023-12-13

- Added docs
- Renamed `FolderDecoder` to `BlockDecoder`
- Added method to compress paths in non-solid mode
- Fixed entry's compressed_size is always 0 when reading archives.

## 0.5.3

Fixed 'Too many open files' Reduce unnecessary public items #37

## 0.5.2 - 2023-08-24

Fixed file separator issue on Windows system #35

## 0.5.1 - 2023-08-23

Sub crate `lzma-rust` code optimization

## 0.5.0 - 2023-08-19

- Added support for BCJ2.
- Added multi-thread decompress example

## 0.4.3 - 2023-06-16

- Support write encoded header
- Added `LZMAWriter`

## 0.4.2 - 2023-06-10

- Removed unsafe code
- Changed `SevenZWriter.finish` method return inner writer
- Added wasm compress function
- Updates bzip dependency to the patch version of 0.4.4 ([#23](https://github.com/dyz1990/sevenz-rust/pull/23))

## 0.4.1 - 2023-06-07

- Fixed unable to build without default features

## 0.4.0 - 2023-06-03 - Solid compression

## 0.3.0 - 2023-06-02 - Encrypted compression

- Added Encrypted compression

## 0.2.11 - 2023-05-24

- Fixed numerical overflow

## 0.2.10 - 2023-04-18

- Change to use nt-time crate ([#20](https://github.com/dyz1990/sevenz-rust/pull/20))
- Fix typo ([#18](https://github.com/dyz1990/sevenz-rust/pull/18))
- make function generics less restrictive ([#17](https://github.com/dyz1990/sevenz-rust/pull/17))
- Solve warnings ([#16](https://github.com/dyz1990/sevenz-rust/pull/16))
- run rustfmt on code ([#15](https://github.com/dyz1990/sevenz-rust/pull/15))

## 0.2.9 - 2023-03-16

- Added bzip2 support ([#14](https://github.com/dyz1990/sevenz-rust/pull/14))

## 0.2.8 - 2023-03-06

- Fixed write bitset bugs

## 0.2.7 - 2023-03-05

- Fixed bug while read files info

## 0.2.6 - 2023-02-23

- Added zstd support and use enhanced filetime lib ([#11](https://github.com/dyz1990/sevenz-rust/pull/11))
- Fixed lzma encoder bugs

## 0.2.4 - 2023-02-16

- Changed return entry ref when pushing to writer ([#10](https://github.com/dyz1990/sevenz-rust/pull/10))

## 0.2.3 - 2023-02-07

- Fixed incorrect handling of 7z time

## 0.2.2 - 2023-01-31 - Create sub crate `lzma-rust`

- Move mod `lzma` to sub crate `lzma-rust`
- Modify GitHub Actions to run tests with --all-features

## 0.2.0 - 2023-01-08 - Added compression supporting

- Added compression supporting

## 0.1.5 - 2022-11-01 - Encrypted 7z files decompression supported

- Added aes256sha256 decode method
- Added wasm support
- Added new tests (for Delta and Copy) and GitHub Actions CI ([#5](https://github.com/dyz1990/sevenz-rust/pull/5))
  by [bfrazho](https://github.com/bfrazho)

## 0.1.4 - 2022-09-20 - Replace lzma/lzma2 decoder

- Chnaged new lzma/lzma2 decoder

## 0.1.3 - 2022-09-18 - add more bcj filters

- Added bcj arm/ppc/sparc and delta filters
- Added test for bcj x86 ([#3](https://github.com/dyz1990/sevenz-rust/pull/3)) by [bfrazho](https://github.com/bfrazho)

## 0.1.2 - 2022-09-14 - bcj x86 filter supported

- Added bcj x86 filter
- Added LZMA tests ([#2](https://github.com/dyz1990/sevenz-rust/pull/2)) by [bfrazho](https://github.com/bfrazho)
- Fixed extract empty file

## 0.1.1 - 2022-08-10 - Modify decompression function

## 0.1.0 - 2022-08-10 - Decompression
