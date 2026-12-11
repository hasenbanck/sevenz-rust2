use std::{cell::Cell, io, io::Read};

#[cfg(feature = "bzip2")]
use bzip2::read::BzDecoder;
#[cfg(feature = "deflate")]
use flate2::bufread::DeflateDecoder;
use lzma_rust2::{
    Lzma2Reader, Lzma2ReaderMt, LzmaReader,
    filter::{bcj::BcjReader, delta::DeltaReader},
    lzma_get_memory_usage_by_props, lzma2_get_memory_usage,
};
#[cfg(feature = "ppmd")]
use ppmd_rust::{
    PPMD7_MAX_MEM_SIZE, PPMD7_MAX_ORDER, PPMD7_MIN_MEM_SIZE, PPMD7_MIN_ORDER, Ppmd7Decoder,
};

#[cfg(feature = "brotli")]
use crate::codec::brotli::BrotliDecoder;
#[cfg(feature = "lz4")]
use crate::codec::lz4::Lz4Decoder;
#[cfg(feature = "zstd")]
use crate::codec::zstd::ZstdReader;
#[cfg(feature = "aes256")]
use crate::encryption::Aes256Sha256Decoder;
use crate::{ByteReader, Password, archive::EncoderMethod, block::Coder, error::Error};

/// The memory of a BZIP2 decoder in KiB: 100 kB and four bytes for each byte of the largest
/// block of 900 kB.
#[cfg(feature = "bzip2")]
const BZIP2_MEMORY_KB: usize = 3_700_000usize.div_ceil(1024);
/// The memory of a DEFLATE decoder in KiB: the window and the input buffer.
#[cfg(feature = "deflate")]
const DEFLATE_MEMORY_KB: usize = 64;
/// The memory of an LZ4 decoder in KiB: an input and an output block of 8 MiB for a legacy
/// frame, and the window.
#[cfg(feature = "lz4")]
const LZ4_MEMORY_KB: usize = 2 * 8 * 1024 + 64;

#[cfg(any(feature = "ppmd", feature = "aes256"))]
pub struct OutputBoundReader<R> {
    inner: R,
    remaining: u64,
}

#[cfg(any(feature = "ppmd", feature = "aes256"))]
impl<R> OutputBoundReader<R> {
    fn new(inner: R, remaining: u64) -> Self {
        Self { inner, remaining }
    }
}

#[cfg(any(feature = "ppmd", feature = "aes256"))]
impl<R: Read> Read for OutputBoundReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let bound = buf
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let size = self.inner.read(&mut buf[..bound])?;
        self.remaining -= size as u64;
        Ok(size)
    }
}

pub enum Decoder<R: Read> {
    Copy(R),
    Lzma(Box<LzmaReader<R>>),
    Lzma2(Box<Lzma2Reader<R>>),
    Lzma2Mt(Box<Lzma2ReaderMt<R>>),
    #[cfg(feature = "ppmd")]
    Ppmd(Box<OutputBoundReader<Ppmd7Decoder<R>>>),
    Bcj(BcjReader<R>),
    Delta(DeltaReader<R>),
    #[cfg(feature = "brotli")]
    Brotli(Box<BrotliDecoder<R>>),
    #[cfg(feature = "bzip2")]
    Bzip2(BzDecoder<R>),
    #[cfg(feature = "deflate")]
    Deflate(DeflateDecoder<std::io::BufReader<R>>),
    #[cfg(feature = "lz4")]
    Lz4(Lz4Decoder<R>),
    #[cfg(feature = "zstd")]
    Zstd(Box<ZstdReader<R>>),
    #[cfg(feature = "aes256")]
    Aes256Sha256(Box<OutputBoundReader<Aes256Sha256Decoder<R>>>),
}

impl<R: Read> Read for Decoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Decoder::Copy(r) => r.read(buf),
            Decoder::Lzma(r) => r.read(buf),
            Decoder::Lzma2(r) => r.read(buf),
            Decoder::Lzma2Mt(r) => r.read(buf),
            #[cfg(feature = "ppmd")]
            Decoder::Ppmd(r) => r.read(buf),
            Decoder::Bcj(r) => r.read(buf),
            Decoder::Delta(r) => r.read(buf),
            #[cfg(feature = "brotli")]
            Decoder::Brotli(r) => r.read(buf),
            #[cfg(feature = "bzip2")]
            Decoder::Bzip2(r) => r.read(buf),
            #[cfg(feature = "deflate")]
            Decoder::Deflate(r) => r.read(buf),
            #[cfg(feature = "lz4")]
            Decoder::Lz4(r) => r.read(buf),
            #[cfg(feature = "zstd")]
            Decoder::Zstd(r) => r.read(buf),
            #[cfg(feature = "aes256")]
            Decoder::Aes256Sha256(r) => r.read(buf),
        }
    }
}

/// The dictionaries and models of one block use at most this many times the memory limit
/// together. A BCJ2 block of 7-Zip decodes four packed streams.
const BLOCK_DICTIONARIES: usize = 4;
/// The fixed buffers of the decoders of one block in KiB, unless the dictionaries of the block
/// may use more. A BCJ2 coder with an LZ4 decoder on each of its four inputs needs 66 MiB.
const BLOCK_BUFFERS_KB: usize = 96 * 1024;
/// The memory of a BCJ2 decoder in KiB: a buffer of 256 KiB for each of its four inputs.
const BCJ2_MEMORY_KB: usize = 1024;

/// The memory budget of the decoders of one block, which are alive together. The dictionary
/// or model of each decoder fits the memory limit. The dictionaries together and the fixed
/// buffers of the decoders together have separate bounds for the block.
pub(crate) struct DecoderMemory {
    limit_kb: usize,
    max_dictionaries_kb: usize,
    max_buffers_kb: usize,
    dictionaries_kb: Cell<usize>,
    buffers_kb: Cell<usize>,
}

impl DecoderMemory {
    /// Creates the budget of a block of entries.
    pub(crate) fn new(limit_kb: usize) -> Self {
        let max_dictionaries_kb = limit_kb.saturating_mul(BLOCK_DICTIONARIES);
        Self::with_bounds(
            limit_kb,
            max_dictionaries_kb,
            BLOCK_BUFFERS_KB.max(max_dictionaries_kb),
        )
    }

    /// Creates the budget of the block of an encoded header. Its decoders together fit the
    /// limit.
    pub(crate) fn for_header(limit_kb: usize) -> Self {
        Self::with_bounds(limit_kb, limit_kb, limit_kb)
    }

    fn with_bounds(limit_kb: usize, max_dictionaries_kb: usize, max_buffers_kb: usize) -> Self {
        Self {
            limit_kb,
            max_dictionaries_kb,
            max_buffers_kb,
            dictionaries_kb: Cell::new(0),
            buffers_kb: Cell::new(0),
        }
    }

    fn is_limited(&self) -> bool {
        self.limit_kb < crate::reader::MAX_MEM_LIMIT_KB
    }

    /// Charges a dictionary or model of `kb` KiB.
    fn charge_dictionary(&self, kb: usize) -> Result<(), Error> {
        if !self.is_limited() {
            return Ok(());
        }
        if kb > self.limit_kb {
            return Err(Error::MaxMemLimited {
                max_kb: self.limit_kb,
                actaul_kb: kb,
            });
        }
        Self::charge(&self.dictionaries_kb, kb, self.max_dictionaries_kb)
    }

    /// Charges fixed buffers of `kb` KiB.
    pub(crate) fn charge_buffers(&self, kb: usize) -> Result<(), Error> {
        if !self.is_limited() {
            return Ok(());
        }
        Self::charge(&self.buffers_kb, kb, self.max_buffers_kb)
    }

    /// Charges `kb` KiB to `used`, which holds at most `max_kb`.
    fn charge(used: &Cell<usize>, kb: usize, max_kb: usize) -> Result<(), Error> {
        let used_kb = used.get().saturating_add(kb);
        if used_kb > max_kb {
            return Err(Error::MaxMemLimited {
                max_kb,
                actaul_kb: used_kb,
            });
        }
        used.set(used_kb);
        Ok(())
    }

    /// Charges the dictionary memory a decoder whose window is known only from its input may
    /// use, and returns it. Without a limit it returns `None`.
    #[cfg(any(feature = "brotli", feature = "zstd"))]
    fn charge_window(&self) -> Result<Option<usize>, Error> {
        if !self.is_limited() {
            return Ok(None);
        }
        let max_window_kb = self
            .limit_kb
            .min(self.max_dictionaries_kb - self.dictionaries_kb.get());
        self.charge_dictionary(max_window_kb)?;
        Ok(Some(max_window_kb))
    }
}

/// Returns the part of a dictionary of `dict_size` bytes that `uncompressed_len` bytes of
/// data use, at least the smallest dictionary. A length above `u64::MAX / 2` is unknown.
fn used_dict_size(dict_size: u32, uncompressed_len: u64) -> u32 {
    let dict_size = if uncompressed_len <= u64::MAX / 2 {
        dict_size.min(u32::try_from(uncompressed_len).unwrap_or(u32::MAX))
    } else {
        dict_size
    };
    dict_size.max(lzma_rust2::DICT_SIZE_MIN)
}

/// Charges the fixed buffers of a BCJ2 decoder.
pub(crate) fn charge_bcj2(memory: &DecoderMemory) -> Result<(), Error> {
    memory.charge_buffers(BCJ2_MEMORY_KB)
}

pub fn add_decoder<I: Read>(
    input: I,
    uncompressed_len: u64,
    coder: &Coder,
    #[allow(unused)] password: &Password,
    memory: &DecoderMemory,
    threads: u32,
) -> Result<Decoder<I>, Error> {
    let method = EncoderMethod::by_id(coder.encoder_method_id());
    let method = if let Some(m) = method {
        m
    } else {
        let id = coder.encoder_method_id();
        // The `Debug` text of a byte slice holds at most 5 bytes for each byte and 2 brackets.
        return Err(unsupported_method(5 * id.len() + 2, format_args!("{id:?}")));
    };
    match method.id() {
        EncoderMethod::ID_COPY => Ok(Decoder::Copy(input)),
        EncoderMethod::ID_LZMA => {
            // Validate the length before touching the properties: `get_lzma_dic_size`
            // slices `[1..5]`, which would panic on an attacker-supplied short field.
            if coder.properties.len() < 5 {
                return Err(Error::Other("LZMA properties too short".into()));
            }
            let dict_size = get_lzma_dic_size(coder)?;
            let props = coder.properties[0];
            // The reader sizes its dictionary to the data it decodes.
            let mem_size =
                lzma_get_memory_usage_by_props(used_dict_size(dict_size, uncompressed_len), props)
                    .map_err(|e| Error::bad_password(e, !password.is_empty()))?
                    as usize;
            memory.charge_dictionary(mem_size)?;
            let mut lz =
                LzmaReader::new_with_props(input, uncompressed_len, props, dict_size, None)
                    .map_err(|e| Error::bad_password(e, !password.is_empty()))?;
            // Raw 7z LZMA commonly omits an end marker, so its declared size is
            // required for termination. Do not merely trust it: require the
            // range coder to be in a valid terminal state at that boundary.
            lz.set_relaxed_end_condition(false);
            // Expose recovered output to entry callbacks. Consumers must read
            // through block completion to observe deferred decode errors.
            lz.set_defer_errors(true);
            Ok(Decoder::Lzma(Box::new(lz)))
        }
        EncoderMethod::ID_LZMA2 => {
            let dic_size = used_dict_size(get_lzma2_dic_size(coder)?, uncompressed_len);
            let mem_size = lzma2_get_memory_usage(dic_size) as usize;
            memory.charge_dictionary(mem_size)?;

            // The multi-threaded reader decodes each work unit into one buffer, and the
            // archive picks the size of a work unit. Only one thread decodes under a limit.
            let lz = if threads < 2 || memory.is_limited() {
                Decoder::Lzma2(Box::new(Lzma2Reader::new(input, dic_size, None)))
            } else {
                Decoder::Lzma2Mt(Box::new(Lzma2ReaderMt::new(input, dic_size, None, threads)))
            };

            Ok(lz)
        }
        #[cfg(feature = "ppmd")]
        EncoderMethod::ID_PPMD => {
            let (order, memory_size) = get_ppmd_order_memory_size(coder, memory)?;
            let ppmd = Ppmd7Decoder::new(input, order, memory_size).map_err(ppmd_error)?;
            // PPMd7 streams may omit an end marker and therefore intrinsically
            // require the folder size for framing. CRC and block validation
            // still verify that boundary; policy limits never use this value.
            Ok(Decoder::Ppmd(Box::new(OutputBoundReader::new(
                ppmd,
                uncompressed_len,
            ))))
        }
        #[cfg(feature = "brotli")]
        EncoderMethod::ID_BROTLI => {
            // The window of a stream is its dictionary. The decoder checks the window of each
            // stream against the dictionary memory it may use.
            let max_window_kb = memory.charge_window()?;
            let de = BrotliDecoder::new(input, 4096, max_window_kb)?;
            Ok(Decoder::Brotli(Box::new(de)))
        }
        #[cfg(feature = "bzip2")]
        EncoderMethod::ID_BZIP2 => {
            memory.charge_buffers(BZIP2_MEMORY_KB)?;
            let de = BzDecoder::new(input);
            Ok(Decoder::Bzip2(de))
        }
        #[cfg(feature = "deflate")]
        EncoderMethod::ID_DEFLATE => {
            memory.charge_buffers(DEFLATE_MEMORY_KB)?;
            let buf_read = std::io::BufReader::new(input);
            let de = DeflateDecoder::new(buf_read);
            Ok(Decoder::Deflate(de))
        }
        #[cfg(feature = "lz4")]
        EncoderMethod::ID_LZ4 => {
            memory.charge_buffers(LZ4_MEMORY_KB)?;
            let de = Lz4Decoder::new(input)?;
            Ok(Decoder::Lz4(de))
        }
        #[cfg(feature = "zstd")]
        EncoderMethod::ID_ZSTD => {
            // The window of a frame is its dictionary. The reader checks the window of each
            // frame against the dictionary memory this decoder may use.
            let max_window_kb = memory.charge_window()?;
            Ok(Decoder::Zstd(Box::new(ZstdReader::new(
                input,
                max_window_kb,
            )?)))
        }
        EncoderMethod::ID_BCJ_X86 => {
            let de = BcjReader::new_x86(input, 0);
            Ok(Decoder::Bcj(de))
        }
        EncoderMethod::ID_BCJ_ARM => {
            let de = BcjReader::new_arm(input, 0);
            Ok(Decoder::Bcj(de))
        }
        EncoderMethod::ID_BCJ_ARM64 => {
            let de = BcjReader::new_arm64(input, 0);
            Ok(Decoder::Bcj(de))
        }
        EncoderMethod::ID_BCJ_ARM_THUMB => {
            let de = BcjReader::new_arm_thumb(input, 0);
            Ok(Decoder::Bcj(de))
        }
        EncoderMethod::ID_BCJ_PPC => {
            let de = BcjReader::new_ppc(input, 0);
            Ok(Decoder::Bcj(de))
        }
        EncoderMethod::ID_BCJ_IA64 => {
            let de = BcjReader::new_ia64(input, 0);
            Ok(Decoder::Bcj(de))
        }
        EncoderMethod::ID_BCJ_SPARC => {
            let de = BcjReader::new_sparc(input, 0);
            Ok(Decoder::Bcj(de))
        }
        EncoderMethod::ID_BCJ_RISCV => {
            let de = BcjReader::new_riscv(input, 0);
            Ok(Decoder::Bcj(de))
        }
        EncoderMethod::ID_DELTA => {
            // The distance is `properties[0] + 1` in the range 1..=256. Widen to `usize`
            // before the `+1` so a property byte of `0xFF` yields 256, not 0 (a `u8`
            // `wrapping_add` would wrap to a zero distance and mis-decode / divide by zero).
            let d = coder.properties.first().map_or(1, |b| *b as usize + 1);
            let de = DeltaReader::new(input, d);
            Ok(Decoder::Delta(de))
        }
        #[cfg(feature = "aes256")]
        EncoderMethod::ID_AES256_SHA256 => {
            if password.is_empty() {
                return Err(Error::PasswordRequired);
            }
            let de = Aes256Sha256Decoder::new(input, &coder.properties, password)?;
            Ok(Decoder::Aes256Sha256(Box::new(OutputBoundReader::new(
                de,
                uncompressed_len,
            ))))
        }
        _ => Err(unsupported_method(
            method.name().len(),
            format_args!("{}", method.name()),
        )),
    }
}

/// Returns an unsupported method error with a `text` of at most `max_len` bytes that names the
/// method or its id. The text is allocated with fallible allocation and is empty when memory is
/// exhausted.
fn unsupported_method(max_len: usize, text: std::fmt::Arguments) -> Error {
    let mut name = String::new();
    if name.try_reserve_exact(max_len).is_ok() {
        let _ = std::fmt::Write::write_fmt(&mut name, text);
    }
    Error::UnsupportedCompressionMethod(name)
}

/// Converts a PPMd error into the crate error without allocation. Memory can be exhausted when
/// the model memory is refused, and an error must not allocate.
#[cfg(feature = "ppmd")]
fn ppmd_error(err: ppmd_rust::Error) -> Error {
    match err {
        ppmd_rust::Error::RangeDecoderInitialization => {
            Error::other("Could not initialize the range decoder")
        }
        ppmd_rust::Error::InvalidParameter => Error::other("Wrong PPMd parameter"),
        ppmd_rust::Error::IoError(err) => err.into(),
        ppmd_rust::Error::MemoryAllocation => Error::other("cannot allocate the PPMd memory"),
    }
}

#[cfg(feature = "ppmd")]
fn get_ppmd_order_memory_size(coder: &Coder, memory: &DecoderMemory) -> Result<(u32, u32), Error> {
    if coder.properties.len() < 5 {
        return Err(Error::other("PPMD properties too short"));
    }
    let order = coder.properties[0] as u32;
    let memory_size = u32::from_le_bytes([
        coder.properties[1],
        coder.properties[2],
        coder.properties[3],
        coder.properties[4],
    ]);

    if order < PPMD7_MIN_ORDER {
        return Err(Error::other("PPMD order smaller than PPMD7_MIN_ORDER"));
    }

    if order > PPMD7_MAX_ORDER {
        return Err(Error::other("PPMD order larger than PPMD7_MAX_ORDER"));
    }

    if memory_size < PPMD7_MIN_MEM_SIZE {
        return Err(Error::other(
            "PPMD memory size smaller than PPMD7_MIN_MEM_SIZE",
        ));
    }

    if memory_size > PPMD7_MAX_MEM_SIZE {
        return Err(Error::other(
            "PPMD memory size larger than PPMD7_MAX_MEM_SIZE",
        ));
    }

    memory.charge_dictionary(memory_size.div_ceil(1024) as usize)?;

    Ok((order, memory_size))
}

fn get_lzma2_dic_size(coder: &Coder) -> Result<u32, Error> {
    if coder.properties.is_empty() {
        return Err(Error::other("LZMA2 properties too short"));
    }
    let dict_size_bits = 0xFF & coder.properties[0] as u32;
    if (dict_size_bits & (!0x3F)) != 0 {
        return Err(Error::other("Unsupported LZMA2 property bits"));
    }
    if dict_size_bits > 40 {
        return Err(Error::other("Dictionary larger than 4GiB maximum size"));
    }
    if dict_size_bits == 40 {
        return Ok(0xFFFFFFFF);
    }
    let size = (2 | (dict_size_bits & 0x1)) << (dict_size_bits / 2 + 11);
    Ok(size)
}

fn get_lzma_dic_size(coder: &Coder) -> io::Result<u32> {
    let mut props = &coder.properties[1..5];
    props.read_u32()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn coder(method: &[u8], properties: Vec<u8>) -> Coder {
        let mut coder = Coder::default();
        coder.id_size = method.len();
        coder.decompression_method_id_mut().copy_from_slice(method);
        coder.properties = properties;
        coder
    }

    #[test]
    fn lzma_dictionary_is_checked_before_decoder_allocation() {
        let coder = coder(EncoderMethod::ID_LZMA, vec![93, 0, 0, 0, 0x10]);
        let result = add_decoder(
            Cursor::new(Vec::<u8>::new()),
            1 << 40,
            &coder,
            &Password::empty(),
            &DecoderMemory::new(1024),
            1,
        );
        assert!(matches!(result, Err(Error::MaxMemLimited { .. })));
    }

    /// An LZMA2 coder that declares no output decodes an uncompressed chunk of 5 bytes with the
    /// smallest dictionary.
    #[test]
    fn lzma2_coder_without_output_decodes_with_the_smallest_dictionary() {
        let coder = coder(EncoderMethod::ID_LZMA2, vec![40]);
        // An uncompressed chunk with a dictionary reset, 5 bytes, then the end marker.
        let stream = vec![0x01, 0x00, 0x04, 1, 2, 3, 4, 5, 0x00];
        let mut decoder = add_decoder(
            Cursor::new(stream),
            0,
            &coder,
            &Password::empty(),
            &DecoderMemory::new(1024),
            1,
        )
        .unwrap();

        let mut output = Vec::new();
        decoder.read_to_end(&mut output).unwrap();

        assert_eq!(output, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn lzma2_dictionary_is_checked_before_decoder_allocation() {
        let coder = coder(EncoderMethod::ID_LZMA2, vec![40]);
        let result = add_decoder(
            Cursor::new(Vec::<u8>::new()),
            1 << 40,
            &coder,
            &Password::empty(),
            &DecoderMemory::new(1024),
            1,
        );
        assert!(matches!(result, Err(Error::MaxMemLimited { .. })));
    }

    #[test]
    fn lzma2_decodes_with_one_thread_under_a_memory_limit() {
        let coder = coder(EncoderMethod::ID_LZMA2, vec![0]);
        for (limit, threaded) in [(1024, false), (crate::reader::MAX_MEM_LIMIT_KB, true)] {
            let result = add_decoder(
                Cursor::new(Vec::<u8>::new()),
                1,
                &coder,
                &Password::empty(),
                &DecoderMemory::new(limit),
                4,
            );
            assert_eq!(
                matches!(result, Ok(Decoder::Lzma2Mt(_))),
                threaded,
                "memory limit {limit} KiB"
            );
        }
    }

    /// Returns `len` pseudo-random bytes, which keep the window of a zstd frame in use.
    #[cfg(feature = "zstd")]
    fn random_bytes(len: usize) -> Vec<u8> {
        let mut state = 0x2545F491u32;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect()
    }

    /// Returns a zstd frame of `data`. A frame with its content size has a window of that
    /// size. A frame without it has a window of `2^window_log`.
    #[cfg(feature = "zstd")]
    fn zstd_frame(data: &[u8], content_size: bool, window_log: u32) -> Vec<u8> {
        let mut encoder = zstd::Encoder::new(Vec::new(), 1).unwrap();
        if content_size {
            encoder
                .set_pledged_src_size(Some(data.len() as u64))
                .unwrap();
        } else {
            encoder.include_contentsize(false).unwrap();
        }
        encoder.window_log(window_log).unwrap();
        std::io::Write::write_all(&mut encoder, data).unwrap();
        encoder.finish().unwrap()
    }

    /// Decodes `frames` under a memory limit of `limit_kb`.
    #[cfg(feature = "zstd")]
    fn decode_zstd(frames: &[u8], limit_kb: usize) -> (Vec<u8>, Result<usize, Error>) {
        let mut decoder = add_decoder(
            Cursor::new(frames.to_vec()),
            0,
            &coder(EncoderMethod::ID_ZSTD, Vec::new()),
            &Password::empty(),
            &DecoderMemory::new(limit_kb),
            1,
        )
        .unwrap();
        let mut output = Vec::new();
        let result = decoder.read_to_end(&mut output).map_err(Error::from);
        (output, result)
    }

    /// A frame of 3 MiB with its content size has a window of 3 MiB, which fits a limit of
    /// 3 MiB and exceeds a limit of 1 KiB less.
    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_window_of_a_frame_is_compared_to_the_limit() {
        let data = random_bytes(3 << 20);
        let frame = zstd_frame(&data, true, 22);

        let (output, result) = decode_zstd(&frame, 3072);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(output, data);

        let (_, result) = decode_zstd(&frame, 3071);
        assert!(
            matches!(
                result,
                Err(Error::MaxMemLimited {
                    max_kb: 3071,
                    actaul_kb: 3072
                })
            ),
            "{result:?}"
        );
    }

    /// A frame of zstd v0.7 or older declares its window in another format. Under a limit the
    /// frame is rejected before it is decoded.
    #[cfg(feature = "zstd")]
    #[test]
    fn legacy_zstd_frame_is_rejected_under_a_limit() {
        for magic in [0xFD2FB51Eu32, 0xFD2FB522, 0xFD2FB527] {
            let mut frame = magic.to_le_bytes().to_vec();
            frame.extend_from_slice(&[0x00; 16]);

            let (_, result) = decode_zstd(&frame, 1024);

            assert!(
                matches!(result, Err(Error::Unsupported(_))),
                "magic {magic:#X}: {result:?}"
            );
        }
    }

    /// Other dictionaries of the block use 3.5 MiB of the 4 MiB they may use together under a
    /// limit of 1 MiB. A frame with a window of 256 KiB fits the rest.
    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_window_fits_the_rest_of_the_block() {
        let data = random_bytes(256 << 10);
        let frame = zstd_frame(&data, true, 18);
        let memory = DecoderMemory::new(1024);
        memory.charge_dictionary(1024).unwrap();
        memory.charge_dictionary(1024).unwrap();
        memory.charge_dictionary(1024).unwrap();
        memory.charge_dictionary(512).unwrap();

        let mut decoder = add_decoder(
            Cursor::new(frame),
            0,
            &coder(EncoderMethod::ID_ZSTD, Vec::new()),
            &Password::empty(),
            &memory,
            1,
        )
        .unwrap();
        let mut output = Vec::new();
        decoder.read_to_end(&mut output).unwrap();

        assert_eq!(output, data);
    }

    /// The second frame has a larger window than the first one. Each frame must fit the limit.
    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_window_of_each_frame_is_compared_to_the_limit() {
        let first = random_bytes(1 << 20);
        let mut frames = zstd_frame(&first, false, 20);
        frames.extend(zstd_frame(&random_bytes(3 << 20), false, 22));

        let (output, result) = decode_zstd(&frames, 2048);

        assert!(output.starts_with(&first));
        assert!(
            matches!(
                result,
                Err(Error::MaxMemLimited {
                    max_kb: 2048,
                    actaul_kb: 4096
                })
            ),
            "{result:?}"
        );
    }

    /// Returns a Brotli stream of `data` with a window of `2^window_bits`. A window above 24
    /// bits needs the large window format.
    #[cfg(feature = "brotli")]
    fn brotli_stream(data: &[u8], window_bits: i32) -> Vec<u8> {
        let params = brotli::enc::BrotliEncoderParams {
            quality: 5,
            lgwin: window_bits,
            large_window: window_bits > 24,
            ..Default::default()
        };
        let mut output = Vec::new();
        {
            let mut writer = brotli::CompressorWriter::with_params(&mut output, 4096, &params);
            std::io::Write::write_all(&mut writer, data).unwrap();
        }
        output
    }

    /// Decodes a Brotli `stream` under a memory limit of `limit_kb`.
    #[cfg(feature = "brotli")]
    fn decode_brotli(stream: &[u8], limit_kb: usize) -> Result<Vec<u8>, Error> {
        let mut decoder = add_decoder(
            Cursor::new(stream.to_vec()),
            0,
            &coder(EncoderMethod::ID_BROTLI, Vec::new()),
            &Password::empty(),
            &DecoderMemory::new(limit_kb),
            1,
        )?;
        let mut output = Vec::new();
        decoder.read_to_end(&mut output)?;
        Ok(output)
    }

    /// The window of a Brotli stream is its dictionary and must fit the limit, in the standard
    /// and in the large window format.
    #[cfg(feature = "brotli")]
    #[test]
    fn brotli_window_is_compared_to_the_limit() {
        let data = vec![7u8; 1000];
        for (window_bits, window_kb) in [(22, 4096), (26, 65536)] {
            let stream = brotli_stream(&data, window_bits);
            assert!(
                matches!(decode_brotli(&stream, window_kb), Ok(output) if output == data),
                "window of 2^{window_bits}"
            );
            let result = decode_brotli(&stream, window_kb - 1);
            assert!(
                matches!(
                    result,
                    Err(Error::MaxMemLimited { max_kb, actaul_kb })
                        if max_kb == window_kb - 1 && actaul_kb == window_kb
                ),
                "window of 2^{window_bits}: {result:?}"
            );
        }
    }

    /// A decoder with fixed buffers fits any memory limit. The fixed buffers of a block have
    /// their own bound, which grows with a limit whose dictionaries may use more.
    #[test]
    fn fixed_decoder_buffers_are_bounded_for_the_block() {
        let methods: &[&[u8]] = &[
            #[cfg(feature = "bzip2")]
            EncoderMethod::ID_BZIP2,
            #[cfg(feature = "deflate")]
            EncoderMethod::ID_DEFLATE,
            #[cfg(feature = "lz4")]
            EncoderMethod::ID_LZ4,
        ];
        for &method in methods {
            let add = |memory: &DecoderMemory| {
                add_decoder(
                    Cursor::new(Vec::<u8>::new()),
                    1,
                    &coder(method, Vec::new()),
                    &Password::empty(),
                    memory,
                    1,
                )
            };
            assert!(
                !matches!(
                    add(&DecoderMemory::new(1)),
                    Err(Error::MaxMemLimited { .. })
                ),
                "method {method:?}"
            );

            let memory = DecoderMemory::new(1);
            memory.charge_buffers(BLOCK_BUFFERS_KB).unwrap();
            assert!(
                matches!(add(&memory), Err(Error::MaxMemLimited { .. })),
                "method {method:?}"
            );

            let memory = DecoderMemory::new(BLOCK_BUFFERS_KB);
            memory.charge_buffers(BLOCK_BUFFERS_KB).unwrap();
            assert!(
                !matches!(add(&memory), Err(Error::MaxMemLimited { .. })),
                "method {method:?}"
            );
        }
    }

    #[cfg(feature = "ppmd")]
    #[test]
    fn ppmd_byte_size_is_compared_to_kibibyte_limit() {
        let coder = coder(
            EncoderMethod::ID_PPMD,
            [6u8]
                .into_iter()
                .chain((2u32 << 20).to_le_bytes())
                .collect(),
        );
        assert!(matches!(
            get_ppmd_order_memory_size(&coder, &DecoderMemory::new(1024)),
            Err(Error::MaxMemLimited { .. })
        ));
        assert!(get_ppmd_order_memory_size(&coder, &DecoderMemory::new(2048)).is_ok());
    }

    #[cfg(feature = "compress")]
    #[test]
    fn raw_lzma_accepts_optional_end_marker_and_defers_size_errors() {
        use std::io::Write;

        use lzma_rust2::{LzmaOptions, LzmaWriter};

        let data = b"scanner must receive content before a malformed ending".repeat(100);
        let options = LzmaOptions::with_preset(6);
        let mut properties = vec![options.get_props()];
        properties.extend_from_slice(&options.dict_size.to_le_bytes());
        let coder = coder(EncoderMethod::ID_LZMA, properties);
        for marker in [false, true] {
            let mut writer =
                LzmaWriter::new(Vec::new(), &options, false, marker, Some(data.len() as u64))
                    .unwrap();
            writer.write_all(&data).unwrap();
            let compressed = writer.finish().unwrap();
            let mut decoder = add_decoder(
                &compressed[..],
                data.len() as u64,
                &coder,
                &Password::empty(),
                &DecoderMemory::new(usize::MAX),
                1,
            )
            .unwrap();
            let mut output = Vec::new();
            decoder.read_to_end(&mut output).unwrap();
            assert_eq!(output, data);

            let declared_size = data.len() - 50;
            let mut decoder = add_decoder(
                &compressed[..],
                declared_size as u64,
                &coder,
                &Password::empty(),
                &DecoderMemory::new(usize::MAX),
                1,
            )
            .unwrap();
            let mut output = vec![0; declared_size];
            decoder.read_exact(&mut output).unwrap();
            assert_eq!(output, data[..declared_size]);
            assert!(decoder.read(&mut [0]).is_err());
        }
    }
}
