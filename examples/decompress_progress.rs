use std::{io::Read, path::PathBuf};

use sevenz_rust2::safe_join;

/// Counts the bytes read from an entry and prints the progress of the whole archive.
struct ProgressReader<'a> {
    inner: &'a mut dyn Read,
    uncompressed_size: &'a mut u64,
    total_size: u64,
}

impl Read for ProgressReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read_size = self.inner.read(buf)?;
        if read_size > 0 {
            *self.uncompressed_size += read_size as u64;
            println!(
                "progress:{:.2}%",
                (*self.uncompressed_size as f64 / self.total_size as f64) * 100f64
            );
        }
        Ok(read_size)
    }
}

fn main() {
    let mut sz =
        sevenz_rust2::ArchiveReader::open("examples/data/sample.7z", "pass".into()).unwrap();
    let total_size: u64 = sz
        .archive()
        .files
        .iter()
        .filter(|e| e.has_stream())
        .map(|e| e.size())
        .sum();
    let mut uncompressed_size = 0;
    let dest = PathBuf::from("examples/data/sample");
    sz.for_each_entries(|entry, reader| {
        let path = safe_join(&dest, entry.name())?;
        let mut reader = ProgressReader {
            inner: reader,
            uncompressed_size: &mut uncompressed_size,
            total_size,
        };
        sevenz_rust2::default_entry_extract_fn(entry, &mut reader, &path)
    })
    .unwrap();
}
