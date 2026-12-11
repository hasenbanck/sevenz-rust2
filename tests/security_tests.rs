//! Security regression tests for malicious-archive handling in the decode paths.

#![cfg(all(feature = "compress", feature = "util"))]

use std::io::Cursor;

use sevenz_rust2::{
    ArchiveEntry, ArchiveReader, ArchiveWriter, Error, ExtractLimits, Password, decompress,
    decompress_file_with_limits, decompress_with_extract_fn_and_limits, decompress_with_limits,
};
use tempfile::tempdir;

/// Builds a valid single-file archive whose only entry has the given (attacker-chosen) name.
fn archive_with_entry_name(name: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
        let entry = ArchiveEntry::new_file(name);
        writer
            .push_archive_entry(entry, Some(b"pwned" as &[u8]))
            .unwrap();
        writer.finish().unwrap();
    }
    bytes
}

/// A Windows-style backslash-traversal entry name must be rejected on every platform when
/// extracting through the public `decompress` API (the sibling tests in
/// `decompression_tests.rs` cover the `..` and absolute `/` vectors). This exercises the
/// backslash-normalization branch of the internal path guard end-to-end.
#[test]
fn decompress_rejects_backslash_traversal() {
    let temp = tempdir().unwrap();
    let dest = temp.path().join("out");

    // `..\..\sevenz_pwned_backslash` escapes up out of `dest` on a Windows-authored
    // archive; the target sits inside the sandbox so a stray write is detectable.
    let escaped = temp.path().join("sevenz_pwned_backslash");
    assert!(!escaped.exists());

    let bytes = archive_with_entry_name("..\\..\\sevenz_pwned_backslash");
    let result = decompress(Cursor::new(bytes.as_slice()), &dest);

    assert!(result.is_err(), "backslash traversal must be rejected");
    assert!(
        !escaped.exists(),
        "file must not be written outside the destination"
    );
}

/// Extracts an archive with a single entry of the given name and asserts that the name is
/// rejected and that nothing is written to the destination.
#[cfg(windows)]
fn assert_entry_name_rejected(name: &str) {
    let temp = tempdir().unwrap();
    let dest = temp.path().join("out");

    let bytes = archive_with_entry_name(name);
    let result = decompress(Cursor::new(bytes.as_slice()), &dest);

    assert!(result.is_err(), "entry name {name:?} must be rejected");
    let written: Vec<_> = std::fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != "out")
        .collect();
    assert!(written.is_empty(), "{name:?} wrote {written:?}");
    if dest.exists() {
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0, "{name:?}");
    }
}

/// On Windows `PathBuf::push` replaces the whole path when the pushed component carries a
/// drive prefix. A drive after the first component reaches the push as a normal component
/// and would write the file to the current directory of that drive.
#[cfg(windows)]
#[test]
fn decompress_rejects_drive_prefix_in_later_component() {
    assert_entry_name_rejected("a/C:pwned.txt");
    assert_entry_name_rejected("a\\D:pwned.txt");
    assert_entry_name_rejected("a/C:/pwned.txt");
}

/// Windows opens a reserved device name in any directory as the device, writes an
/// alternate data stream for a name with a colon and trims trailing dots and spaces.
#[cfg(windows)]
#[test]
fn decompress_rejects_windows_device_stream_and_trimmed_names() {
    for name in ["CON", "a/nul.txt", "a/x:stream", "a/b.", "a/b ", "..."] {
        assert_entry_name_rejected(name);
    }
}

/// A directory entry without a normal component names the destination itself. It is
/// harmless, and the other entries of the archive are extracted.
#[test]
fn decompress_accepts_directory_entry_naming_the_destination() {
    for name in ["", ".", "./"] {
        let mut bytes = Vec::new();
        {
            let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
            writer
                .push_archive_entry::<&[u8]>(ArchiveEntry::new_directory(name), None)
                .unwrap();
            writer
                .push_archive_entry(ArchiveEntry::new_file("a.txt"), Some(b"data" as &[u8]))
                .unwrap();
            writer.finish().unwrap();
        }
        let temp = tempdir().unwrap();
        let dest = temp.path().join("out");

        decompress(Cursor::new(bytes.as_slice()), &dest).unwrap();

        assert_eq!(
            std::fs::read(dest.join("a.txt")).unwrap(),
            b"data",
            "{name:?}"
        );
    }
}

/// A file entry without a normal component must not replace a destination that is a
/// symbolic link.
#[cfg(unix)]
#[test]
fn decompress_keeps_symlinked_destination() {
    let temp = tempdir().unwrap();
    let real = temp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let dest = temp.path().join("out");
    std::os::unix::fs::symlink(&real, &dest).unwrap();

    let bytes = archive_with_entry_name("");
    let result = decompress(Cursor::new(bytes.as_slice()), &dest);

    assert!(result.is_err(), "empty entry name must be rejected");
    assert!(std::fs::symlink_metadata(&dest).unwrap().is_symlink());
}

/// Creates `outside/victim.txt` and a destination `out` that holds the symbolic link
/// `out/link` to `outside`.
#[cfg(unix)]
fn destination_with_symlink(temp: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let outside = temp.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("victim.txt"), b"keep").unwrap();
    let dest = temp.join("out");
    std::fs::create_dir(&dest).unwrap();
    std::os::unix::fs::symlink(&outside, dest.join("link")).unwrap();
    (dest, outside)
}

/// A symbolic link inside the destination must not lead an entry outside of it.
#[cfg(unix)]
#[test]
fn decompress_does_not_follow_symlink_in_destination() {
    for name in ["link/victim.txt", "link/new/x.txt"] {
        let temp = tempdir().unwrap();
        let (dest, outside) = destination_with_symlink(temp.path());

        let bytes = archive_with_entry_name(name);
        let result = decompress(Cursor::new(bytes.as_slice()), &dest);

        assert!(result.is_err(), "{name:?} must be rejected");
        assert_eq!(std::fs::read(outside.join("victim.txt")).unwrap(), b"keep");
        assert!(!outside.join("new").exists(), "{name:?}");
    }
}

/// A directory entry must not create a directory through a symbolic link.
#[cfg(unix)]
#[test]
fn decompress_does_not_create_directory_through_symlink() {
    let temp = tempdir().unwrap();
    let (dest, outside) = destination_with_symlink(temp.path());

    let mut bytes = Vec::new();
    {
        let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
        writer
            .push_archive_entry::<&[u8]>(ArchiveEntry::new_directory("link/newdir"), None)
            .unwrap();
        writer.finish().unwrap();
    }
    let result = decompress(Cursor::new(bytes.as_slice()), &dest);

    assert!(result.is_err(), "directory entry must be rejected");
    assert!(!outside.join("newdir").exists());
}

/// The path a custom extract function receives must not be a symbolic link that points
/// outside the destination.
#[cfg(unix)]
#[test]
fn decompress_does_not_pass_symlink_to_extract_fn() {
    let temp = tempdir().unwrap();
    let (dest, outside) = destination_with_symlink(temp.path());
    std::os::unix::fs::symlink(outside.join("victim.txt"), dest.join("file")).unwrap();

    let bytes = archive_with_entry_name("file");
    let result = sevenz_rust2::decompress_with_extract_fn(
        Cursor::new(bytes.as_slice()),
        &dest,
        |_, reader, path| {
            let mut file = std::fs::File::create(path)?;
            std::io::copy(reader, &mut file)?;
            Ok(true)
        },
    );

    assert!(result.is_err(), "symlink entry path must be rejected");
    assert_eq!(std::fs::read(outside.join("victim.txt")).unwrap(), b"keep");
}

const SEVEN_Z_SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];

/// CRC-32/ISO-HDLC over the start/next headers, reusing the crate's own `crc32fast`
/// dependency (available to integration tests) so the crafted archives pass verification.
fn crc32(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

// 7z structure IDs used by the crafted headers.
const K_END: u8 = 0x00;
const K_HEADER: u8 = 0x01;
const K_MAIN_STREAMS_INFO: u8 = 0x04;
const K_FILES_INFO: u8 = 0x05;
const K_PACK_INFO: u8 = 0x06;
const K_UNPACK_INFO: u8 = 0x07;
const K_SUB_STREAMS_INFO: u8 = 0x08;
const K_SIZE: u8 = 0x09;
const K_FOLDER: u8 = 0x0B;
const K_CODERS_UNPACK_SIZE: u8 = 0x0C;
const K_NUM_UNPACK_STREAM: u8 = 0x0D;
const K_EMPTY_STREAM: u8 = 0x0E;
const K_NAME: u8 = 0x11;
const K_DUMMY: u8 = 0x19;

/// Encodes a value using the 7z NUMBER varint format, matching the reader's decoder.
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

/// Reference decoder mirroring `reader::read_variable_u64`, used only to prove the
/// `write_number` encoder above round-trips (so the crafted headers are well-formed).
fn read_number(bytes: &[u8]) -> u64 {
    let first = bytes[0] as u64;
    let mut mask = 0x80u64;
    let mut value = 0u64;
    let mut rest = bytes[1..].iter();
    for i in 0..8 {
        if (first & mask) == 0 {
            return value | ((first & (mask - 1)) << (8 * i));
        }
        value |= (*rest.next().unwrap() as u64) << (8 * i);
        mask >>= 1;
    }
    value
}

#[test]
fn number_codec_roundtrips() {
    for v in [
        0u64,
        1,
        127,
        128,
        0x1234,
        0xFFFF,
        1 << 32,
        1 << 62,
        u64::MAX - 1,
    ] {
        let mut buf = Vec::new();
        write_number(&mut buf, v);
        assert_eq!(read_number(&buf), v, "roundtrip failed for {v:#x}");
    }
}

/// Assembles a raw 7z file: signature header + (empty pack area) + `next_header` placed
/// immediately after the signature header, with `declared_next_header_size` written into
/// the start header (normally the real length, but overridable to fake an oversized one).
fn raw_7z(next_header: &[u8], declared_next_header_size: u64) -> Vec<u8> {
    let mut start = [0u8; 20];
    start[0..8].copy_from_slice(&0u64.to_le_bytes()); // next_header_offset
    start[8..16].copy_from_slice(&declared_next_header_size.to_le_bytes());
    start[16..20].copy_from_slice(&crc32(next_header).to_le_bytes());
    let start_crc = crc32(&start);

    let mut out = Vec::new();
    out.extend_from_slice(&SEVEN_Z_SIGNATURE);
    out.extend_from_slice(&[0x00, 0x04]); // format version major.minor
    out.extend_from_slice(&start_crc.to_le_bytes());
    out.extend_from_slice(&start);
    out.extend_from_slice(next_header);
    out
}

/// Convenience: build a file whose start header truthfully describes `next_header`.
fn raw_7z_exact(next_header: &[u8]) -> Vec<u8> {
    raw_7z(next_header, next_header.len() as u64)
}

fn open_err(bytes: &[u8]) -> Result<(), String> {
    match ArchiveReader::new(Cursor::new(bytes.to_vec()), Password::empty()) {
        Ok(_) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// A tiny archive declaring a multi-exabyte next-header size must be rejected before the next
/// header buffer is allocated.
#[test]
fn oversized_next_header_size_is_rejected() {
    let bytes = raw_7z(&[], 1u64 << 63);
    assert!(
        open_err(&bytes).is_err(),
        "an oversized next-header size must be rejected, not allocated"
    );
}

/// A start header whose `next_header_offset` is near `u64::MAX` must be rejected, not overflow
/// the `SIGNATURE_HEADER_SIZE + next_header_offset` addition (a panic under the overflow checks
/// enabled in debug/test builds; a wrap to a bogus seek in release).
#[test]
fn overflowing_next_header_offset_is_rejected() {
    let next_header: &[u8] = &[K_HEADER, K_END];
    let mut start = [0u8; 20];
    start[0..8].copy_from_slice(&u64::MAX.to_le_bytes()); // next_header_offset
    start[8..16].copy_from_slice(&(next_header.len() as u64).to_le_bytes());
    start[16..20].copy_from_slice(&crc32(next_header).to_le_bytes());
    let start_crc = crc32(&start);

    let mut out = Vec::new();
    out.extend_from_slice(&SEVEN_Z_SIGNATURE);
    out.extend_from_slice(&[0x00, 0x04]);
    out.extend_from_slice(&start_crc.to_le_bytes());
    out.extend_from_slice(&start);
    out.extend_from_slice(next_header);

    assert!(
        open_err(&out).is_err(),
        "an overflowing next_header_offset must be rejected, not panic"
    );
}

/// A tiny header declaring an astronomically large `num_files` must be rejected before
/// the `vec![Default::default(); num_files]` allocation.
#[test]
fn oversized_num_files_is_rejected() {
    let mut nh = vec![K_HEADER, K_FILES_INFO];
    write_number(&mut nh, 1u64 << 62); // num_files
    assert!(
        open_err(&raw_7z_exact(&nh)).is_err(),
        "an oversized num_files must be rejected"
    );
}

/// A coder declaring an astronomically large properties size must be rejected before the
/// `vec![0u8; properties_size]` allocation.
#[test]
fn oversized_properties_size_is_rejected() {
    let mut nh = vec![
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks = 1
        0x00, // external = 0
        0x01, // num_coders = 1
        0x21, // coder flags: id_size=1, has_attributes
        0x00, // coder id byte
    ];
    write_number(&mut nh, 1u64 << 62); // properties_size
    assert!(
        open_err(&raw_7z_exact(&nh)).is_err(),
        "an oversized properties size must be rejected"
    );
}

/// `num_files == 1` but the names blob encodes two (empty) names. The reader must not
/// index `files[1]` out of bounds.
#[test]
fn names_blob_longer_than_num_files_is_rejected() {
    let mut nh = vec![K_HEADER, K_FILES_INFO];
    write_number(&mut nh, 1); // num_files = 1
    nh.push(K_NAME);
    write_number(&mut nh, 5); // property size = external(1) + 4 name bytes
    nh.push(0x00); // external = 0
    nh.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // two empty UTF-16 names
    nh.push(K_END);
    assert!(
        open_err(&raw_7z_exact(&nh)).is_err(),
        "more names than files must be rejected, not panic"
    );
}

/// `num_files` streamed files but only one sub-stream. Indexing the per-sub-stream CRC /
/// size arrays by the file counter must be bounds-checked, not panic.
#[test]
fn more_streamed_files_than_substreams_is_rejected() {
    let nh: &[u8] = &[
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        0x06, // K_PACK_INFO
        0x00, // pack_pos
        0x01, // num_pack_streams
        0x09, // K_SIZE
        0x01, // pack_sizes[0] = 1
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
        0x01, // num_coders
        0x00, // coder flags: id_size=0, simple, no attributes
        0x0C, // K_CODERS_UNPACK_SIZE
        0x05, // unpack_sizes[0] = 5
        K_END,
        0x08,  // K_SUB_STREAMS_INFO
        K_END, // (empty -> total_unpack_streams stays 1)
        K_END, // streams_info end
        K_FILES_INFO,
        0x02,  // num_files = 2 (both streamed, no kEmptyStream)
        K_END, // files_info property list end
        K_END, // header end
    ];
    assert!(
        open_err(&raw_7z_exact(nh)).is_err(),
        "more streamed files than sub-streams must be rejected, not panic"
    );
}

/// The reverse of `more_streamed_files_than_substreams_is_rejected`: a block declaring more
/// sub-streams than the archive has files must not make `BlockDecoder` index `files` out of
/// bounds. Here `num_files = 1` but the single block sets `num_unpack_sub_streams = 2`, so the
/// decode-time iteration over `files[0..2]` panics at `files[1]` pre-fix.
#[test]
fn more_substreams_than_files_is_rejected() {
    let nh: &[u8] = &[
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        K_PACK_INFO,
        0x00, // pack_pos
        0x01, // num_pack_streams
        K_SIZE,
        0x05, // pack_sizes[0] = 5
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
        0x01, // num_coders
        0x01, // coder flags: id_size=1, simple, no attributes
        0x00, // coder id = COPY
        K_CODERS_UNPACK_SIZE,
        0x05, // unpack_sizes[0] = 5 (block total)
        K_END,
        K_SUB_STREAMS_INFO,
        K_NUM_UNPACK_STREAM,
        0x02, // block0 num_unpack_sub_streams = 2 (but only 1 file exists)
        K_SIZE,
        0x02,  // sub-stream 0 size = 2 (last one derived as 5 - 2 = 3)
        K_END, // sub_streams_info end
        K_END, // streams_info end
        K_FILES_INFO,
        0x01,  // num_files = 1
        K_END, // files_info props end
        K_END, // header end
    ];
    // COPY block with 5 bytes of packed data, so sub-stream 0 (size 2) decodes successfully.
    let bytes = raw_7z_with_packed(&[0xAA; 5], nh);
    assert!(
        decode_err(&bytes).is_err(),
        "more sub-streams than files must be rejected, not panic"
    );
}

/// A solid block with two sub-streams for two files, where the second file is a directory
/// without a stream. One file with a stream faces two sub-streams.
#[test]
fn fewer_streamed_files_than_substreams_is_rejected() {
    let nh: &[u8] = &[
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        K_PACK_INFO,
        0x00, // pack_pos
        0x01, // num_pack_streams
        K_SIZE,
        0x05, // pack_sizes[0] = 5
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
        0x01, // num_coders
        0x01, // coder flags: id_size=1, simple, no attributes
        0x00, // coder id = COPY
        K_CODERS_UNPACK_SIZE,
        0x05, // unpack_sizes[0] = 5 (block total)
        K_END,
        K_SUB_STREAMS_INFO,
        K_NUM_UNPACK_STREAM,
        0x02, // block0 num_unpack_sub_streams = 2
        K_SIZE,
        0x05,  // sub-stream 0 size = 5 (sub-stream 1 derived as 5 - 5 = 0)
        K_END, // sub_streams_info end
        K_END, // streams_info end
        K_FILES_INFO,
        0x02, // num_files = 2
        K_EMPTY_STREAM,
        0x01,        // property size
        0b0100_0000, // file 1 has no stream
        K_END,       // files_info props end
        K_END,       // header end
    ];
    let bytes = raw_7z_with_packed(&[0xAA; 5], nh);
    assert!(
        open_err(&bytes).is_err(),
        "fewer streamed files than sub-streams must be rejected at open"
    );
}

/// A Delta filter with distance 256 encodes its distance as the property byte `0xFF`. Pre-fix
/// the decoder computed `0xFF_u8.wrapping_add(1) == 0`, decoding with a distance of 0 and
/// producing wrong output; the fix widens before the `+1` so the payload round-trips exactly.
/// The payload is longer than 256 bytes so the distance genuinely affects the transform.
#[test]
fn delta_distance_256_round_trips() {
    use sevenz_rust2::encoder_options::DeltaOptions;

    let original: Vec<u8> = (0..1024u32).map(|i| i.wrapping_mul(31) as u8).collect();

    let mut bytes = Vec::new();
    {
        let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
        writer.set_content_methods(vec![DeltaOptions::from_distance(256).into()]);
        writer
            .push_archive_entry(ArchiveEntry::new_file("data"), Some(original.as_slice()))
            .unwrap();
        writer.finish().unwrap();
    }

    let mut reader = ArchiveReader::new(Cursor::new(bytes.as_slice()), Password::empty()).unwrap();
    let decoded = reader.read_file("data").unwrap();
    assert_eq!(
        decoded, original,
        "Delta distance-256 payload must round-trip exactly (distance not wrapped to 0)"
    );
}

/// A block whose packed-stream span runs past `pack_sizes` must not slice
/// `pack_stream_offsets`/`pack_sizes` out of bounds in `build_decode_stack2`. The block has a
/// single 2-in/1-out coder (so `total_input > total_output` routes to the multi-stream path)
/// declaring 2 packed streams, while only 1 pack stream exists. The existing guard validates
/// only the block's *first* pack index, so pre-fix the `offsets[..2]` slice panics.
#[test]
fn block_pack_stream_span_beyond_pack_sizes_is_rejected() {
    let block: &[u8] = &[
        0x01, // num_coders = 1
        0x11, 0x00, 0x02, 0x01, // coder: id_size=1, complex; id=COPY; num_in=2, num_out=1
        // num_bind_pairs = total_out - 1 = 0 (none)
        0x00, 0x01, // packed_streams = [0, 1] (2 streams, but only 1 pack size exists)
    ];
    let mut nh = vec![
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        K_PACK_INFO,
        0x00, // pack_pos
        0x01, // num_pack_streams = 1
        K_SIZE,
        0x05, // pack_sizes[0] = 5
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
    ];
    nh.extend_from_slice(block);
    nh.push(K_CODERS_UNPACK_SIZE);
    nh.push(0x05); // unpack_sizes[0] = 5 (one output stream)
    nh.push(K_END); // unpack_info end
    nh.push(K_SUB_STREAMS_INFO);
    nh.push(K_END); // empty -> num_unpack_sub_streams defaults to 1
    nh.push(K_END); // streams_info end
    nh.push(K_FILES_INFO);
    nh.push(0x01); // num_files = 1
    nh.push(K_END); // files_info props end
    nh.push(K_END); // header end

    assert!(
        decode_err(&raw_7z_with_packed(&[0xAA; 5], &nh)).is_err(),
        "a pack-stream span beyond pack_sizes must be rejected, not panic"
    );
}

/// A files-info property carrying an unbounded skip size must not seek the header cursor
/// backwards and loop forever. `K_DUMMY` (or any unknown property id) followed by a size of
/// `2^64 - 10` casts to `-10` as `i64`, seeking the in-memory cursor back to the `K_DUMMY`
/// byte and re-reading the same bytes indefinitely pre-fix.
#[test]
fn files_info_property_with_unbounded_skip_is_rejected() {
    let mut nh = vec![K_HEADER, K_FILES_INFO];
    write_number(&mut nh, 1); // num_files = 1
    nh.push(K_DUMMY);
    write_number(&mut nh, u64::MAX - 9); // size as i64 == -10 -> seeks back to K_DUMMY
    // No K_END: pre-fix the reader never reaches it (infinite loop).
    assert!(
        open_err(&raw_7z_exact(&nh)).is_err(),
        "an unbounded files-info skip size must be rejected, not loop forever"
    );
}

/// A BCJ2 coder declaring a number of input streams other than four must be rejected rather
/// than handing a mismatched input list to the BCJ2 decoder (which indexes exactly four).
/// Here the lone BCJ2 coder declares 2 inputs, routing to the multi-stream decode path.
#[test]
fn bcj2_coder_with_wrong_input_count_is_rejected() {
    let block: &[u8] = &[
        0x01, // num_coders = 1
        0x14, 0x03, 0x03, 0x01, 0x1B, // coder: id_size=4, complex; id = BCJ2
        0x02, 0x01, // num_in = 2 (should be 4), num_out = 1
        // num_bind_pairs = 0
        0x00, 0x01, // packed_streams = [0, 1]
    ];
    let mut nh = vec![
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        K_PACK_INFO,
        0x00, // pack_pos
        0x02, // num_pack_streams = 2
        K_SIZE,
        0x01,
        0x01, // pack_sizes = [1, 1]
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
    ];
    nh.extend_from_slice(block);
    nh.push(K_CODERS_UNPACK_SIZE);
    nh.push(0x01); // unpack_sizes[0] = 1
    nh.push(K_END); // unpack_info end
    nh.push(K_SUB_STREAMS_INFO);
    nh.push(K_END); // empty
    nh.push(K_END); // streams_info end
    nh.push(K_FILES_INFO);
    nh.push(0x01); // num_files = 1
    nh.push(K_END); // files_info props end
    nh.push(K_END); // header end

    assert!(
        decode_err(&raw_7z_with_packed(&[0xAA, 0xBB], &nh)).is_err(),
        "a BCJ2 coder with the wrong input-stream count must be rejected, not panic"
    );
}

/// A block whose bind pairs form a cycle among single-in/single-out coders must be rejected.
/// `OrderedCoderIter` follows the bind pairs from the first packed stream.
///
/// Layout: three coders. A(1in/1out), B(1in/1out), C(3in/1out, only present so
/// `num_packed_streams > 1` and `packed_streams` is read raw) with bind pairs
/// (out=0,in=1) and (out=1,in=0) wiring A<->B into a cycle, and `packed_streams[0] = 0`
/// entering that cycle. A bind pair binds input stream 0 as well, and `read_block` rejects a
/// stream used twice.
#[test]
fn cyclic_coder_bind_pairs_are_rejected() {
    // read_block: num_coders, then per-coder [flags,id,...], bind pairs (in,out), packed streams.
    let block: &[u8] = &[
        0x03, // num_coders = 3
        0x01, 0x00, // coder A: id_size=1, simple, id=COPY
        0x01, 0x00, // coder B: id_size=1, simple, id=COPY
        0x11, 0x00, 0x03, 0x01, // coder C: id_size=1, complex; id=COPY; num_in=3, num_out=1
        0x01, 0x00, // bind pair 0: in_index=1, out_index=0
        0x00, 0x01, // bind pair 1: in_index=0, out_index=1
        0x00, 0x02, 0x03, // packed_streams = [0, 2, 3] (enter the cycle at stream 0)
    ];

    let mut streams_info = vec![
        K_PACK_INFO,
        0x00, // pack_pos = 0
        0x01, // num_pack_streams = 1
        K_SIZE,
        0x01, // pack_sizes[0] = 1
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks = 1
        0x00, // external = 0
    ];
    streams_info.extend_from_slice(block);
    streams_info.push(K_CODERS_UNPACK_SIZE);
    streams_info.extend_from_slice(&[0x01, 0x01, 0x01]); // unpack_sizes for 3 output streams
    streams_info.push(K_END); // end unpack_info
    streams_info.push(K_END); // end streams_info

    let mut nh = vec![0x17]; // K_ENCODED_HEADER
    nh.extend_from_slice(&streams_info);

    assert!(
        open_err(&raw_7z_exact(&nh)).is_err(),
        "a cyclic coder bind-pair graph must be rejected"
    );
}

/// Drives full extraction so decode-path issues are exercised.
fn decode_err(bytes: &[u8]) -> Result<(), String> {
    let mut reader = ArchiveReader::new(Cursor::new(bytes.to_vec()), Password::empty())
        .map_err(|e| e.to_string())?;
    reader
        .for_each_entries(&mut |_e: &ArchiveEntry, rd: &mut dyn std::io::Read| {
            std::io::copy(rd, &mut std::io::sink())?;
            Ok(true)
        })
        .map_err(|e| e.to_string())
}

#[test]
fn lzma_coder_with_short_properties_is_rejected() {
    let nh: &[u8] = &[
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        0x06, // K_PACK_INFO
        0x00, // pack_pos
        0x01, // num_pack_streams
        0x09, // K_SIZE
        0x01, // pack_sizes[0] = 1
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
        0x01, // num_coders
        0x23, // coder flags: id_size=3, simple, has_attributes
        0x03,
        0x01,
        0x01, // coder id = LZMA
        0x02, // properties_size = 2 (too short: get_lzma_dic_size needs >= 5)
        0x00,
        0x00, // the 2 property bytes
        0x0C, // K_CODERS_UNPACK_SIZE
        0x05, // unpack_sizes[0] = 5
        K_END,
        0x08,  // K_SUB_STREAMS_INFO
        K_END, // empty
        K_END, // streams_info end
        K_FILES_INFO,
        0x01,  // num_files = 1
        K_END, // files_info props end
        K_END, // header end
    ];
    // Must be a clean error (parse or decode), never a panic.
    let parsed = ArchiveReader::new(Cursor::new(raw_7z_exact(nh)), Password::empty());
    match parsed {
        Err(_) => {} // rejected during parse, which is fine
        Ok(_) => assert!(decode_err(&raw_7z_exact(nh)).is_err()),
    }
}

/// Like `raw_7z_exact` but places `packed` bytes right after the signature header and puts
/// the next header after them (so coders have real packed data to read during decode).
fn raw_7z_with_packed(packed: &[u8], next_header: &[u8]) -> Vec<u8> {
    let mut start = [0u8; 20];
    start[0..8].copy_from_slice(&(packed.len() as u64).to_le_bytes()); // next_header_offset
    start[8..16].copy_from_slice(&(next_header.len() as u64).to_le_bytes());
    start[16..20].copy_from_slice(&crc32(next_header).to_le_bytes());
    let start_crc = crc32(&start);

    let mut out = Vec::new();
    out.extend_from_slice(&SEVEN_Z_SIGNATURE);
    out.extend_from_slice(&[0x00, 0x04]);
    out.extend_from_slice(&start_crc.to_le_bytes());
    out.extend_from_slice(&start);
    out.extend_from_slice(packed);
    out.extend_from_slice(next_header);
    out
}

/// A reader that yields at most one byte per `read` call, to emulate the short, non-16-aligned
/// reads an upstream coder can deliver to a layered AES decoder.
#[cfg(feature = "aes256")]
struct DripReader<R>(R);

#[cfg(feature = "aes256")]
impl<R: std::io::Read> std::io::Read for DripReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.0.read(&mut buf[..1])
    }
}

#[cfg(feature = "aes256")]
impl<R: std::io::Seek> std::io::Seek for DripReader<R> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.seek(pos)
    }
}

/// The AES CBC stream must tolerate short reads without panicking. When AES receives data one
/// byte at a time, a partial 16-byte block sits in `Cipher::buf` and the next call arrives with
/// `data.len() < 16 - buf.len()`; pre-fix, `Cipher::update` sliced `data[..end]` out of bounds.
/// Decoding must instead buffer the bytes and still recover the original content.
#[cfg(feature = "aes256")]
#[test]
fn aes_decode_survives_one_byte_reads() {
    use sevenz_rust2::encoder_options::AesEncoderOptions;

    let original: Vec<u8> = (0..200u32).map(|i| i as u8).collect();

    let mut bytes = Vec::new();
    {
        let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
        writer.set_encrypt_header(false); // keep the header plaintext; only the content is AES
        writer.set_content_methods(vec![AesEncoderOptions::new(Password::from("pw")).into()]);
        writer
            .push_archive_entry(ArchiveEntry::new_file("data"), Some(original.as_slice()))
            .unwrap();
        writer.finish().unwrap();
    }

    // Read the content stream one byte per `read`, forcing AES to see partial blocks.
    let src = DripReader(Cursor::new(bytes.clone()));
    let mut reader = ArchiveReader::new(src, Password::from("pw")).unwrap();
    let decoded = reader.read_file("data").unwrap();
    assert_eq!(
        decoded, original,
        "AES content must decode correctly even with one-byte reads (no slice panic)"
    );
}

/// An AES coder whose `num_cycles_power` byte is `0x3F` (the "raw key" mode) used to make
/// `get_aes_key` run `aes_key.copy_from_slice(&salt)` with mismatched lengths. A guaranteed
/// panic for any password-protected archive. Decoding must not panic.
#[cfg(feature = "aes256")]
#[test]
fn aes_raw_key_mode_does_not_panic() {
    let nh: &[u8] = &[
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        0x06, // K_PACK_INFO
        0x00, // pack_pos
        0x01, // num_pack_streams
        0x09, // K_SIZE
        0x10, // pack_sizes[0] = 16
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
        0x01, // num_coders
        0x24, // coder flags: id_size=4, simple, has_attributes
        0x06,
        0xF1,
        0x07,
        0x01, // coder id = AES256-SHA256
        0x02, // properties_size = 2
        0x3F,
        0x00, // num_cycles_power = 0x3F, salt/iv sizes = 0
        0x0C, // K_CODERS_UNPACK_SIZE
        0x05, // unpack_sizes[0] = 5
        K_END,
        0x08,  // K_SUB_STREAMS_INFO
        K_END, // empty
        K_END, // streams_info end
        K_FILES_INFO,
        0x01,  // num_files = 1
        K_END, // files_info props end
        K_END, // header end
    ];
    let bytes = raw_7z_with_packed(&[0u8; 16], nh);

    // The assertion is simply that neither parsing nor decoding panics. A returned error
    // is a perfectly acceptable outcome; a panic (pre-fix) fails the test.
    if let Ok(mut reader) = ArchiveReader::new(Cursor::new(bytes), Password::from("x")) {
        let _ = reader.for_each_entries(&mut |_e: &ArchiveEntry, rd: &mut dyn std::io::Read| {
            let _ = std::io::copy(rd, &mut std::io::sink());
            Ok(true)
        });
    }
}

/// An archive whose header has streams info but no files info must be rejected.
#[test]
fn streams_without_files_info_are_rejected() {
    let bytes = std::fs::read("tests/resources/streams_without_files_info.bin").unwrap();

    assert!(
        open_err(&bytes).is_err(),
        "streams without files info must be rejected when opening"
    );
    assert!(
        decode_err(&bytes).is_err(),
        "streams without files info must be rejected when decoding"
    );
}

/// The same defect as `streams_without_files_info_are_rejected`, inside an LZMA encoded header.
/// The decoded header declares four blocks but no files info.
#[test]
fn encoded_streams_without_files_info_are_rejected() {
    let bytes = std::fs::read("tests/resources/encoded_streams_without_files_info.bin").unwrap();

    assert!(
        open_err(&bytes).is_err(),
        "streams without files info must be rejected when opening"
    );
    assert!(
        decode_err(&bytes).is_err(),
        "streams without files info must be rejected when decoding"
    );
}

/// A coder with zero input streams gives a block with zero packed streams. Its first pack
/// stream index equals `pack_sizes.len()`, and decoding the block must not index past the
/// pack streams.
#[test]
fn block_without_packed_streams_is_rejected() {
    let lone: &[u8] = &[
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
        0x01, // num_coders
        0x11, // coder flags: id_size=1, complex, no attributes
        0x00, // coder id = COPY
        0x00, // num_in_streams = 0
        0x01, // num_out_streams = 1
        K_CODERS_UNPACK_SIZE,
        0x00,  // unpack_sizes[0] = 0
        K_END, // unpack_info end
        K_END, // streams_info end
        K_FILES_INFO,
        0x00,  // num_files = 0
        K_END, // files_info props end
        K_END, // header end
    ];
    assert!(
        decode_err(&raw_7z_exact(lone)).is_err(),
        "a lone block without packed streams must be rejected"
    );

    let after_copy_block: &[u8] = &[
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        K_PACK_INFO,
        0x00, // pack_pos
        0x01, // num_pack_streams
        K_SIZE,
        0x05, // pack_sizes[0] = 5
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x02, // num_blocks
        0x00, // external
        0x01, // block 0: num_coders
        0x01, // coder flags: id_size=1, simple, no attributes
        0x00, // coder id = COPY
        0x01, // block 1: num_coders
        0x11, // coder flags: id_size=1, complex, no attributes
        0x00, // coder id = COPY
        0x00, // num_in_streams = 0
        0x01, // num_out_streams = 1
        K_CODERS_UNPACK_SIZE,
        0x05, // unpack_sizes[0] = 5
        0x00, // unpack_sizes[1] = 0
        K_END,
        K_SUB_STREAMS_INFO,
        K_NUM_UNPACK_STREAM,
        0x01,  // block 0: one sub-stream
        0x00,  // block 1: no sub-streams
        K_END, // sub_streams_info end
        K_END, // streams_info end
        K_FILES_INFO,
        0x01,  // num_files = 1
        K_END, // files_info props end
        K_END, // header end
    ];
    assert!(
        decode_err(&raw_7z_with_packed(&[0xAA; 5], after_copy_block)).is_err(),
        "a block without packed streams after a copy block must be rejected"
    );
}

/// Every coder has exactly one output stream. Here coder 1 declares none, so the block has two
/// coders and one unpack size. `Block::get_unpack_size_for_coder` indexes the unpack sizes by
/// the coder position. Opening the archive must fail.
#[test]
fn coder_without_output_stream_is_rejected() {
    let nh: &[u8] = &[
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        K_PACK_INFO,
        0x00, // pack_pos
        0x02, // num_pack_streams
        K_SIZE,
        0x01, // pack_sizes[0] = 1
        0x01, // pack_sizes[1] = 1
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
        0x02, // num_coders
        0x01, // coder 0 flags: id_size=1, simple, no attributes
        0x00, // coder 0 id = COPY
        0x11, // coder 1 flags: id_size=1, complex, no attributes
        0x00, // coder 1 id = COPY
        0x01, // num_in_streams = 1
        0x00, // num_out_streams = 0
        0x00, // packed_streams[0] = 0
        0x01, // packed_streams[1] = 1
        K_CODERS_UNPACK_SIZE,
        0x01,  // unpack_sizes[0] = 1
        K_END, // unpack_info end
        K_SUB_STREAMS_INFO,
        K_END, // sub_streams_info end
        K_END, // streams_info end
        K_FILES_INFO,
        0x01,  // num_files = 1
        K_END, // files_info props end
        K_END, // header end
    ];
    let bytes = raw_7z_with_packed(&[0xAA, 0xBB], nh);
    assert!(
        open_err(&bytes).is_err(),
        "a coder without an output stream must be rejected"
    );
}

/// A header with one block of `num_coders` COPY coders in a chain over five packed bytes, and
/// one file.
fn copy_chain_header(num_coders: u64) -> Vec<u8> {
    let mut nh = vec![
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        K_PACK_INFO,
        0x00, // pack_pos
        0x01, // num_pack_streams
        K_SIZE,
        0x05, // pack_sizes[0] = 5
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
    ];
    write_number(&mut nh, num_coders);
    for _ in 0..num_coders {
        nh.extend_from_slice(&[0x01, 0x00]); // simple COPY coder
    }
    // Coder `i` reads the output of coder `i + 1`. The packed stream feeds the last coder.
    for i in 0..num_coders - 1 {
        write_number(&mut nh, i); // in_index
        write_number(&mut nh, i + 1); // out_index
    }
    nh.push(K_CODERS_UNPACK_SIZE);
    nh.resize(nh.len() + num_coders as usize, 0x05); // unpack size of every coder
    nh.extend_from_slice(&[
        K_END, // unpack_info end
        K_SUB_STREAMS_INFO,
        K_END, // sub_streams_info end
        K_END, // streams_info end
        K_FILES_INFO,
        0x01,  // num_files = 1
        K_END, // files_info props end
        K_END, // header end
    ]);
    nh
}

/// A header with one block of two COPY coders over five packed bytes, and one file named `a`.
/// The outer coder declares `outer_size` bytes, and the inner coder declares `inner_size` bytes.
fn copy_pair_header(outer_size: u64, inner_size: u64) -> Vec<u8> {
    let mut nh = copy_chain_header(2);
    nh.truncate(nh.len() - 2); // files_info props end, header end
    nh.extend_from_slice(&[
        K_NAME, 0x05, 0x00, // property size, external
        b'a', 0x00, 0x00, 0x00,  // "a", terminator
        K_END, // files_info props end
        K_END, // header end
    ]);
    let sizes = [K_CODERS_UNPACK_SIZE, 0x05, 0x05];
    let at = nh
        .windows(sizes.len())
        .position(|window| window == sizes)
        .unwrap();
    let mut encoded = vec![K_CODERS_UNPACK_SIZE];
    write_number(&mut encoded, outer_size);
    write_number(&mut encoded, inner_size);
    nh.splice(at..at + sizes.len(), encoded);
    nh
}

/// The inner coder of a chain declares one byte, and its packed stream holds five. The outer
/// coder must receive one byte, and the block must fail its declared size of five bytes.
#[test]
fn inner_coder_output_is_bounded_by_its_declared_size() {
    let bytes = raw_7z_with_packed(&[0xAA; 5], &copy_pair_header(5, 5));
    assert!(decode_err(&bytes).is_ok(), "consistent sizes must decode");

    let bytes = raw_7z_with_packed(&[0xAA; 5], &copy_pair_header(5, 1));
    assert!(
        decode_err(&bytes).is_err(),
        "an inner coder must not produce more than its declared size"
    );
}

/// The inner coder of a chain declares five bytes, and its packed stream holds ten. The block
/// must fail with the surplus, as a block of one coder does.
#[test]
fn inner_coder_with_surplus_output_is_rejected() {
    let mut nh = copy_pair_header(5, 5);
    let pack_size = [K_SIZE, 0x05];
    let at = nh
        .windows(2)
        .position(|window| window == pack_size)
        .unwrap();
    nh[at + 1] = 0x0A;
    let bytes = raw_7z_with_packed(&[0xAA; 10], &nh);

    assert!(
        decode_err(&bytes).is_err(),
        "an inner coder with more output than it declares must be an error"
    );
}

/// The inner coder of a chain declares 1 TiB for a file of five bytes. Decoding the block
/// decodes that 1 TiB, and opening the archive must reject it.
#[test]
fn block_with_an_oversized_inner_coder_is_rejected() {
    let bytes = raw_7z_with_packed(&[0xAA; 5], &copy_pair_header(5, 1 << 40));

    let result = open_err(&bytes);

    assert!(
        result.is_err(),
        "an inner coder must not declare far more than the block output"
    );
}

/// A header like `copy_chain_header` with LZMA2 coders of a 512 KiB dictionary that each
/// declare 512 KiB of output.
fn lzma2_chain_header(num_coders: u64) -> Vec<u8> {
    let copy = copy_chain_header(num_coders);
    let coders_end = copy
        .iter()
        .position(|&b| b == K_CODERS_UNPACK_SIZE)
        .unwrap();
    let mut nh = copy[..coders_end].to_vec();
    let mut start = nh.len() - 2 * num_coders as usize - 2 * (num_coders as usize - 1);
    for _ in 0..num_coders {
        // id_size 1 with properties, LZMA2, one property byte, a dictionary of 512 KiB
        nh.splice(start..start + 2, [0x21, 0x21, 0x01, 14]);
        start += 4;
    }
    nh.push(K_CODERS_UNPACK_SIZE);
    for _ in 0..num_coders {
        write_number(&mut nh, 512 << 10);
    }
    nh.extend_from_slice(&copy[coders_end + 1 + num_coders as usize..]);
    nh
}

/// Each LZMA2 decoder of 616 KiB fits a memory limit of 1 MiB. The decoders of a block use at
/// most four times the limit together, which six decoders fit and seven exceed.
#[test]
fn decoders_of_a_block_are_bounded_together() {
    for (num_coders, fits) in [(6, true), (7, false)] {
        let bytes = raw_7z_with_packed(&[0xAA; 5], &lzma2_chain_header(num_coders));
        let mut reader =
            ArchiveReader::new_with_memory_limit(Cursor::new(bytes), Password::empty(), 1024)
                .unwrap();

        let result = reader.for_each_entries(|_, data| {
            std::io::copy(data, &mut std::io::sink())?;
            Ok(true)
        });

        assert_eq!(
            !matches!(result, Err(Error::MaxMemLimited { max_kb: 4096, .. })),
            fits,
            "{num_coders} coders: {result:?}"
        );
    }
}

/// 7-Zip compresses an executable with BCJ2, a PPMd model of 64 MiB and two LZMA coders. Each
/// decoder fits a memory limit of 64 MiB.
#[cfg(feature = "ppmd")]
#[test]
fn bcj2_ppmd_archive_extracts_under_the_size_of_its_model() {
    let bytes = std::fs::read("tests/resources/ppmd_bcj2_mem64m.7z").unwrap();
    let mut reader =
        ArchiveReader::new_with_memory_limit(Cursor::new(bytes), Password::empty(), 64 * 1024)
            .unwrap();
    let mut size = 0;
    reader
        .for_each_entries(|_, data| {
            size += std::io::copy(data, &mut std::io::sink())?;
            Ok(true)
        })
        .unwrap();
    assert_eq!(size, 16088);
}

/// The zstd encoder uses a window of 128 MiB at level 22. The window is the dictionary of the
/// decoder and must fit the memory limit.
#[cfg(feature = "zstd")]
#[test]
fn zstd_window_over_the_memory_limit_is_a_memory_error() {
    let mut bytes = Vec::new();
    let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
    writer.set_content_methods(vec![
        sevenz_rust2::encoder_options::ZstandardOptions::from_level(22).into(),
    ]);
    writer
        .push_archive_entry(ArchiveEntry::new_file("a"), Some(&[7u8; 4096][..]))
        .unwrap();
    writer.finish().unwrap();

    for (limit_kb, fits) in [(128 * 1024, true), (64 * 1024, false)] {
        let mut reader =
            ArchiveReader::new_with_memory_limit(Cursor::new(&bytes), Password::empty(), limit_kb)
                .unwrap();
        let result = reader.for_each_entries(|_, data| {
            std::io::copy(data, &mut std::io::sink())?;
            Ok(true)
        });
        if fits {
            assert!(result.is_ok(), "{limit_kb} KiB: {result:?}");
        } else {
            assert!(
                matches!(result, Err(Error::MaxMemLimited { .. })),
                "{limit_kb} KiB: {result:?}"
            );
        }
    }
}

/// A header with one block and one file. A BCJ2 coder decodes the block. Its first input reads
/// the last coder of `chain`, and each coder of `chain` reads the next one. The last coder of
/// `chain` reads the first packed stream. Each coder of `chain` declares `chain_size` bytes of
/// output and BCJ2 declares `size` bytes. A coder of `chain` is a simple coder record.
fn bcj2_graph_header(chain: &[&[u8]], chain_size: u64, pack_sizes: [u64; 4], size: u64) -> Vec<u8> {
    let mut nh = vec![
        K_HEADER,
        K_MAIN_STREAMS_INFO,
        K_PACK_INFO,
        0x00,
        0x04,
        K_SIZE,
    ];
    for pack_size in pack_sizes {
        write_number(&mut nh, pack_size);
    }
    nh.extend_from_slice(&[K_END, K_UNPACK_INFO, K_FOLDER, 0x01, 0x00]);
    write_number(&mut nh, 1 + chain.len() as u64); // num_coders
    nh.extend_from_slice(&[0x14, 0x03, 0x03, 0x01, 0x1B, 0x04, 0x01]); // BCJ2, 4 in, 1 out
    for coder in chain {
        nh.extend_from_slice(coder);
    }
    // Bind pairs: BCJ2 input 0 reads coder 1, and the input of coder j reads coder j + 1.
    let num_coders = chain.len() as u64;
    nh.extend_from_slice(&[0x00, 0x01]);
    for j in 1..num_coders {
        write_number(&mut nh, 4 + j - 1);
        write_number(&mut nh, j + 1);
    }
    // Packed streams: the input of the last coder, then the BCJ2 inputs 1 to 3.
    write_number(&mut nh, 4 + num_coders - 1);
    nh.extend_from_slice(&[0x01, 0x02, 0x03]);
    nh.push(K_CODERS_UNPACK_SIZE);
    write_number(&mut nh, size);
    for _ in 0..num_coders {
        write_number(&mut nh, chain_size);
    }
    nh.extend_from_slice(&[
        K_END,
        K_SUB_STREAMS_INFO,
        K_END,
        K_END,
        K_FILES_INFO,
        0x01,
        K_END,
        K_END,
    ]);
    nh
}

/// Opens `bytes` under a memory limit of `limit_kb` and reads every entry.
fn decode_with_memory_limit(bytes: Vec<u8>, limit_kb: usize) -> Result<(), Error> {
    let mut reader =
        ArchiveReader::new_with_memory_limit(Cursor::new(bytes), Password::empty(), limit_kb)?;
    reader.for_each_entries(|_, data| {
        std::io::copy(data, &mut std::io::sink())?;
        Ok(true)
    })
}

/// The fixed buffers of a block hold 96 MiB. A BCJ2 decoder needs 1 MiB, and 27 BZIP2
/// decoders need 97,578 KiB. Together they exceed the fixed buffers of the block.
#[cfg(feature = "bzip2")]
#[test]
fn bcj2_buffers_count_against_the_block() {
    let bzip2: &[u8] = &[0x03, 0x04, 0x02, 0x02];
    let nh = bcj2_graph_header(&[bzip2; 27], 1, [1, 1, 1, 5], 1);
    let bytes = raw_7z_with_packed(&[0x00; 8], &nh);

    let result = decode_with_memory_limit(bytes, 1024);

    assert!(
        matches!(result, Err(Error::MaxMemLimited { max_kb: 98304, .. })),
        "{result:?}"
    );
}

/// A COPY coder feeds the main input of BCJ2 and declares 4 bytes. Its packed stream holds 8
/// bytes, and BCJ2 reads 8 bytes from it. The output of the COPY coder exceeds its declared
/// size.
#[test]
fn inner_coder_of_a_coder_graph_with_surplus_output_is_rejected() {
    let copy: &[u8] = &[0x01, 0x00];
    let nh = bcj2_graph_header(&[copy], 4, [8, 0, 0, 5], 8);
    let mut packed = vec![0x41; 8];
    packed.extend_from_slice(&[0x00; 5]);
    let bytes = raw_7z_with_packed(&packed, &nh);

    let result = decode_with_memory_limit(bytes, usize::MAX / 1024);

    assert!(
        matches!(&result, Err(Error::Io(e, _)) if e.kind() == std::io::ErrorKind::InvalidData),
        "{result:?}"
    );
}

/// An encrypted zstd frame has a window of 128 MiB. The callback reads nothing, and the reader
/// drains the entry. A window over the limit is a memory error, also behind a password.
#[cfg(all(feature = "zstd", feature = "aes256"))]
#[test]
fn encrypted_zstd_window_over_the_memory_limit_is_a_memory_error() {
    use sevenz_rust2::encoder_options::{AesEncoderOptions, ZstandardOptions};

    let mut bytes = Vec::new();
    let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
    writer.set_content_methods(vec![
        AesEncoderOptions::new(Password::new("test")).into(),
        ZstandardOptions::from_level(22).into(),
    ]);
    writer
        .push_archive_entry(ArchiveEntry::new_file("a"), Some(&[7u8; 4096][..]))
        .unwrap();
    writer.finish().unwrap();

    let mut reader =
        ArchiveReader::new_with_memory_limit(Cursor::new(&bytes), Password::new("test"), 65536)
            .unwrap();
    let result = reader.for_each_entries(|_, _| Ok(true));

    assert!(
        matches!(result, Err(Error::MaxMemLimited { .. })),
        "{result:?}"
    );
}

/// The decoder nests one reader for each coder of a block, and a long chain of coders exhausts
/// the stack. 7-Zip accepts at most 64 coders in a block.
#[test]
fn block_with_too_many_coders_is_rejected() {
    let bytes = raw_7z_with_packed(&[0xAA; 5], &copy_chain_header(64));
    assert!(decode_err(&bytes).is_ok(), "64 coders must decode");

    let bytes = raw_7z_with_packed(&[0xAA; 5], &copy_chain_header(65));
    assert!(
        open_err(&bytes).is_err(),
        "a block with 65 coders must be rejected"
    );
}

/// A header from `coder_graph_header` and its number of packed streams. Coder `k` declares
/// `streams_per_coder[k]` input streams. The first input of coder `k` reads the output of coder
/// `k + 1`. Every other input reads a packed stream.
fn input_streams_header(streams_per_coder: &[u64]) -> (Vec<u8>, usize) {
    let total: u64 = streams_per_coder.iter().sum();
    let mut bind_pairs = Vec::new();
    let mut first = 0;
    for (k, &streams) in streams_per_coder[..streams_per_coder.len() - 1]
        .iter()
        .enumerate()
    {
        bind_pairs.push((first, k as u64 + 1));
        first += streams;
    }
    let packed: Vec<u64> = (0..total)
        .filter(|i| !bind_pairs.iter().any(|&(in_index, _)| in_index == *i))
        .collect();
    let nh = coder_graph_header(streams_per_coder, &bind_pairs, &packed);
    (nh, packed.len())
}

/// 7-Zip accepts at most 64 input streams in a block. One coder declares 65, or two coders
/// declare 33 each.
#[test]
fn block_with_too_many_input_streams_is_rejected() {
    for streams_per_coder in [&[65][..], &[33, 33]] {
        let (nh, num_packed) = input_streams_header(streams_per_coder);
        let bytes = raw_7z_with_packed(&vec![0xAA; num_packed], &nh);
        assert!(
            open_err(&bytes).is_err(),
            "a block with input streams {streams_per_coder:?} must be rejected"
        );
    }
}

/// The LZMA2 encoded header decodes to 30,000,000 bytes and declares 29,999,984 files. Their
/// entries need more than `isize::MAX` bytes on 32-bit targets. Opening the archive must fail
/// with an error.
#[cfg(target_pointer_width = "32")]
#[test]
fn encoded_header_with_too_many_files_for_the_address_space_is_rejected() {
    let bytes = std::fs::read("tests/resources/encoded_header_with_many_files.bin").unwrap();

    assert!(
        open_err(&bytes).is_err(),
        "files beyond the address space must be rejected"
    );
}

/// A header with one block of COPY coders and one file. Coder `k` declares
/// `streams_per_coder[k]` input streams. Each bind pair is `(in_index, out_index)`, and every
/// packed stream index gets a one-byte pack stream.
fn coder_graph_header(
    streams_per_coder: &[u64],
    bind_pairs: &[(u64, u64)],
    packed_streams: &[u64],
) -> Vec<u8> {
    let mut nh = vec![K_HEADER, K_MAIN_STREAMS_INFO, K_PACK_INFO, 0x00]; // pack_pos
    write_number(&mut nh, packed_streams.len() as u64); // num_pack_streams
    nh.push(K_SIZE);
    nh.resize(nh.len() + packed_streams.len(), 0x01); // pack_sizes = 1 each
    nh.extend_from_slice(&[
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
    ]);
    write_number(&mut nh, streams_per_coder.len() as u64); // num_coders
    for &streams in streams_per_coder {
        nh.extend_from_slice(&[0x11, 0x00]); // complex COPY coder
        write_number(&mut nh, streams); // num_in_streams
        nh.push(0x01); // num_out_streams = 1
    }
    for &(in_index, out_index) in bind_pairs {
        write_number(&mut nh, in_index);
        write_number(&mut nh, out_index);
    }
    if packed_streams.len() > 1 {
        for &in_index in packed_streams {
            write_number(&mut nh, in_index);
        }
    }
    nh.push(K_CODERS_UNPACK_SIZE);
    nh.resize(nh.len() + streams_per_coder.len(), 0x01); // unpack size of every coder
    nh.extend_from_slice(&[
        K_END, // unpack_info end
        K_SUB_STREAMS_INFO,
        K_END, // sub_streams_info end
        K_END, // streams_info end
        K_FILES_INFO,
        0x01,  // num_files = 1
        K_END, // files_info props end
        K_END, // header end
    ]);
    nh
}

/// A name, the input streams of each coder, the bind pairs and the packed streams of a block.
type CoderGraph<'a> = (&'a str, &'a [u64], &'a [(u64, u64)], &'a [u64]);

/// Each input stream of a block is bound or packed once, and each coder output is bound once.
/// A stream used twice makes the decoder build the coders behind it once for every use. A
/// chain of BCJ2 coders with three inputs bound to the same output builds 3^n readers.
#[test]
fn block_with_a_stream_used_twice_is_rejected() {
    let valid = coder_graph_header(&[2, 1], &[(0, 1)], &[1, 2]);
    assert!(
        open_err(&raw_7z_with_packed(&[0xAA; 2], &valid)).is_ok(),
        "a block with each stream used once must open"
    );

    let cases: [CoderGraph; 5] = [
        (
            "an output bound twice",
            &[2, 1, 1],
            &[(0, 1), (1, 1)],
            &[2, 3],
        ),
        (
            "an input bound twice",
            &[2, 1, 1],
            &[(0, 1), (0, 2)],
            &[1, 2],
        ),
        ("an input packed twice", &[2, 1], &[(0, 1)], &[1, 1]),
        ("an input bound and packed", &[2, 1], &[(0, 1)], &[0, 1]),
        ("a packed input out of range", &[2, 1], &[(0, 1)], &[1, 5]),
    ];
    for (name, streams_per_coder, bind_pairs, packed_streams) in cases {
        let nh = coder_graph_header(streams_per_coder, bind_pairs, packed_streams);
        let bytes = raw_7z_with_packed(&vec![0xAA; packed_streams.len()], &nh);
        assert!(open_err(&bytes).is_err(), "{name} must be rejected");
    }
}

/// A source of `len` bytes that holds `head` at its start and zeros after it.
#[cfg(target_pointer_width = "32")]
struct SparseSource {
    head: Vec<u8>,
    len: u64,
    pos: u64,
}

#[cfg(target_pointer_width = "32")]
impl std::io::Read for SparseSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.len.saturating_sub(self.pos).min(buf.len() as u64) as usize;
        let out = &mut buf[..n];
        out.fill(0);
        if let Some(head) = self.head.get(self.pos as usize..) {
            let m = head.len().min(n);
            out[..m].copy_from_slice(&head[..m]);
        }
        self.pos += n as u64;
        Ok(n)
    }
}

#[cfg(target_pointer_width = "32")]
impl std::io::Seek for SparseSource {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.pos = match pos {
            std::io::SeekFrom::Start(n) => n,
            std::io::SeekFrom::End(n) => self.len.checked_add_signed(n).unwrap(),
            std::io::SeekFrom::Current(n) => self.pos.checked_add_signed(n).unwrap(),
        };
        Ok(self.pos)
    }
}

/// The start header declares a next header of 0x9000_0000 bytes in a 3 GiB source. The size
/// fits the source and exceeds `isize::MAX` on 32-bit targets. Opening the archive must fail
/// with an error.
#[cfg(target_pointer_width = "32")]
#[test]
fn next_header_beyond_the_address_space_is_rejected() {
    let source = SparseSource {
        head: raw_7z(&[], 0x9000_0000),
        len: 3 << 30,
        pos: 0,
    };
    assert!(
        ArchiveReader::new(source, Password::empty()).is_err(),
        "a next header beyond the address space must be rejected"
    );
}

/// The start header declares a next header of 0x4800_0000 bytes in a 3 GiB source. It holds an
/// encoded header with one COPY block of 0x5000_0000 bytes, more than the next header holds.
/// Doubling a buffer of the next header size exceeds `isize::MAX` on 32-bit targets. Opening
/// the archive must fail with an error.
#[cfg(target_pointer_width = "32")]
#[test]
fn encoded_header_beyond_the_address_space_is_rejected() {
    const NEXT_HEADER_SIZE: u64 = 0x4800_0000;
    const UNPACK_SIZE: u64 = 0x5000_0000;

    let mut next_header = vec![
        0x17, // K_ENCODED_HEADER
        K_PACK_INFO,
        0x00, // pack_pos
        0x01, // num_pack_streams
        K_SIZE,
    ];
    write_number(&mut next_header, UNPACK_SIZE); // pack_sizes[0]
    next_header.extend_from_slice(&[
        K_END,
        K_UNPACK_INFO,
        K_FOLDER,
        0x01, // num_blocks
        0x00, // external
        0x01, // num_coders
        0x01, // coder flags: id_size=1, simple, no attributes
        0x00, // coder id = COPY
        K_CODERS_UNPACK_SIZE,
    ]);
    write_number(&mut next_header, UNPACK_SIZE); // unpack_sizes[0]
    next_header.extend_from_slice(&[K_END, K_END]); // unpack_info end, streams_info end

    // The next header continues with zeros up to its declared size.
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&next_header);
    let zeros = vec![0u8; 1 << 20];
    let mut left = NEXT_HEADER_SIZE - next_header.len() as u64;
    while left > 0 {
        let n = left.min(zeros.len() as u64) as usize;
        hasher.update(&zeros[..n]);
        left -= n as u64;
    }

    let mut start = [0u8; 20];
    start[8..16].copy_from_slice(&NEXT_HEADER_SIZE.to_le_bytes());
    start[16..20].copy_from_slice(&hasher.finalize().to_le_bytes());
    let mut head = SEVEN_Z_SIGNATURE.to_vec();
    head.extend_from_slice(&[0x00, 0x04]);
    head.extend_from_slice(&crc32(&start).to_le_bytes());
    head.extend_from_slice(&start);
    head.extend_from_slice(&next_header);

    let source = SparseSource {
        head,
        len: 3 << 30,
        pos: 0,
    };
    assert!(
        ArchiveReader::new(source, Password::empty()).is_err(),
        "an encoded header beyond the address space must be rejected"
    );
}

/// Counts the bytes an archive reader pulls from its source.
struct CountingSource {
    inner: Cursor<Vec<u8>>,
    read: std::rc::Rc<std::cell::Cell<u64>>,
}

impl std::io::Read for CountingSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let size = self.inner.read(buf)?;
        self.read.set(self.read.get() + size as u64);
        Ok(size)
    }
}

impl std::io::Seek for CountingSource {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Opens `bytes` and returns the number of bytes the reader pulled from the source.
fn bytes_read_on_open(bytes: Vec<u8>) -> u64 {
    let read = std::rc::Rc::new(std::cell::Cell::new(0));
    let source = CountingSource {
        inner: Cursor::new(bytes),
        read: read.clone(),
    };
    let _ = ArchiveReader::new(source, Password::empty());
    read.get()
}

/// A signature header with a zeroed start header, followed by `tail`. The reader must search
/// the tail for the end header.
fn raw_7z_without_start_header(tail: &[u8]) -> Vec<u8> {
    let mut out = SEVEN_Z_SIGNATURE.to_vec();
    out.extend_from_slice(&[0x00, 0x04]);
    out.extend_from_slice(&[0u8; 24]);
    out.extend_from_slice(tail);
    out
}

/// The tail repeats `K_HEADER, K_END`. Each pair parses to an empty archive. The search for
/// the end header must parse one candidate and read the tail a bounded number of times.
#[test]
fn end_header_search_parses_one_candidate() {
    let tail = [K_HEADER, K_END].repeat(8 * 1024);
    let bytes = raw_7z_without_start_header(&tail);
    let len = bytes.len() as u64;
    let read = bytes_read_on_open(bytes);
    assert!(
        read <= 4 * len,
        "opening a {len} byte archive read {read} bytes from the source"
    );
}

/// Writes an archive with `count` files and zeroes its start header, as a writer leaves it
/// when it stops before it finishes the archive.
fn archive_without_start_header(count: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
        for i in 0..count {
            let entry = ArchiveEntry::new_file(&format!("dir/file_{i}.txt"));
            let content = format!("content of file {i}");
            writer
                .push_archive_entry(entry, Some(content.as_bytes()))
                .unwrap();
        }
        writer.finish().unwrap();
    }
    bytes[8..32].fill(0);
    bytes
}

fn assert_recovers(count: usize) {
    let bytes = archive_without_start_header(count);
    let mut reader = ArchiveReader::new(Cursor::new(bytes), Password::empty())
        .unwrap_or_else(|e| panic!("archive with {count} files was not recovered: {e}"));
    assert_eq!(reader.archive().files.len(), count);
    for i in 0..count {
        let data = reader.read_file(&format!("dir/file_{i}.txt")).unwrap();
        assert_eq!(data, format!("content of file {i}").as_bytes());
    }
}

/// An archive with a plain end header opens when its start header is zero.
#[test]
fn archive_with_plain_end_header_is_recovered() {
    assert_recovers(1);
}

/// An archive with an encoded end header opens when its start header is zero.
#[test]
fn archive_with_encoded_end_header_is_recovered() {
    assert_recovers(200);
}

const K_EMPTY_FILE: u8 = 0x0F;

/// Times the parse of a files info with `num_files` files, an empty stream property without
/// set bits and `repeats` empty file properties of zero bits.
fn time_repeated_empty_file_properties(num_files: u64, repeats: usize) -> std::time::Duration {
    let mut nh = vec![K_HEADER, K_FILES_INFO];
    write_number(&mut nh, num_files);
    nh.push(K_EMPTY_STREAM);
    let bit_bytes = num_files.div_ceil(8);
    write_number(&mut nh, bit_bytes);
    nh.extend(std::iter::repeat_n(0u8, bit_bytes as usize));
    for _ in 0..repeats {
        nh.extend_from_slice(&[K_EMPTY_FILE, 0x00]);
    }
    nh.extend_from_slice(&[K_END, K_END]);
    let bytes = raw_7z_exact(&nh);

    (0..3)
        .map(|_| {
            let start = std::time::Instant::now();
            let _ = ArchiveReader::new(Cursor::new(bytes.as_slice()), Password::empty());
            start.elapsed()
        })
        .min()
        .unwrap()
}

/// An empty file property reads one bit for each empty stream. The parse cost of a repeated
/// empty file property must not grow with the number of files.
#[test]
fn repeated_empty_file_property_cost_is_independent_of_file_count() {
    const REPEATS: usize = 200_000;
    let few = time_repeated_empty_file_properties(64, REPEATS);
    let many = time_repeated_empty_file_properties(64 * 1024, REPEATS);
    assert!(
        many < few * 10 + std::time::Duration::from_millis(50),
        "64 files took {few:?}, 65536 files took {many:?}"
    );
}

const ZEROS_SIZE: usize = 1024 * 1024;
const LIMITS_TOTAL_SIZE: u64 = ZEROS_SIZE as u64 + 5;

/// Builds a small archive with a directory, one highly compressible entry and one small entry.
fn highly_compressed_archive() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
        writer
            .push_archive_entry::<&[u8]>(ArchiveEntry::new_directory("dir"), None)
            .unwrap();
        let zeros = vec![0u8; ZEROS_SIZE];
        writer
            .push_archive_entry(
                ArchiveEntry::new_file("dir/zeros.bin"),
                Some(zeros.as_slice()),
            )
            .unwrap();
        writer
            .push_archive_entry(ArchiveEntry::new_file("small.txt"), Some(b"small" as &[u8]))
            .unwrap();
        writer.finish().unwrap();
    }
    bytes
}

fn assert_total_size_limit_error(
    result: Result<(), Error>,
    expected_max: u64,
    expected_actual: u64,
) {
    match result {
        Err(Error::TotalSizeLimitExceeded { max, actual }) => {
            assert_eq!(max, expected_max);
            assert_eq!(actual, expected_actual);
        }
        other => panic!("expected a total size limit error, got {other:?}"),
    }
}

fn assert_nothing_written(dest: &std::path::Path) {
    assert!(
        !dest.exists() || std::fs::read_dir(dest).unwrap().next().is_none(),
        "nothing may be written when a limit is exceeded"
    );
}

#[test]
fn extract_limits_reject_oversized_archive_before_writing() {
    let bytes = highly_compressed_archive();
    assert!(bytes.len() < 4 * 1024);

    let temp = tempdir().unwrap();
    let archive_path = temp.path().join("archive.7z");
    std::fs::write(&archive_path, &bytes).unwrap();
    let dest = temp.path().join("out");

    let limits = ExtractLimits::new().max_total_size(LIMITS_TOTAL_SIZE - 1);
    assert_total_size_limit_error(
        decompress_file_with_limits(&archive_path, &dest, limits),
        LIMITS_TOTAL_SIZE - 1,
        LIMITS_TOTAL_SIZE,
    );
    assert_nothing_written(&dest);
}

#[test]
fn extract_limits_count_directories_as_entries() {
    let bytes = highly_compressed_archive();
    let temp = tempdir().unwrap();
    let dest = temp.path().join("out");

    let mut called = false;
    let result = decompress_with_extract_fn_and_limits(
        Cursor::new(bytes.as_slice()),
        &dest,
        ExtractLimits::new().max_entries(2),
        |_, _, _| {
            called = true;
            Ok(true)
        },
    );
    assert!(
        matches!(result, Err(Error::EntryLimitExceeded { max: 2, actual: 3 })),
        "expected an entry limit error, got {result:?}"
    );
    assert!(
        !called,
        "the extract function must not run when a limit is exceeded"
    );
    assert_nothing_written(&dest);
}

#[test]
fn extract_limits_bound_decoder_memory() {
    let bytes = highly_compressed_archive();
    let temp = tempdir().unwrap();
    let dest = temp.path().join("out");

    let result = decompress_with_limits(
        Cursor::new(bytes.as_slice()),
        &dest,
        ExtractLimits::new().max_memory_kb(1),
    );
    assert!(
        matches!(result, Err(Error::MaxMemLimited { .. })),
        "expected a memory limit error, got {result:?}"
    );
}

#[test]
fn extract_limits_allow_archive_at_the_limit() {
    let bytes = highly_compressed_archive();
    let temp = tempdir().unwrap();
    let archive_path = temp.path().join("archive.7z");
    std::fs::write(&archive_path, &bytes).unwrap();
    let dest = temp.path().join("out");

    let limits = ExtractLimits::new()
        .max_total_size(LIMITS_TOTAL_SIZE)
        .max_entries(3)
        .max_memory_kb(64 * 1024);
    decompress_file_with_limits(&archive_path, &dest, limits).unwrap();
    assert_eq!(
        std::fs::metadata(dest.join("dir/zeros.bin")).unwrap().len(),
        ZEROS_SIZE as u64
    );
    assert_eq!(std::fs::read(dest.join("small.txt")).unwrap(), b"small");
}

#[cfg(feature = "aes256")]
#[test]
fn extract_limits_apply_to_encrypted_archives() {
    use sevenz_rust2::{
        EncoderConfiguration, EncoderMethod, decompress_with_extract_fn_password_and_limits,
        default_entry_extract_fn, encoder_options::AesEncoderOptions,
    };

    let mut bytes = Vec::new();
    {
        let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
        writer.set_content_methods(vec![
            AesEncoderOptions::new(Password::new("test")).into(),
            EncoderConfiguration::new(EncoderMethod::COPY),
        ]);
        writer
            .push_archive_entry(
                ArchiveEntry::new_file("secret.txt"),
                Some(b"secret" as &[u8]),
            )
            .unwrap();
        writer.finish().unwrap();
    }

    let temp = tempdir().unwrap();
    let dest = temp.path().join("rejected");
    let result = decompress_with_extract_fn_password_and_limits(
        Cursor::new(bytes.as_slice()),
        &dest,
        Password::new("test"),
        ExtractLimits::new().max_total_size(5),
        default_entry_extract_fn,
    );
    assert_total_size_limit_error(result, 5, 6);
    assert_nothing_written(&dest);

    let dest = temp.path().join("extracted");
    decompress_with_extract_fn_password_and_limits(
        Cursor::new(bytes.as_slice()),
        &dest,
        Password::new("test"),
        ExtractLimits::new().max_total_size(6),
        default_entry_extract_fn,
    )
    .unwrap();
    assert_eq!(std::fs::read(dest.join("secret.txt")).unwrap(), b"secret");
}

/// The AES coder of an encrypted LZMA2 block declares the compressed size, which exceeds the
/// entry for small data. A size limit that fits the entry must extract it.
#[cfg(feature = "aes256")]
#[test]
fn size_limit_of_the_entries_extracts_an_encrypted_lzma2_archive() {
    use sevenz_rust2::{
        EncoderConfiguration, EncoderMethod, decompress_with_extract_fn_password_and_limits,
        default_entry_extract_fn, encoder_options::AesEncoderOptions,
    };

    let mut bytes = Vec::new();
    {
        let mut writer = ArchiveWriter::new(Cursor::new(&mut bytes)).unwrap();
        writer.set_content_methods(vec![
            AesEncoderOptions::new(Password::new("test")).into(),
            EncoderConfiguration::new(EncoderMethod::LZMA2),
        ]);
        writer
            .push_archive_entry(ArchiveEntry::new_file("hello.txt"), Some(b"hello" as &[u8]))
            .unwrap();
        writer.finish().unwrap();
    }

    let dest = tempdir().unwrap();
    decompress_with_extract_fn_password_and_limits(
        Cursor::new(bytes.as_slice()),
        dest.path(),
        Password::new("test"),
        ExtractLimits::new().max_total_size(5),
        default_entry_extract_fn,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(dest.path().join("hello.txt")).unwrap(),
        b"hello"
    );
}
