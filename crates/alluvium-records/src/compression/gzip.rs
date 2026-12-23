//! gzip: RFC 1952 members, read as the JDK's `GZIPInputStream` reads them and written as
//! its `GZIPOutputStream` writes them. Kafka uses both unchanged. The deflate data and
//! the CRC-32 are flate2's (ADR-0023).
//!
//! What `GZIPInputStream` does beyond the RFC, and so does this:
//!
//! - members may follow one another, and their data is joined;
//! - whatever follows the last member is ignored, unless it starts with a complete, valid
//!   member header. A header cut short is ignored too.
//!
//! The JDK's source is `java/util/zip/GZIPInputStream.java`; Kafka's image runs JDK 25.

use alluvium_types::CompressionType;
use bytes::{Buf as _, BufMut as _, Bytes, BytesMut};
use flate2::{Compress, Crc, Decompress, FlushCompress, FlushDecompress, Status};

use crate::BuildError;

/// Kafka's output buffer for gzip.
// Parity: clients/src/main/java/org/apache/kafka/common/compress/GzipCompression.java@4.4.0 GzipCompression.decompressionOutputSize
const CHUNK_SIZE: usize = 16 * 1024;

const MAGIC: u16 = 0x8b1f;
const DEFLATE: u8 = 8;
const FLAG_HEADER_CRC: u8 = 2;
const FLAG_EXTRA: u8 = 4;
const FLAG_NAME: u8 = 8;
const FLAG_COMMENT: u8 = 16;

/// The level that stands for zlib's default.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/CompressionType.java@4.4.0 CompressionType.GZIP
pub(super) const DEFAULT_LEVEL: i32 = -1;
/// What zlib's default is.
const ZLIB_DEFAULT_LEVEL: u32 = 6;

/// Why gzip data could not be read. The messages are the JDK's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GzipError {
    /// The first two bytes aren't gzip's magic number.
    #[error("Not in GZIP format")]
    BadMagic,
    /// The header names a method other than deflate.
    #[error("Unsupported compression method")]
    UnsupportedMethod,
    /// The header has a CRC, and it is wrong.
    #[error("Corrupt GZIP header")]
    HeaderChecksum,
    /// The deflate data is invalid.
    #[error("invalid deflate data")]
    InvalidData,
    /// The data doesn't have the CRC-32 or length its trailer says.
    #[error("Corrupt GZIP trailer")]
    Trailer,
    /// The input ended inside a member.
    #[error("Unexpected end of ZLIB input stream")]
    Truncated,
}

/// What comes next in the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    FirstHeader,
    Data,
    Trailer,
    End,
}

/// Decompresses into one buffer of [`CHUNK_SIZE`].
pub(super) struct Decoder {
    input: Bytes,
    inflate: Decompress,
    crc: Crc,
    state: State,
    buffer: Vec<u8>,
    filled: usize,
}

impl Decoder {
    pub(super) fn new(input: Bytes) -> Decoder {
        Decoder {
            input,
            inflate: Decompress::new(false),
            crc: Crc::new(),
            state: State::FirstHeader,
            buffer: vec![0; CHUNK_SIZE],
            filled: 0,
        }
    }

    pub(super) fn chunk(&self) -> &[u8] {
        self.buffer.get(..self.filled).unwrap_or_default()
    }

    /// Decompresses the next chunk, which isn't empty; false at the end.
    pub(super) fn advance(&mut self) -> Result<bool, GzipError> {
        self.filled = 0;
        loop {
            match self.state {
                State::FirstHeader => {
                    let header = header_size(&self.input)?;
                    self.input.advance(header);
                    self.state = State::Data;
                }
                State::Data => {
                    if self.inflate()? {
                        return Ok(true);
                    }
                }
                State::Trailer => self.finish_member()?,
                State::End => return Ok(false),
            }
        }
    }

    /// Fills the buffer with what it can; false if the member ended without any more.
    fn inflate(&mut self) -> Result<bool, GzipError> {
        let (read_before, written_before) = (self.inflate.total_in(), self.inflate.total_out());
        let status = self
            .inflate
            .decompress(&self.input, &mut self.buffer, FlushDecompress::None)
            .map_err(|_| GzipError::InvalidData)?;
        // Neither delta can exceed its buffer.
        let delta = |after: u64, before: u64| {
            usize::try_from(after.saturating_sub(before)).unwrap_or(usize::MAX)
        };
        let read = delta(self.inflate.total_in(), read_before);
        self.filled = delta(self.inflate.total_out(), written_before);
        self.input.advance(read.min(self.input.len()));
        if status == Status::StreamEnd {
            self.state = State::Trailer;
        } else if read == 0 && self.filled == 0 {
            return Err(GzipError::Truncated);
        }
        self.crc
            .update(self.buffer.get(..self.filled).unwrap_or_default());
        Ok(self.filled > 0)
    }

    /// Checks the trailer, then looks for another member.
    fn finish_member(&mut self) -> Result<(), GzipError> {
        let mut u32_le = || {
            self.input
                .try_get_u32_le()
                .map_err(|_| GzipError::Truncated)
        };
        let (crc, length) = (u32_le()?, u32_le()?);
        // The length is modulo 2^32.
        let written = self.inflate.total_out() & u64::from(u32::MAX);
        if crc != self.crc.sum() || u64::from(length) != written {
            return Err(GzipError::Trailer);
        }
        match header_size(&self.input) {
            Ok(header) => {
                self.input.advance(header);
                self.inflate.reset(false);
                self.crc.reset();
                self.state = State::Data;
            }
            // Not another member, so not part of the data.
            Err(_) => self.state = State::End,
        }
        Ok(())
    }
}

/// The size of the member header at the front of `input`.
fn header_size(input: &[u8]) -> Result<usize, GzipError> {
    let mut rest = input;
    let truncated = |_| GzipError::Truncated;
    if rest.try_get_u16_le().map_err(truncated)? != MAGIC {
        return Err(GzipError::BadMagic);
    }
    if rest.try_get_u8().map_err(truncated)? != DEFLATE {
        return Err(GzipError::UnsupportedMethod);
    }
    let flags = rest.try_get_u8().map_err(truncated)?;
    let skip = |rest: &mut &[u8], count: usize| {
        *rest = rest.get(count..).ok_or(GzipError::Truncated)?;
        Ok(())
    };
    skip(&mut rest, 6)?; // The modification time, extra flags and operating system.
    if flags & FLAG_EXTRA != 0 {
        let extra = rest.try_get_u16_le().map_err(truncated)?;
        skip(&mut rest, usize::from(extra))?;
    }
    for text in [FLAG_NAME, FLAG_COMMENT] {
        if flags & text != 0 {
            let end = rest.iter().position(|&byte| byte == 0);
            skip(
                &mut rest,
                end.ok_or(GzipError::Truncated)?.saturating_add(1),
            )?;
        }
    }
    let size = |rest: &[u8]| input.len().saturating_sub(rest.len());
    if flags & FLAG_HEADER_CRC != 0 {
        let mut crc = Crc::new();
        crc.update(input.get(..size(rest)).unwrap_or_default());
        // The low half of the CRC-32 of everything before it.
        let stored = u32::from(rest.try_get_u16_le().map_err(truncated)?);
        if stored != crc.sum() & u32::from(u16::MAX) {
            return Err(GzipError::HeaderChecksum);
        }
    }
    Ok(size(rest))
}

/// Appends `data` as one gzip member.
// Parity: clients/src/main/java/org/apache/kafka/common/compress/GzipOutputStream.java@4.4.0 GzipOutputStream
pub(super) fn compress(level: i32, data: &[u8], out: &mut BytesMut) -> Result<(), BuildError> {
    let failed = |reason| BuildError::CompressionFailed {
        codec: CompressionType::Gzip,
        reason,
    };
    out.put_u16_le(MAGIC);
    out.put_u8(DEFLATE);
    // As the JDK writes it: no flags, time or extra flags, and an unknown system.
    out.put_slice(&[0, 0, 0, 0, 0, 0, 0xff]);

    let level = u32::try_from(level).unwrap_or(ZLIB_DEFAULT_LEVEL);
    let mut deflate = Compress::new(flate2::Compression::new(level), false);
    let mut buffer = vec![0; CHUNK_SIZE];
    loop {
        let read = usize::try_from(deflate.total_in()).unwrap_or(usize::MAX);
        let before = deflate.total_out();
        let status = deflate
            .compress(
                data.get(read..).unwrap_or_default(),
                &mut buffer,
                FlushCompress::Finish,
            )
            .map_err(|_| failed("deflate failed"))?;
        let written = usize::try_from(deflate.total_out().saturating_sub(before));
        let written = written.unwrap_or(usize::MAX);
        out.put_slice(buffer.get(..written).unwrap_or_default());
        match status {
            Status::StreamEnd => break,
            _ if written == 0 => return Err(failed("deflate made no progress")),
            _ => {}
        }
    }
    let mut crc = Crc::new();
    crc.update(data);
    out.put_u32_le(crc.sum());
    out.put_u32_le(crc.amount());
    Ok(())
}
