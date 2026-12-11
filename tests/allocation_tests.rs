//! Tests that run the crate under an allocator which refuses allocations above a per-thread
//! size limit or beyond a per-thread budget of live bytes. The allocator can also exhaust the
//! memory of a thread on the first refusal. A refused allocation must make the crate return an
//! error.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    io::Cursor,
};

use sevenz_rust2::{Archive, ArchiveReader, Password};

/// No limit and no budget.
const UNLIMITED: usize = usize::MAX;

thread_local! {
    static LIMIT: Cell<usize> = const { Cell::new(UNLIMITED) };
    static BUDGET: Cell<usize> = const { Cell::new(UNLIMITED) };
    static EXHAUST_ON_REFUSAL: Cell<bool> = const { Cell::new(false) };
    static EXHAUSTED: Cell<bool> = const { Cell::new(false) };
    static LOWEST_BUDGET: Cell<usize> = const { Cell::new(UNLIMITED) };
}

/// Returns true when an allocation of `size` bytes exceeds the limit or memory is exhausted on
/// this thread. A refusal exhausts the memory when `EXHAUST_ON_REFUSAL` is set.
fn refuse(size: usize) -> bool {
    let refused = EXHAUSTED.with(Cell::get) || size > LIMIT.with(Cell::get);
    if refused && EXHAUST_ON_REFUSAL.with(Cell::get) {
        EXHAUSTED.with(|e| e.set(true));
    }
    refused
}

/// Takes `size` bytes from the budget of this thread. Returns false when they do not fit.
fn take_budget(size: usize) -> bool {
    BUDGET.with(|budget| match budget.get() {
        UNLIMITED => true,
        left if size <= left => {
            budget.set(left - size);
            LOWEST_BUDGET.with(|lowest| lowest.set(lowest.get().min(left - size)));
            true
        }
        _ => false,
    })
}

/// Returns `size` bytes to the budget of this thread.
fn return_budget(size: usize) {
    BUDGET.with(|budget| {
        if budget.get() != UNLIMITED {
            budget.set(budget.get().saturating_add(size).min(UNLIMITED - 1));
        }
    });
}

/// The system allocator with a per-thread limit on the size of one allocation and a
/// per-thread budget of live bytes.
struct LimitedAllocator;

unsafe impl GlobalAlloc for LimitedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if refuse(layout.size()) || !take_budget(layout.size()) {
            return std::ptr::null_mut();
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        return_budget(layout.size());
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if refuse(new_size) {
            return std::ptr::null_mut();
        }
        let old_size = layout.size();
        if new_size > old_size && !take_budget(new_size - old_size) {
            return std::ptr::null_mut();
        }
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if new_ptr.is_null() {
            return_budget(new_size.saturating_sub(old_size));
        } else if new_size < old_size {
            return_budget(old_size - new_size);
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: LimitedAllocator = LimitedAllocator;

/// Runs `f` with allocations larger than `limit` bytes refused on this thread.
fn with_allocation_limit<T>(limit: usize, f: impl FnOnce() -> T) -> T {
    LIMIT.with(|l| l.set(limit));
    let result = f();
    LIMIT.with(|l| l.set(UNLIMITED));
    result
}

/// Runs `f` with allocations larger than `limit` bytes refused on this thread. The first
/// refusal exhausts the memory, and the thread refuses every later allocation in `f`.
#[cfg(feature = "ppmd")]
fn with_exhausting_allocation_limit<T>(limit: usize, f: impl FnOnce() -> T) -> T {
    EXHAUST_ON_REFUSAL.with(|e| e.set(true));
    let result = with_allocation_limit(limit, f);
    EXHAUST_ON_REFUSAL.with(|e| e.set(false));
    EXHAUSTED.with(|e| e.set(false));
    result
}

/// Runs `f` with at most `budget` bytes of new allocations live on this thread.
fn with_allocation_budget<T>(budget: usize, f: impl FnOnce() -> T) -> T {
    BUDGET.with(|b| b.set(budget));
    let result = f();
    BUDGET.with(|b| b.set(UNLIMITED));
    result
}

/// Runs `f` and returns its result with the peak of its live bytes on this thread.
#[cfg(all(any(feature = "brotli", feature = "lz4"), feature = "compress"))]
fn with_peak_allocation<T>(f: impl FnOnce() -> T) -> (T, usize) {
    const START: usize = usize::MAX / 2;
    LOWEST_BUDGET.with(|lowest| lowest.set(START));
    let result = with_allocation_budget(START, f);
    (result, START - LOWEST_BUDGET.with(Cell::get))
}

/// Returns true when `result` failed because an allocation was refused.
fn is_allocation_error<T: std::fmt::Debug>(result: &Result<T, sevenz_rust2::Error>) -> bool {
    matches!(result, Err(e) if e.to_string().contains("cannot allocate"))
}

/// Encodes a value using the 7z NUMBER varint format.
fn write_number(out: &mut Vec<u8>, value: u64) {
    let mut first: u8 = 0;
    let mut mask: u8 = 0x80;
    let mut low = Vec::new();
    let mut i = 0u32;
    while i < 8 {
        if value < (1u64 << (7 * (i + 1))) {
            first |= (value >> (8 * i)) as u8;
            break;
        }
        first |= mask;
        mask >>= 1;
        low.push((value >> (8 * i)) as u8);
        i += 1;
    }
    out.push(first);
    out.extend_from_slice(&low);
}

/// Builds an archive with the `packed` streams and the `next_header` after them.
fn raw_7z_exact(packed: &[u8], next_header: &[u8]) -> Vec<u8> {
    let mut start = Vec::new();
    start.extend_from_slice(&(packed.len() as u64).to_le_bytes());
    start.extend_from_slice(&(next_header.len() as u64).to_le_bytes());
    start.extend_from_slice(&crc32fast::hash(next_header).to_le_bytes());
    let mut out = vec![0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0x00, 0x04];
    out.extend_from_slice(&crc32fast::hash(&start).to_le_bytes());
    out.extend_from_slice(&start);
    out.extend_from_slice(packed);
    out.extend_from_slice(next_header);
    out
}

/// A plain header with `num_files` empty entries with unique two-character names.
fn unique_names_header(num_files: u32) -> Vec<u8> {
    let mut nh = vec![0x01, 0x05]; // kHeader, kFilesInfo
    write_number(&mut nh, num_files as u64);
    let bits = num_files.div_ceil(8) as u64;
    nh.push(0x0E); // kEmptyStream
    write_number(&mut nh, bits);
    nh.resize(nh.len() + bits as usize, 0xFF);
    nh.push(0x11); // kName
    write_number(&mut nh, 6 * num_files as u64 + 1);
    nh.push(0x00); // external
    for i in 0..num_files {
        nh.extend_from_slice(&(0x100 + (i / 40000) as u16).to_le_bytes());
        nh.extend_from_slice(&(0x100 + (i % 40000) as u16).to_le_bytes());
        nh.extend_from_slice(&[0, 0]);
    }
    nh.extend_from_slice(&[0x00, 0x00]); // files_info props end, header end
    nh
}

/// The name index needs more than 1 MiB in one allocation.
/// `ArchiveReader::from_archive` cannot return an error. Reading an entry must return one.
#[test]
fn name_index_allocation_failure_returns_an_error() {
    let num_files = (1 << 20) / size_of::<usize>() as u32 + 1;
    let mut source = Cursor::new(raw_7z_exact(&[], &unique_names_header(num_files)));
    let archive = Archive::read(&mut source, &Password::empty()).unwrap();
    let name = archive.files[0].name().to_string();

    let result = with_allocation_limit(1 << 20, || {
        let mut reader = ArchiveReader::from_archive(archive, source, Password::empty());
        reader.read_file(&name).map(|_| ())
    });

    assert!(
        matches!(&result, Err(e) if e.to_string().contains("index")),
        "a name index that does not fit must be an error, got {result:?}"
    );
}

/// A plain header with one empty entry whose name holds `units`.
fn one_name_header(units: &[u16]) -> Vec<u8> {
    let mut nh = vec![
        0x01, // kHeader
        0x05, // kFilesInfo
        0x01, // num_files = 1
        0x0E, // kEmptyStream
        0x01, // property size
        0x80, // entry 0 has no stream
        0x11, // kName
    ];
    write_number(&mut nh, 2 * units.len() as u64 + 3);
    nh.push(0x00); // external
    for unit in units {
        nh.extend_from_slice(&unit.to_le_bytes());
    }
    nh.extend_from_slice(&[0x00, 0x00]); // name terminator
    nh.extend_from_slice(&[0x00, 0x00]); // files_info props end, header end
    nh
}

/// A name of 2^20 + 1 ASCII units grows its UTF-16 buffer to 4 MiB. A name of 1,000,000 CJK
/// units needs 3,000,000 bytes as UTF-8. Both allocations exceed the limit, and the header
/// fits under it. Opening the archive must return an error.
#[test]
fn entry_name_allocation_failure_returns_an_error() {
    let cases: [(&str, Vec<u16>, usize); 2] = [
        ("UTF-16 buffer", vec![0x61; (1 << 20) + 1], 3 << 20),
        ("UTF-8 name", vec![0x4E00; 1_000_000], 5 << 19),
    ];
    for (name, units, limit) in cases {
        let bytes = raw_7z_exact(&[], &one_name_header(&units));
        assert!(
            Archive::read(&mut Cursor::new(bytes.clone()), &Password::empty()).is_ok(),
            "{name}: the archive must open without a limit"
        );

        let result = with_allocation_limit(limit, || {
            Archive::read(&mut Cursor::new(bytes), &Password::empty()).map(|_| ())
        });
        assert!(
            matches!(&result, Err(e) if e.to_string().contains("entry name")),
            "{name}: a name that does not fit must be an error, got {result:?}"
        );
    }
}

/// A plain header with three blocks of two COPY coders each. The second coder of a block has
/// properties and feeds the first one through a bind pair. The header ends after the unpack
/// info.
fn small_blocks_header() -> Vec<u8> {
    let mut nh = vec![
        0x01, // kHeader
        0x04, // kMainStreamsInfo
        0x06, // kPackInfo
        0x00, // pack_pos
        0x03, // num_pack_streams
        0x09, // kSize
        0x01, 0x01, 0x01, // pack_sizes
        0x00, // pack_info end
        0x07, // kUnpackInfo
        0x0B, // kFolder
        0x03, // num_blocks
        0x00, // external
    ];
    for _ in 0..3 {
        nh.extend_from_slice(&[
            0x02, // num_coders
            0x01, 0x00, // simple COPY coder
            0x21, 0x00, 0x02, 0xAA, 0xBB, // simple COPY coder with two property bytes
            0x00, 0x01, // bind pair: in_index 0, out_index 1
        ]);
    }
    nh.push(0x0C); // kCodersUnpackSize
    nh.extend_from_slice(&[0x01; 6]);
    nh.push(0x00); // unpack_info end
    nh
}

/// Opens `bytes` under every budget from 0 bytes up until the result is no allocation error.
/// Under each budget, opening must return. That result must equal the result without a
/// budget.
fn assert_returns_under_every_budget(bytes: &[u8]) {
    let unlimited = format!(
        "{:?}",
        Archive::read(&mut Cursor::new(bytes.to_vec()), &Password::empty()).map(|_| ())
    );
    for budget in 0..65536 {
        let mut source = Cursor::new(bytes.to_vec());
        let result = with_allocation_budget(budget, || {
            Archive::read(&mut source, &Password::empty()).map(|_| ())
        });
        if !is_allocation_error(&result) {
            assert_eq!(format!("{result:?}"), unlimited, "budget {budget}");
            assert!(budget > 0, "the smallest budget must be refused");
            return;
        }
    }
    panic!("opening must finish under a budget below 64 KiB");
}

/// Each block allocates its coders, properties, bind pairs and streams. Opening the archive
/// must return under every budget.
#[test]
fn block_allocation_failure_returns_an_error() {
    assert_returns_under_every_budget(&raw_7z_exact(&[], &small_blocks_header()));
}

/// One coder declares 1 MiB of properties. The budget holds the header, which contains them,
/// and little more. Opening the archive must return an allocation error.
#[test]
fn coder_properties_allocation_failure_returns_an_error() {
    const PROPERTIES_SIZE: usize = 1 << 20;
    let mut header = vec![
        0x01, // kHeader
        0x04, // kMainStreamsInfo
        0x07, // kUnpackInfo
        0x0B, // kFolder
        0x01, // num_blocks
        0x00, // external
        0x01, // num_coders
        0x21, // coder flags: id_size=1, simple, has attributes
        0x00, // coder id = COPY
    ];
    write_number(&mut header, PROPERTIES_SIZE as u64);
    header.resize(header.len() + PROPERTIES_SIZE, 0x00);
    let budget = header.len() + 4096;
    let mut source = Cursor::new(raw_7z_exact(&[], &header));

    let result = with_allocation_budget(budget, || {
        Archive::read(&mut source, &Password::empty()).map(|_| ())
    });

    assert!(
        is_allocation_error(&result),
        "coder properties that do not fit must be an allocation error, got {result:?}"
    );
}

/// A plain header with two COPY blocks, CRCs for the pack streams, the blocks and the
/// sub-streams, and six entries. Three entries have streams. The others are an empty file, an
/// anti item and a directory. The entries have names and the time and attribute `properties`.
fn complete_header(properties: &[&[u8]]) -> Vec<u8> {
    let mut nh = vec![
        0x01, // kHeader
        0x04, // kMainStreamsInfo
        0x06, // kPackInfo
        0x00, // pack_pos
        0x02, // num_pack_streams
        0x09, // kSize
        0x02, 0x01, // pack_sizes
        0x0A, // kCRC
        0x01, // all defined
    ];
    nh.extend_from_slice(&[0x11; 8]); // pack stream CRCs
    nh.extend_from_slice(&[
        0x00, // pack_info end
        0x07, // kUnpackInfo
        0x0B, // kFolder
        0x02, // num_blocks
        0x00, // external
        0x01, 0x01, 0x00, // block 0: one simple COPY coder
        0x01, 0x01, 0x00, // block 1: one simple COPY coder
        0x0C, // kCodersUnpackSize
        0x02, 0x01, // unpack sizes
        0x0A, // kCRC
        0x00, // not all defined
        0x40, // block 1 has a CRC
    ]);
    nh.extend_from_slice(&[0x22; 4]); // block 1 CRC
    nh.extend_from_slice(&[
        0x00, // unpack_info end
        0x08, // kSubStreamsInfo
        0x0D, // kNumUnpackStream
        0x02, 0x01, // sub-streams per block
        0x09, // kSize
        0x01, // first sub-stream of block 0
        0x0A, // kCRC
        0x00, // not all defined
        0x80, // the first sub-stream of block 0 has a CRC
    ]);
    nh.extend_from_slice(&[0x33; 4]); // sub-stream CRC
    nh.extend_from_slice(&[
        0x00, // sub_streams_info end
        0x00, // streams_info end
        0x05, // kFilesInfo
        0x06, // num_files
        0x0E, 0x01, 0x1C, // kEmptyStream: entries 3, 4 and 5
        0x0F, 0x01, 0xC0, // kEmptyFile: entries 3 and 4
        0x10, 0x01, 0x40, // kAnti: entry 4
        0x11, 0x19, 0x00, // kName, 25 bytes, external
    ]);
    for name in b"abcdef" {
        nh.extend_from_slice(&[*name, 0x00, 0x00, 0x00]);
    }
    for property in properties {
        nh.extend_from_slice(property);
    }
    nh.extend_from_slice(&[0x00, 0x00]); // files_info props end, header end
    nh
}

/// Time and attribute properties for the six entries of `complete_header`.
fn time_and_attribute_properties() -> [Vec<u8>; 4] {
    let property = |head: &[u8], value: u8, len: usize| {
        let mut property = head.to_vec();
        property.resize(head.len() + len, value);
        property
    };
    [
        property(&[0x12, 0x0B, 0x00, 0x80, 0x00], 0x44, 8), // kCTime: entry 0 defined
        property(&[0x13, 0x32, 0x01, 0x00], 0x55, 48),      // kATime: all defined
        property(&[0x14, 0x13, 0x00, 0xC0, 0x00], 0x66, 16), // kMTime: entries 0 and 1 defined
        property(&[0x15, 0x13, 0x00, 0xF0, 0x00], 0x77, 16), // kWinAttributes: entries 0 to 3
    ]
}

/// The headers set every bit set the reader builds. Each time and attribute property also
/// appears alone. A bit set of the same size as a freed one fits under every budget the freed
/// one fits under. Opening each archive must return under every budget.
#[test]
fn header_allocation_failure_returns_an_error() {
    let properties = time_and_attribute_properties();
    let all: Vec<&[u8]> = properties.iter().map(Vec::as_slice).collect();
    let mut headers = vec![complete_header(&all)];
    headers.extend(all.iter().map(|property| complete_header(&[property])));

    for header in headers {
        let bytes = raw_7z_exact(&[], &header);
        let archive = Archive::read(&mut Cursor::new(bytes.clone()), &Password::empty()).unwrap();
        assert_eq!(archive.files.len(), 6);
        assert!(archive.files[4].is_anti_item());
        assert!(archive.files[5].is_directory());
        assert_eq!(archive.files[5].name(), "f");
        assert_returns_under_every_budget(&bytes);
    }
}

/// Plain headers that each end in a header error, with the `Debug` text of that error.
fn error_headers() -> Vec<(&'static str, Vec<u8>, &'static str)> {
    let mut too_many_files = vec![0x01, 0x05]; // kHeader, kFilesInfo
    write_number(&mut too_many_files, 1 << 40);

    let mut too_many_coders = vec![
        0x01, // kHeader
        0x04, // kMainStreamsInfo
        0x07, // kUnpackInfo
        0x0B, // kFolder
        0x01, // num_blocks
        0x00, // external
        0x41, // num_coders = 65
    ];
    // The padding raises the header length above 65, so the count limit admits 65 coders.
    too_many_coders.resize(too_many_coders.len() + 128, 0x00);

    let mut too_many_input_streams = vec![
        0x01, // kHeader
        0x04, // kMainStreamsInfo
        0x07, // kUnpackInfo
        0x0B, // kFolder
        0x01, // num_blocks
        0x00, // external
        0x01, // num_coders
        0x11, // coder flags: id_size=1, complex
        0x00, // coder id = COPY
        0x41, // num_in_streams = 65
        0x01, // num_out_streams
    ];
    // The padding raises the header length above 65, so the count limit admits 65 streams.
    too_many_input_streams.resize(too_many_input_streams.len() + 128, 0x00);

    let mut headers = vec![
        (
            "too many files",
            too_many_files,
            r#"Other("num files exceeds the available input")"#,
        ),
        (
            "missing kFolder",
            vec![
                0x01, // kHeader
                0x04, // kMainStreamsInfo
                0x07, // kUnpackInfo
                0x0A, // kCRC
                0x00, 0x00, 0x00,
            ],
            r#"Other("Expected kFolder")"#,
        ),
        (
            "missing kCodersUnpackSize",
            vec![
                0x01, // kHeader
                0x04, // kMainStreamsInfo
                0x07, // kUnpackInfo
                0x0B, // kFolder
                0x01, // num_blocks
                0x00, // external
                0x01, 0x01, 0x00, // block: one simple COPY coder
                0x0A, // kCRC
                0x00, 0x00, 0x00,
            ],
            r#"Other("Expected kCodersUnpackSize")"#,
        ),
        (
            "too many coders",
            too_many_coders,
            r#"Other("Block has too many coders")"#,
        ),
        (
            "too many input streams",
            too_many_input_streams,
            r#"Other("Block has too many input streams")"#,
        ),
        (
            "invalid UTF-16 name",
            vec![
                0x01, // kHeader
                0x05, // kFilesInfo
                0x01, // num_files
                0x11, // kName
                0x05, // property size
                0x00, // external
                0x00, 0xD8, // unpaired high surrogate
                0x00, 0x00, // name terminator
                0x00, 0x00, // files_info props end, header end
            ],
            r#"Other("entry name is invalid UTF-16")"#,
        ),
    ];
    for (name, id) in [
        ("external kCTime", 0x12),
        ("external kATime", 0x13),
        ("external kMTime", 0x14),
        ("external kWinAttributes", 0x15),
    ] {
        headers.push((
            name,
            vec![
                0x01, // kHeader
                0x05, // kFilesInfo
                0x01, // num_files
                id,   // time or attribute property
                0x02, // property size
                0x01, // all defined
                0x01, // external
                0x00, 0x00,
            ],
            "ExternalUnsupported",
        ));
    }
    headers
}

/// Each header ends in an error. Opening each archive must return under every budget.
#[test]
fn header_error_allocation_failure_returns_an_error() {
    for (name, header, error) in error_headers() {
        let bytes = raw_7z_exact(&[], &header);
        let result = Archive::read(&mut Cursor::new(bytes.clone()), &Password::empty());
        assert_eq!(
            format!("{:?}", result.map(|_| ())),
            format!("Err({error})"),
            "{name}"
        );
        assert_returns_under_every_budget(&bytes);
    }
}

/// The start header declares a next header beyond the end of the archive. The reader
/// allocates nothing before it rejects it. Opening the archive must return under a budget of
/// zero bytes.
#[test]
fn next_header_size_error_returns_under_a_zero_budget() {
    let mut start = Vec::new();
    start.extend_from_slice(&0u64.to_le_bytes()); // next_header_offset
    start.extend_from_slice(&1024u64.to_le_bytes()); // next_header_size
    start.extend_from_slice(&0u32.to_le_bytes()); // next_header_crc
    let mut bytes = vec![0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0x00, 0x04];
    bytes.extend_from_slice(&crc32fast::hash(&start).to_le_bytes());
    bytes.extend_from_slice(&start);
    let mut source = Cursor::new(bytes);

    let result = with_allocation_budget(0, || {
        Archive::read(&mut source, &Password::empty()).map(|_| ())
    });

    assert_eq!(
        format!("{result:?}"),
        r#"Err(Other("Cannot handle next_header_size"))"#
    );
}

/// An encoded header with `num_coders` chained PPMd coders that each need `memory_size` bytes
/// of model memory. Each coder reads the output of the next one, and the last one reads the
/// packed stream. It holds the five bytes that start the range decoder.
#[cfg(feature = "ppmd")]
fn ppmd_encoded_header(num_coders: u8, memory_size: u32) -> Vec<u8> {
    let mut header = vec![
        0x17, // kEncodedHeader
        0x06, // kPackInfo
        0x00, // pack_pos
        0x01, // num_pack_streams
        0x09, // kSize
        0x05, // pack_size
        0x00, // pack_info end
        0x07, // kUnpackInfo
        0x0B, // kFolder
        0x01, // num_blocks
        0x00, // external
        num_coders,
    ];
    for _ in 0..num_coders {
        header.extend_from_slice(&[
            0x23, // coder flags: id_size=3, simple, has attributes
            0x03, 0x04, 0x01, // coder id = PPMD
            0x05, // properties size
            0x06, // order
        ]);
        header.extend_from_slice(&memory_size.to_le_bytes());
    }
    for coder in 0..num_coders - 1 {
        header.extend_from_slice(&[coder, coder + 1]); // bind pair: in_index, out_index
    }
    header.push(0x0C); // kCodersUnpackSize
    header.resize(header.len() + usize::from(num_coders), 0x01);
    header.extend_from_slice(&[0x00, 0x00]); // unpack_info end, streams_info end
    header
}

/// The PPMd model memory exceeds the limit, and its refusal exhausts the memory. Opening the
/// archive must return an error.
#[cfg(feature = "ppmd")]
#[test]
fn ppmd_memory_allocation_failure_returns_an_error() {
    let mut source = Cursor::new(raw_7z_exact(&[0x00; 5], &ppmd_encoded_header(1, 16 << 20)));

    let result = with_exhausting_allocation_limit(1 << 20, || {
        Archive::read(&mut source, &Password::empty()).map(|_| ())
    });

    assert!(
        is_allocation_error(&result),
        "PPMd memory that does not fit must be an allocation error, got {result:?}"
    );
}

/// A plain header with `num_files` entries without a stream. A header byte describes eight
/// entries, and the header is padded to `num_files` bytes.
fn many_entries_header(num_files: usize) -> Vec<u8> {
    let mut nh = vec![0x01, 0x05]; // kHeader, kFilesInfo
    write_number(&mut nh, num_files as u64);
    let bits = num_files.div_ceil(8);
    nh.push(0x0E); // kEmptyStream
    write_number(&mut nh, bits as u64);
    nh.resize(nh.len() + bits, 0xFF);
    nh.extend_from_slice(&[0x00, 0x00]); // files_info props end, header end
    nh.resize(num_files + 16, 0x00);
    nh
}

/// An encoded header of one byte has a PPMd model of 1 GiB. The entry limit bounds the size
/// of the header and the memory of its decoder. The model must be rejected before it is
/// allocated.
#[cfg(all(feature = "ppmd", feature = "util"))]
#[test]
fn entry_limit_bounds_the_header_decoder() {
    let source = Cursor::new(raw_7z_exact(&[0x00; 5], &ppmd_encoded_header(1, 1 << 30)));
    let dest = tempfile::tempdir().unwrap();
    let limits = sevenz_rust2::ExtractLimits::new().max_entries(10);

    let result = with_allocation_limit(128 << 20, || {
        sevenz_rust2::decompress_with_limits(source, dest.path(), limits)
    });

    assert!(
        matches!(result, Err(sevenz_rust2::Error::MaxMemLimited { .. })),
        "the entry limit must reject the PPMd model, got {result:?}"
    );
}

/// An encoded header has two chained PPMd models of 40 MiB. Under the entry limit the decoders
/// of the header may use 64 MiB together.
#[cfg(all(feature = "ppmd", feature = "util"))]
#[test]
fn entry_limit_bounds_the_header_decoders_together() {
    let source = Cursor::new(raw_7z_exact(&[0x00; 5], &ppmd_encoded_header(2, 40 << 20)));
    let dest = tempfile::tempdir().unwrap();
    let limits = sevenz_rust2::ExtractLimits::new().max_entries(10);

    let result = sevenz_rust2::decompress_with_limits(source, dest.path(), limits);

    assert!(
        matches!(result, Err(sevenz_rust2::Error::MaxMemLimited { .. })),
        "the entry limit must reject the second PPMd model, got {result:?}"
    );
}

/// A header of 200 KB declares 200,000 entries. Their entry structures need more than 16 MB.
/// The entry limit must reject the archive before the entries are allocated.
#[cfg(feature = "util")]
#[test]
fn entry_limit_rejects_entries_before_their_allocation() {
    let source = Cursor::new(raw_7z_exact(&[], &many_entries_header(200_000)));
    let dest = tempfile::tempdir().unwrap();
    let limits = sevenz_rust2::ExtractLimits::new().max_entries(10);

    let result = with_allocation_budget(4 << 20, || {
        sevenz_rust2::decompress_with_limits(source, dest.path(), limits)
    });

    assert!(
        matches!(
            result,
            Err(sevenz_rust2::Error::EntryLimitExceeded {
                max: 10,
                actual: 200_000
            })
        ),
        "the entry limit must reject the archive, got {result:?}"
    );
}

/// A header of 400 KB fits a memory limit of 1 MiB. Its 400,000 entries need more than 16 MB.
/// The memory limit must reject the archive before the entries are allocated.
#[test]
fn memory_limit_covers_the_parsed_entries() {
    let source = Cursor::new(raw_7z_exact(&[], &many_entries_header(400_000)));

    let result = with_allocation_budget(4 << 20, || {
        ArchiveReader::new_with_memory_limit(source, Password::empty(), 1024).map(|_| ())
    });

    assert!(
        matches!(
            result,
            Err(sevenz_rust2::Error::MaxMemLimited { max_kb: 1024, .. })
        ),
        "the memory limit must reject the parsed entries, got {result:?}"
    );
}

/// A plain header with `num_files` entries without streams and the files info `properties`,
/// each an ID with its data. The header is padded to admit `num_files` items.
fn entries_header(num_files: usize, properties: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut nh = vec![0x01, 0x05]; // kHeader, kFilesInfo
    write_number(&mut nh, num_files as u64);
    let bits = num_files.div_ceil(8);
    nh.push(0x0E); // kEmptyStream
    write_number(&mut nh, bits as u64);
    nh.resize(nh.len() + bits, 0xFF);
    for (id, data) in properties {
        nh.push(*id);
        write_number(&mut nh, data.len() as u64);
        nh.extend_from_slice(data);
    }
    nh.extend_from_slice(&[0x00, 0x00]); // files_info props end, header end
    let len = nh.len().max(num_files + 16);
    nh.resize(len, 0x00);
    nh
}

/// The kName property for `names`, each a list of UTF-16 units.
fn names_property(names: impl Iterator<Item = Vec<u16>>) -> (u8, Vec<u8>) {
    let mut data = vec![0x00]; // not external
    for name in names {
        for unit in name.into_iter().chain([0]) {
            data.extend_from_slice(&unit.to_le_bytes());
        }
    }
    (0x11, data)
}

/// Returns the smallest memory limit in KiB under which the plain `header` opens.
fn smallest_memory_limit_kb(header: &[u8]) -> usize {
    smallest_archive_memory_limit_kb(&raw_7z_exact(&[], header))
}

/// Returns the smallest memory limit in KiB under which the archive `bytes` opens.
fn smallest_archive_memory_limit_kb(bytes: &[u8]) -> usize {
    let opens = |limit_kb| {
        Archive::read_with_memory_limit(&mut Cursor::new(&bytes), &Password::empty(), limit_kb)
            .is_ok()
    };
    let (mut low, mut high) = (1, 1 << 30);
    assert!(opens(high));
    while low < high {
        let mid = low + (high - low) / 2;
        if opens(mid) {
            high = mid
        } else {
            low = mid + 1
        }
    }
    low
}

/// Opens `header` under a memory limit of `limit_kb`.
fn open_header(header: &[u8], limit_kb: usize) -> Result<(), sevenz_rust2::Error> {
    let bytes = raw_7z_exact(&[], header);
    Archive::read_with_memory_limit(&mut Cursor::new(&bytes), &Password::empty(), limit_kb)
        .map(|_| ())
}

const NUM_FILES: usize = 100_000;

/// Each entry gets a name of 4 CJK units, which needs 12 bytes as UTF-8. The names must count
/// against the limit under which the entries without names open.
#[test]
fn memory_limit_covers_the_entry_names() {
    let limit_kb = smallest_memory_limit_kb(&entries_header(NUM_FILES, &[]));
    let names = names_property((0..NUM_FILES).map(|_| vec![0x4E00; 4]));

    let result = open_header(&entries_header(NUM_FILES, &[names]), limit_kb);

    assert!(
        matches!(result, Err(sevenz_rust2::Error::MaxMemLimited { .. })),
        "{result:?}"
    );
}

/// The kEmptyFile and kAnti bit sets of 100,000 bits need 25 KB. They must count against the
/// limit under which the entries without them open.
#[test]
fn memory_limit_covers_the_bit_sets() {
    let limit_kb = smallest_memory_limit_kb(&entries_header(NUM_FILES, &[]));
    let bits = vec![0x00; NUM_FILES.div_ceil(8)];

    let result = open_header(
        &entries_header(NUM_FILES, &[(0x0F, bits.clone()), (0x10, bits)]),
        limit_kb,
    );

    assert!(
        matches!(result, Err(sevenz_rust2::Error::MaxMemLimited { .. })),
        "{result:?}"
    );
}

/// A plain header of 2 MiB with one entry exceeds the header size an entry limit of 1 allows.
#[cfg(feature = "util")]
#[test]
fn entry_limit_bounds_the_plain_header() {
    let mut header = many_entries_header(1);
    header.resize(2 << 20, 0x00);
    let source = Cursor::new(raw_7z_exact(&[], &header));
    let dest = tempfile::tempdir().unwrap();
    let limits = sevenz_rust2::ExtractLimits::new().max_entries(1);

    let result = sevenz_rust2::decompress_with_limits(source, dest.path(), limits);

    assert!(
        matches!(&result, Err(sevenz_rust2::Error::Other(message)) if message.contains("entry limit")),
        "the entry limit must reject the header, got {result:?}"
    );
}

/// A decoded header of 2 MiB exceeds a memory limit of 1 MiB.
#[test]
fn memory_limit_covers_the_decoded_header() {
    let mut source = Cursor::new(copy_encoded_header_archive(2 << 20));

    let result = Archive::read_with_memory_limit(&mut source, &Password::empty(), 1024);

    assert!(
        matches!(
            result,
            Err(sevenz_rust2::Error::MaxMemLimited { max_kb: 1024, .. })
        ),
        "{result:?}"
    );
}

/// Pads `header` with zeros to `count` bytes, so the header length admits `count` items.
fn padded(mut header: Vec<u8>, count: usize) -> Vec<u8> {
    header.resize(count + 16, 0x00);
    header
}

/// A header that declares `count` blocks. The blocks are allocated before any is read.
fn many_blocks_header(count: usize) -> Vec<u8> {
    let mut nh = vec![0x01, 0x04, 0x07, 0x0B]; // kHeader, kMainStreamsInfo, kUnpackInfo, kFolder
    write_number(&mut nh, count as u64);
    nh.push(0x00); // external
    padded(nh, count)
}

/// A header with `count` pack streams and a CRC bit for each. The CRC values are absent.
fn many_pack_crcs_header(count: usize) -> Vec<u8> {
    let mut nh = vec![0x01, 0x04, 0x06, 0x00]; // kHeader, kMainStreamsInfo, kPackInfo, pack_pos
    write_number(&mut nh, count as u64);
    nh.extend_from_slice(&[0x0A, 0x00]); // kCRC, not all defined
    nh.resize(nh.len() + count.div_ceil(8), 0x00);
    nh.extend_from_slice(&[0x00, 0x00, 0x00]); // pack info end, streams info end, header end
    padded(nh, count)
}

/// A header with one block that declares `count` sub-streams without their sizes.
fn many_sub_streams_header(count: usize) -> Vec<u8> {
    let mut nh = vec![
        0x01, 0x04, // kHeader, kMainStreamsInfo
        0x06, 0x00, 0x01, 0x09, 0x01, 0x00, // kPackInfo: one pack stream of 1 byte
        0x07, 0x0B, 0x01, 0x00, // kUnpackInfo, kFolder, one block, external
        0x01, 0x01, 0x00, // one coder: COPY
        0x0C, 0x01, 0x00, // kCodersUnpackSize: 1 byte, unpack info end
        0x08, 0x0D, // kSubStreamsInfo, kNumUnpackStream
    ];
    write_number(&mut nh, count as u64);
    nh.extend_from_slice(&[0x00, 0x00, 0x00]); // sub-streams end, streams info end, header end
    padded(nh, count)
}

/// Each header of 200 KB fits a memory limit of 1 MiB. Its parsed structures need more than
/// 1 MB. The memory limit must reject the archive before the structures are allocated.
#[test]
fn memory_limit_covers_the_parsed_header() {
    for (name, header) in [
        ("blocks", many_blocks_header(200_000)),
        ("pack CRCs", many_pack_crcs_header(200_000)),
        ("sub-streams", many_sub_streams_header(200_000)),
    ] {
        let mut source = Cursor::new(raw_7z_exact(&[0x00], &header));

        let result = with_allocation_budget(4 << 20, || {
            Archive::read_with_memory_limit(&mut source, &Password::empty(), 1024).map(|_| ())
        });

        assert!(
            matches!(
                result,
                Err(sevenz_rust2::Error::MaxMemLimited { max_kb: 1024, .. })
            ),
            "the memory limit must reject the parsed {name}, got {result:?}"
        );
    }
}

/// A solid archive stored with COPY. An entry of 8 MiB comes before a small entry.
#[cfg(feature = "compress")]
fn solid_archive_with_a_large_first_entry() -> Vec<u8> {
    use sevenz_rust2::{
        ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod, SourceReader,
    };

    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::COPY)]);
    let entries = vec![
        ArchiveEntry::new_file("large"),
        ArchiveEntry::new_file("small"),
    ];
    let readers = vec![
        SourceReader::new(Cursor::new(vec![0u8; 8 << 20])),
        SourceReader::new(Cursor::new(b"small".to_vec())),
    ];
    writer.push_archive_entries(entries, readers).unwrap();
    writer.finish().unwrap().into_inner()
}

/// Reading the small entry of a solid block must not buffer the large entry before it.
#[cfg(feature = "compress")]
#[test]
fn read_file_does_not_buffer_the_other_entries_of_a_solid_block() {
    let source = Cursor::new(solid_archive_with_a_large_first_entry());
    let mut reader = ArchiveReader::new(source, Password::empty()).unwrap();
    reader.set_thread_count(1);

    let result = with_allocation_budget(4 << 20, || reader.read_file("small"));

    assert_eq!(result.unwrap(), b"small");
}

/// A plain header with `num_files` entries without a stream. Each name holds `name_len` units,
/// and the last unit makes it unique.
fn long_names_header(num_files: u16, name_len: usize) -> Vec<u8> {
    let mut nh = vec![0x01, 0x05]; // kHeader, kFilesInfo
    write_number(&mut nh, num_files as u64);
    let bits = (num_files as usize).div_ceil(8);
    nh.push(0x0E); // kEmptyStream
    write_number(&mut nh, bits as u64);
    nh.resize(nh.len() + bits, 0xFF);
    nh.push(0x11); // kName
    write_number(&mut nh, 2 * (name_len as u64 + 1) * num_files as u64 + 1);
    nh.push(0x00); // external
    for i in 0..num_files {
        for _ in 1..name_len {
            nh.extend_from_slice(&0x61u16.to_le_bytes());
        }
        nh.extend_from_slice(&(0x100 + i).to_le_bytes());
        nh.extend_from_slice(&[0, 0]);
    }
    nh.extend_from_slice(&[0x00, 0x00]); // files_info props end, header end
    nh
}

/// The names of 1,000 entries hold 4 MB. Looking up an entry by its name must not copy them.
#[test]
fn name_index_does_not_copy_the_names() {
    let source = Cursor::new(raw_7z_exact(&[], &long_names_header(1000, 4096)));
    let reader = ArchiveReader::new(source, Password::empty()).unwrap();
    let name = reader.archive().files[999].name().to_string();

    let result = with_allocation_budget(1 << 20, || {
        let mut methods = Vec::new();
        reader.file_compression_methods(&name, &mut methods)
    });

    assert!(
        result.is_ok(),
        "the name lookup must succeed, got {result:?}"
    );
}

/// An archive whose header of `size` bytes is encoded with COPY.
fn copy_encoded_header_archive(size: usize) -> Vec<u8> {
    let mut packed = vec![0x01, 0x00]; // kHeader, header end
    packed.resize(size, 0x00);
    let mut nh = vec![0x17, 0x06, 0x00, 0x01, 0x09]; // kEncodedHeader, kPackInfo, one stream
    write_number(&mut nh, size as u64);
    nh.extend_from_slice(&[
        0x00, // pack info end
        0x07, 0x0B, 0x01, 0x00, // kUnpackInfo, kFolder, one block, external
        0x01, 0x01, 0x00, // one coder: COPY
        0x0C, // kCodersUnpackSize
    ]);
    write_number(&mut nh, size as u64);
    nh.extend_from_slice(&[0x00, 0x00]); // unpack info end, streams info end
    raw_7z_exact(&packed, &nh)
}

/// An archive whose encoded header stores `decoded` with COPY. The streams info of the encoded
/// header declares `extra_pack_streams` empty pack streams after the one of the header and is
/// followed by `padding` bytes.
fn copy_encoded_header_archive_with(
    decoded: &[u8],
    extra_pack_streams: usize,
    padding: usize,
) -> Vec<u8> {
    let mut nh = vec![0x17, 0x06, 0x00]; // kEncodedHeader, kPackInfo, pack_pos
    write_number(&mut nh, 1 + extra_pack_streams as u64);
    nh.push(0x09); // kSize
    write_number(&mut nh, decoded.len() as u64);
    nh.resize(nh.len() + extra_pack_streams, 0x00);
    nh.extend_from_slice(&[
        0x00, // pack info end
        0x07, 0x0B, 0x01, 0x00, // kUnpackInfo, kFolder, one block, external
        0x01, 0x01, 0x00, // one coder: COPY
        0x0C, // kCodersUnpackSize
    ]);
    write_number(&mut nh, decoded.len() as u64);
    nh.extend_from_slice(&[0x00, 0x00]); // unpack info end, streams info end
    nh.resize(nh.len() + padding, 0x00);
    raw_7z_exact(decoded, &nh)
}

/// The encoded header of 600 KiB and the decoded header of 600 KiB each fit a memory limit of
/// 1 MiB. The encoded header is freed before the decoded header is read.
#[test]
fn encoded_header_buffer_is_freed_before_the_decoded_header() {
    let mut decoded = vec![0x01, 0x00]; // kHeader, header end
    decoded.resize(600 << 10, 0x00);
    let bytes = copy_encoded_header_archive_with(&decoded, 0, 600 << 10);

    let result = Archive::read_with_memory_limit(&mut Cursor::new(bytes), &Password::empty(), 1024);

    assert!(result.is_ok(), "{:?}", result.map(|_| ()));
}

/// The streams info of an encoded header declares 100,000 pack streams. They are freed with
/// the encoded header, and the decoded header opens under the limit it needs alone.
#[test]
fn encoded_header_streams_are_freed_before_the_decoded_header() {
    let decoded = many_entries_header(200_000);
    let limit_kb =
        smallest_archive_memory_limit_kb(&copy_encoded_header_archive_with(&decoded, 0, 0));
    let bytes = copy_encoded_header_archive_with(&decoded, 100_000, 0);

    let result =
        Archive::read_with_memory_limit(&mut Cursor::new(bytes), &Password::empty(), limit_kb);

    assert!(result.is_ok(), "{:?}", result.map(|_| ()));
}

/// A decoded header of 600 KiB fits a memory limit of 1 MiB. Its buffer must not grow past
/// the header.
#[test]
fn decoded_header_buffer_holds_the_header_size() {
    let mut source = Cursor::new(copy_encoded_header_archive(600 << 10));

    let result = with_allocation_budget(900 << 10, || {
        Archive::read_with_memory_limit(&mut source, &Password::empty(), 1024).map(|_| ())
    });

    assert!(
        result.is_ok(),
        "the decoded header must fit, got {result:?}"
    );
}

/// A decoded header of 8 MiB with no entries exceeds the header size an entry limit of 10
/// allows. The entry limit must reject the header before it is decoded.
#[cfg(feature = "util")]
#[test]
fn entry_limit_bounds_the_decoded_header() {
    let source = Cursor::new(copy_encoded_header_archive(8 << 20));
    let dest = tempfile::tempdir().unwrap();
    let limits = sevenz_rust2::ExtractLimits::new().max_entries(10);

    let result = with_allocation_budget(4 << 20, || {
        sevenz_rust2::decompress_with_limits(source, dest.path(), limits)
    });

    assert!(
        matches!(&result, Err(sevenz_rust2::Error::Other(message)) if message.contains("entry limit")),
        "the entry limit must reject the header, got {result:?}"
    );
}

/// An archive without entries has an encoded header with one block and one pack stream. An
/// entry limit of 0 must accept it.
#[cfg(feature = "util")]
#[test]
fn entry_limit_of_zero_accepts_an_encoded_header() {
    let source = Cursor::new(copy_encoded_header_archive(64));
    let dest = tempfile::tempdir().unwrap();
    let limits = sevenz_rust2::ExtractLimits::new().max_entries(0);

    let result = sevenz_rust2::decompress_with_limits(source, dest.path(), limits);

    assert!(result.is_ok(), "got {result:?}");
}

/// Each header of 200 KB declares 200,000 blocks, pack streams or sub-streams. A valid archive
/// has no more of them than it has entries. The entry limit must reject the archive before
/// they are allocated.
#[cfg(feature = "util")]
#[test]
fn entry_limit_covers_the_streams_of_the_header() {
    for (name, header) in [
        ("blocks", many_blocks_header(200_000)),
        ("pack streams", many_pack_crcs_header(200_000)),
        ("sub-streams", many_sub_streams_header(200_000)),
    ] {
        let source = Cursor::new(raw_7z_exact(&[0x00], &header));
        let dest = tempfile::tempdir().unwrap();
        let limits = sevenz_rust2::ExtractLimits::new().max_entries(10);

        let result = with_allocation_budget(1 << 20, || {
            sevenz_rust2::decompress_with_limits(source, dest.path(), limits)
        });

        assert!(
            matches!(
                result,
                Err(sevenz_rust2::Error::EntryLimitExceeded { max: 10, .. })
            ),
            "the entry limit must reject the {name}, got {result:?}"
        );
    }
}

/// Returns `len` pseudo-random bytes, which compress to about their size.
#[cfg(feature = "compress")]
fn random_bytes(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// Returns an archive with one entry of `data` compressed with `method`.
#[cfg(feature = "compress")]
fn archive_of(method: sevenz_rust2::EncoderConfiguration, data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut writer = sevenz_rust2::ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
    writer.set_content_methods(vec![method]);
    writer
        .push_archive_entry(sevenz_rust2::ArchiveEntry::new_file("a"), Some(data))
        .unwrap();
    writer.finish().unwrap();
    bytes
}

/// Returns the peak of live bytes in KiB while the entries of the archive `bytes` decode.
#[cfg(all(any(feature = "brotli", feature = "lz4"), feature = "compress"))]
fn decode_peak_kb(bytes: &[u8]) -> usize {
    let mut reader = ArchiveReader::new(Cursor::new(bytes), Password::empty()).unwrap();
    reader.set_thread_count(1);
    let (result, peak) = with_peak_allocation(|| {
        reader.for_each_entries(|_, data| {
            std::io::copy(data, &mut std::io::sink())?;
            Ok(true)
        })
    });
    result.unwrap();
    peak >> 10
}

/// A stream of eight zstdmt Brotli frames decodes in the memory of one frame.
#[cfg(all(feature = "brotli", feature = "compress"))]
#[test]
fn brotli_frames_are_decoded_one_after_another() {
    use sevenz_rust2::encoder_options::BrotliOptions;

    let options = || BrotliOptions::from_quality_window(5, 20).with_skippable_frame_size(256 << 10);
    let one = decode_peak_kb(&archive_of(options().into(), &random_bytes(256 << 10)));
    let eight = decode_peak_kb(&archive_of(options().into(), &random_bytes(2 << 20)));

    assert!(
        eight <= one + 64,
        "one frame needs {one} KiB, eight frames need {eight} KiB"
    );
}

/// A stream of two zstdmt LZ4 frames decodes in the memory of one frame.
#[cfg(all(feature = "lz4", feature = "compress"))]
#[test]
fn lz4_frames_are_decoded_one_after_another() {
    use sevenz_rust2::encoder_options::Lz4Options;

    let options = || Lz4Options::default().with_skippable_frame_size(1 << 20);
    let one = decode_peak_kb(&archive_of(options().into(), &random_bytes(1 << 20)));
    let two = decode_peak_kb(&archive_of(options().into(), &random_bytes(2 << 20)));

    assert!(
        two <= one + 16,
        "one frame needs {one} KiB, two frames need {two} KiB"
    );
}

/// 50,000 entries without names open under the smallest limit that admits them. Their name
/// index needs 8 bytes for each entry, more than the header buffer that was freed. The index
/// must not exceed the limit.
#[test]
fn memory_limit_covers_the_name_index() {
    let num_files = 50_000;
    let header = entries_header(num_files, &[]);
    let limit_kb = smallest_memory_limit_kb(&header);
    let source = Cursor::new(raw_7z_exact(&[], &header));
    let mut reader =
        ArchiveReader::new_with_memory_limit(source, Password::empty(), limit_kb).unwrap();

    let result = reader.read_file("a");

    assert!(
        matches!(result, Err(sevenz_rust2::Error::MaxMemLimited { .. })),
        "{result:?}"
    );
}

/// An LZMA or LZMA2 coder with a dictionary of 64 MiB decodes 4 KiB of data. It needs memory
/// for the data and fits a limit of 1 MiB.
#[cfg(feature = "compress")]
#[test]
fn lzma_dictionary_larger_than_the_data_fits_a_smaller_limit() {
    use sevenz_rust2::encoder_options::{Lzma2Options, LzmaOptions};

    let mut lzma = LzmaOptions::default();
    lzma.set_dictionary_size(64 << 20);
    let mut lzma2 = Lzma2Options::default();
    lzma2.set_dictionary_size(64 << 20);
    let data = random_bytes(4096);

    for (name, method) in [("LZMA", lzma.into()), ("LZMA2", lzma2.into())] {
        let bytes = archive_of(method, &data);
        let mut reader =
            ArchiveReader::new_with_memory_limit(Cursor::new(&bytes), Password::empty(), 1024)
                .unwrap();

        let result = reader.read_file("a");

        assert_eq!(result.ok().as_deref(), Some(&data[..]), "{name}");
    }
}
