use std::io::{self, Read};

use zstd::{
    stream::raw::{Decoder, InBuffer, Operation, OutBuffer},
    zstd_safe::DParameter,
};

use crate::Error;

/// The longest zstd frame header: magic number, frame header descriptor, window descriptor,
/// dictionary ID and frame content size.
const FRAME_HEADER_MAX: usize = 18;
/// The magic number of a zstd frame.
const FRAME_MAGIC: u32 = 0xFD2F_B528;
/// The magic number of a zstd v0.1 frame.
const LEGACY_V01_MAGIC: u32 = 0xFD2F_B51E;
/// The magic numbers of zstd v0.2 to v0.7 frames.
const LEGACY_MAGICS: std::ops::RangeInclusive<u32> = 0xFD2F_B522..=0xFD2F_B527;
/// The largest window log of zstd.
const WINDOW_LOG_MAX: u32 = if cfg!(target_pointer_width = "64") {
    31
} else {
    30
};

/// A zstd decoder that checks the window of each frame against a limit before it decodes the
/// frame.
pub struct ZstdReader<R> {
    inner: R,
    decoder: Decoder<'static>,
    buf: Vec<u8>,
    start: usize,
    end: usize,
    eof: bool,
    /// The next input byte starts a frame.
    frame_start: bool,
    /// The largest window of a frame in KiB.
    max_window_kb: Option<usize>,
}

impl<R: Read> ZstdReader<R> {
    /// Creates a reader. Without `max_window_kb` the decoder applies its default window limit.
    pub fn new(inner: R, max_window_kb: Option<usize>) -> io::Result<Self> {
        let mut decoder = Decoder::new()?;
        if max_window_kb.is_some() {
            decoder.set_parameter(DParameter::WindowLogMax(WINDOW_LOG_MAX))?;
        }
        Ok(Self {
            inner,
            decoder,
            buf: vec![0; zstd::zstd_safe::DCtx::in_size().max(FRAME_HEADER_MAX)],
            start: 0,
            end: 0,
            eof: false,
            frame_start: true,
            max_window_kb,
        })
    }

    /// Reads until the buffer holds `min` bytes or the input ends.
    fn fill(&mut self, min: usize) -> io::Result<()> {
        if self.end - self.start >= min {
            return Ok(());
        }
        self.buf.copy_within(self.start..self.end, 0);
        self.end -= self.start;
        self.start = 0;
        while self.end < min && !self.eof {
            match self.inner.read(&mut self.buf[self.end..]) {
                Ok(0) => self.eof = true,
                Ok(n) => self.end += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn check_window(&self) -> io::Result<()> {
        let Some(max_window_kb) = self.max_window_kb else {
            return Ok(());
        };
        let header = &self.buf[self.start..self.end];
        if is_legacy_frame(header) {
            return Err(io::Error::other(Error::unsupported(
                "zstd frame of v0.7 or older under a memory limit",
            )));
        }
        let window = frame_window(header);
        if window > (max_window_kb as u64).saturating_mul(1024) {
            return Err(io::Error::other(Error::MaxMemLimited {
                max_kb: max_window_kb,
                actaul_kb: usize::try_from(window.div_ceil(1024)).unwrap_or(usize::MAX),
            }));
        }
        Ok(())
    }
}

impl<R: Read> Read for ZstdReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.frame_start {
                self.fill(FRAME_HEADER_MAX)?;
                if self.start == self.end {
                    return Ok(0);
                }
                self.check_window()?;
                self.frame_start = false;
            }
            if self.start == self.end {
                self.fill(1)?;
            }
            let mut input = InBuffer::around(&self.buf[self.start..self.end]);
            let mut output = OutBuffer::around(&mut *out);
            let hint = self.decoder.run(&mut input, &mut output)?;
            self.start += input.pos();
            let written = output.pos();
            if hint == 0 {
                self.frame_start = true;
            }
            if written > 0 {
                return Ok(written);
            }
            if hint != 0 && self.start == self.end && self.eof {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete zstd frame",
                ));
            }
        }
    }
}

/// Returns true when `header` starts a frame of zstd v0.7 or older. Such a frame declares its
/// window in another format.
fn is_legacy_frame(header: &[u8]) -> bool {
    let Some(&[m0, m1, m2, m3]) = header.get(..4) else {
        return false;
    };
    let magic = u32::from_le_bytes([m0, m1, m2, m3]);
    magic == LEGACY_V01_MAGIC || LEGACY_MAGICS.contains(&magic)
}

/// Returns the window size in bytes the frame at the start of `header` declares. A skippable
/// frame and an incomplete or invalid header declare no window, and the decoder rejects an
/// invalid header.
fn frame_window(header: &[u8]) -> u64 {
    let Some(&[m0, m1, m2, m3, descriptor]) = header.get(..5) else {
        return 0;
    };
    if u32::from_le_bytes([m0, m1, m2, m3]) != FRAME_MAGIC {
        return 0;
    }
    let single_segment = descriptor & 0x20 != 0;
    let mut pos = 5;
    let mut window = 0;
    if !single_segment {
        let Some(&window_descriptor) = header.get(pos) else {
            return 0;
        };
        let base = 1u64 << (10 + (window_descriptor >> 3));
        window = base + (base / 8) * u64::from(window_descriptor & 0x07);
        pos += 1;
    }
    pos += [0, 1, 2, 4][usize::from(descriptor & 0x03)];
    let content_size_len = match descriptor >> 6 {
        0 if single_segment => 1,
        0 => 0,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    if single_segment {
        let Some(bytes) = header.get(pos..pos + content_size_len) else {
            return 0;
        };
        let mut value = [0u8; 8];
        value[..content_size_len].copy_from_slice(bytes);
        window = u64::from_le_bytes(value);
        if content_size_len == 2 {
            window += 256;
        }
    }
    window
}
