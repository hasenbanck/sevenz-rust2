#![cfg(feature = "compress")]

use std::io::{Cursor, ErrorKind};

use sevenz_rust2::{
    Archive, ArchiveEntry, ArchiveWriter, EncoderConfiguration, Error, Password,
    encoder_options::{Lzma2Options, LzmaOptions},
};

fn assert_dictionary_rejected(config: EncoderConfiguration) {
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    writer.set_content_methods(vec![config]);

    let result = writer.push_archive_entry(ArchiveEntry::new_file("data"), Some(&b"x"[..]));
    assert!(matches!(
        result,
        Err(Error::Io(error, _)) if error.kind() == ErrorKind::InvalidInput
    ));
}

#[test]
fn lzma_rejects_unsupported_dictionary() {
    for level in [0, 6] {
        for dict_size in [1 << 30, 1 << 31, u32::MAX] {
            let mut options = LzmaOptions::from_level(level);
            options.set_dictionary_size(dict_size);
            assert_dictionary_rejected(options.into());
        }
        #[cfg(target_pointer_width = "32")]
        {
            let mut options = LzmaOptions::from_level(level);
            options.set_dictionary_size(268435455);
            assert_dictionary_rejected(options.into());
        }
    }
}

#[test]
fn lzma2_rejects_unsupported_dictionary() {
    for level in [0, 6] {
        for threads in [0, 1, 2] {
            for dict_size in [1 << 30, 1 << 31, u32::MAX] {
                let mut options = Lzma2Options::from_level_mt(level, threads, 65536);
                options.set_dictionary_size(dict_size);
                assert_dictionary_rejected(options.into());
            }
            #[cfg(target_pointer_width = "32")]
            {
                let mut options = Lzma2Options::from_level_mt(level, threads, 65536);
                options.set_dictionary_size(268435455);
                assert_dictionary_rejected(options.into());
            }
        }
    }
}

/// Writes `first`, then 20 directories, and reads the archive back. The 21 entries have no
/// stream. The bit vectors with one bit for every entry without a stream span 3 bytes.
fn write_with_directories_after(first: ArchiveEntry) -> Archive {
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    writer.push_archive_entry::<&[u8]>(first, None).unwrap();
    for i in 0..20 {
        let directory = ArchiveEntry::new_directory(&format!("dir{i:02}"));
        writer.push_archive_entry::<&[u8]>(directory, None).unwrap();
    }
    let mut output = writer.finish().unwrap();
    output.set_position(0);
    Archive::read(&mut output, &Password::empty()).unwrap()
}

fn assert_directories_after(archive: &Archive, first: &str, first_is_directory: bool) {
    assert_eq!(archive.files.len(), 21);
    assert_eq!(archive.files[0].name(), first);
    assert_eq!(archive.files[0].is_directory(), first_is_directory);
    for (i, entry) in archive.files[1..].iter().enumerate() {
        assert_eq!(entry.name(), format!("dir{i:02}"));
        assert!(entry.is_directory());
    }
}

#[test]
fn empty_file_followed_by_directories_round_trips() {
    let archive = write_with_directories_after(ArchiveEntry::new_file("empty.txt"));

    assert_directories_after(&archive, "empty.txt", false);
}

/// All entries are directories. The writer writes no `kEmptyFile` vector and only the `kAnti`
/// vector is under test.
#[test]
fn anti_item_followed_by_directories_round_trips() {
    let mut anti = ArchiveEntry::new_directory("removed");
    anti.is_anti_item = true;
    let archive = write_with_directories_after(anti);

    assert_directories_after(&archive, "removed", true);
    assert!(archive.files[0].is_anti_item());
    assert!(archive.files[1..].iter().all(|entry| !entry.is_anti_item()));
}

/// A file time of 2^63 or more exceeds the range of `SystemTime` on Windows. Extracting an
/// entry with such times must succeed.
#[cfg(all(windows, feature = "util"))]
#[test]
fn extracting_an_entry_with_file_times_beyond_system_time_succeeds() {
    use sevenz_rust2::{NtTime, decompress};

    let time = NtTime::new(u64::MAX);
    let mut entry = ArchiveEntry::new_file("file.txt");
    entry.has_creation_date = true;
    entry.creation_date = time;
    entry.has_last_modified_date = true;
    entry.last_modified_date = time;
    entry.has_access_date = true;
    entry.access_date = time;
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    writer
        .push_archive_entry(entry, Some(&b"data"[..]))
        .unwrap();
    let mut archive = writer.finish().unwrap();
    archive.set_position(0);

    let read = Archive::read(&mut archive, &Password::empty()).unwrap();
    assert_eq!(read.files[0].last_modified_date(), time);
    archive.set_position(0);

    let dest = tempfile::tempdir().unwrap();
    decompress(archive, dest.path()).unwrap();
    assert_eq!(
        std::fs::read(dest.path().join("file.txt")).unwrap(),
        b"data"
    );
}

/// Returns the range of the next header of an archive.
fn next_header_range(bytes: &[u8]) -> std::ops::Range<usize> {
    // The start header holds the next header offset at 12 and its size at 20.
    let offset = u64::from_le_bytes(bytes[12..20].try_into().unwrap()) as usize;
    let size = u64::from_le_bytes(bytes[20..28].try_into().unwrap()) as usize;
    32 + offset..32 + offset + size
}

/// Flips one bit at `index` and updates the next header CRC at 28 and the start header CRC at 8,
/// which covers the bytes 12 to 32.
fn flip_bit_in_next_header(bytes: &mut [u8], index: usize) {
    let next_header = next_header_range(bytes);
    bytes[index] ^= 0x01;
    let next_header_crc = crc32fast::hash(&bytes[next_header]);
    bytes[28..32].copy_from_slice(&next_header_crc.to_le_bytes());
    let start_header_crc = crc32fast::hash(&bytes[12..32]);
    bytes[8..12].copy_from_slice(&start_header_crc.to_le_bytes());
}

fn assert_checksum_error(bytes: &[u8]) {
    match Archive::read(&mut Cursor::new(bytes), &Password::empty()) {
        Err(Error::Io(error, _))
            if matches!(
                error.get_ref().and_then(|e| e.downcast_ref::<Error>()),
                Some(Error::ChecksumVerificationFailed)
            ) => {}
        other => panic!("expected a checksum error, got {:?}", other.err()),
    }
}

#[test]
fn compressed_header_with_a_wrong_crc_in_the_sub_streams_info_is_rejected() {
    // The archive holds the CRC of its encoded header in the SubStreamsInfo and none in the block.
    let mut bytes = std::fs::read("tests/resources/header_crc_in_sub_streams.7z").unwrap();
    Archive::read(&mut Cursor::new(bytes.as_slice()), &Password::empty()).unwrap();

    // The encoded header ends with the end marker of the UnpackInfo, kSubStreamsInfo, kCRC, the
    // all-defined flag, the header CRC and the end markers of the SubStreamsInfo and of the
    // StreamsInfo.
    let next_header = next_header_range(&bytes);
    assert_eq!(bytes[next_header.start], 0x17, "the header must be encoded");
    assert_eq!(
        bytes[next_header.end - 10..next_header.end - 6],
        [0x00, 0x08, 0x0A, 0x01]
    );
    assert_eq!(bytes[next_header.end - 2..next_header.end], [0x00, 0x00]);

    flip_bit_in_next_header(&mut bytes, next_header.end - 6);
    assert_checksum_error(&bytes);
}

#[test]
fn encoded_header_holds_its_crc_in_the_block() {
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    for i in 0..32 {
        let name = format!("a/rather/long/directory/name/that/compresses/well/file_{i}.txt");
        writer
            .push_archive_entry(ArchiveEntry::new_file(&name), Some(&b"data"[..]))
            .unwrap();
    }
    let mut bytes = writer.finish().unwrap().into_inner();
    let next_header = next_header_range(&bytes);
    assert_eq!(bytes[next_header.start], 0x17, "the header must be encoded");

    // The LZMA coder of the header block is followed by kCodersUnpackSize and the unpack size.
    // The block CRC follows: kCRC, the all-defined flag and the CRC. The end markers of the
    // UnpackInfo and of the StreamsInfo end the header, without a SubStreamsInfo.
    let header = &bytes[next_header.clone()];
    let lzma_coder = [0x23, 0x03, 0x01, 0x01, 0x05, 0x5D];
    let coder = header
        .windows(lzma_coder.len())
        .position(|window| window == lzma_coder)
        .unwrap();
    let unpack_size = coder + lzma_coder.len() + 4;
    assert_eq!(header[unpack_size], 0x0C);
    let crc = unpack_size + 2 + header[unpack_size + 1].leading_ones() as usize;
    assert_eq!(header[crc..crc + 2], [0x0A, 0x01]);
    assert_eq!(header[crc + 6..], [0x00, 0x00]);

    flip_bit_in_next_header(&mut bytes, next_header.start + crc + 2);
    assert_checksum_error(&bytes);
}
