#[cfg(all(feature = "aes256", feature = "util"))]
#[test]
fn test_decompress_file_with_password() {
    use std::{fs::read_to_string, path::PathBuf};

    use sevenz_rust2::decompress_file_with_password;
    use tempfile::tempdir;

    let mut source_file = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    source_file.push("tests/resources/encrypted.7z");
    let temp_dir = tempdir().unwrap();
    let target = temp_dir.path().to_path_buf();
    let mut file1_path = target.clone();
    file1_path.push("encripted/7zFormat.txt");
    let r = decompress_file_with_password(source_file, target.as_path(), "sevenz-rust".into());
    assert!(r.is_ok());
    assert!(
        read_to_string(file1_path)
            .unwrap()
            .starts_with("7z is the new archive format, providing high compression ratio.")
    )
}

#[cfg(feature = "aes256")]
#[test]
fn test_decompress_file_with_password_small() {
    use std::path::PathBuf;

    use sevenz_rust2::ArchiveReader;

    let mut source_file = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    source_file.push("tests/resources/aes_small_test.7z");

    let password = "iBlm8NTigvru0Jr0".into();
    let mut seven =
        ArchiveReader::new(std::fs::File::open(source_file).unwrap(), password).unwrap();
    seven.for_each_entries(|_entry, _reader| Ok(true)).unwrap();
}

#[cfg(feature = "aes256")]
#[test]
fn test_unread_entry_data_of_an_encrypted_solid_block() {
    use sevenz_rust2::ArchiveReader;

    // One encrypted solid block holds `encripted/7zFormat.txt` and `encripted/7ziplogo.png`. The
    // closure leaves the first entry unread. The second entry must decode with the right password.
    let path = "tests/resources/encrypted.7z";
    let password = "sevenz-rust";
    let mut reader = ArchiveReader::open(path, password.into()).unwrap();
    let expected = reader.read_file("encripted/7ziplogo.png").unwrap();

    let mut reader = ArchiveReader::open(path, password.into()).unwrap();
    let mut second = None;
    reader
        .for_each_entries(|entry, data| {
            if entry.name() == "encripted/7ziplogo.png" {
                let mut buf = Vec::new();
                data.read_to_end(&mut buf)?;
                second = Some(buf);
            }
            Ok(true)
        })
        .unwrap();
    assert_eq!(second, Some(expected));
}

#[cfg(all(feature = "aes256", feature = "compress"))]
#[test]
fn test_wrong_password_that_decodes_the_header_cleanly() {
    use std::io::Cursor;

    use sevenz_rust2::{
        ArchiveEntry, ArchiveReader, ArchiveWriter, EncoderMethod, Error, Password,
        encoder_options::AesEncoderOptions,
    };

    // With this salt and IV the wrong password "wrong" decrypts the encrypted header to bytes that
    // LZMA decodes to the declared size without an error. Only the header CRC reveals the wrong
    // password.
    let mut aes = AesEncoderOptions::new(Password::from("s3cr3t"));
    aes.salt = [0; 16];
    aes.iv = [0; 16];
    aes.iv[..4].copy_from_slice(&5298u32.to_le_bytes());

    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    writer.set_content_methods(vec![aes.into(), EncoderMethod::LZMA2.into()]);
    writer
        .push_archive_entry(
            ArchiveEntry::new_file("otelcol"),
            Some(Cursor::new(&b"the-program"[..])),
        )
        .unwrap();
    let bytes = writer.finish().unwrap().into_inner();

    match ArchiveReader::new(Cursor::new(bytes.as_slice()), Password::from("wrong")) {
        Err(Error::MaybeBadPassword(_)) => {}
        other => panic!("expected MaybeBadPassword, got {:?}", other.err()),
    }

    let mut reader = ArchiveReader::new(Cursor::new(bytes.as_slice()), "s3cr3t".into()).unwrap();
    assert_eq!(reader.read_file("otelcol").unwrap(), b"the-program");
}

#[cfg(feature = "aes256")]
#[test]
fn test_wrong_password_with_the_header_crc_in_the_sub_streams_info() {
    use sevenz_rust2::{ArchiveReader, Error, Password};

    // The archive holds the CRC of its encrypted header in the SubStreamsInfo and none in the
    // block. The wrong password "wrong" decrypts the header to bytes that LZMA decodes to the
    // declared size without an error.
    let path = "tests/resources/header_crc_in_sub_streams_encrypted.bin";
    match ArchiveReader::open(path, Password::from("wrong")) {
        Err(Error::MaybeBadPassword(_)) => {}
        other => panic!("expected MaybeBadPassword, got {:?}", other.err()),
    }

    let mut reader = ArchiveReader::open(path, "s3cr3t".into()).unwrap();
    assert_eq!(reader.read_file("otelcol").unwrap(), b"the-program");
}
