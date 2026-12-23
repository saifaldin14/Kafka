//! The four codecs: which one and at what level ([`Compression`]), compressing a batch's
//! records, and decompressing them a chunk at a time ([`Decompressor`]).
//!
//! The codec is chosen here and nowhere else, by `match`. Each codec's framing has its own
//! module, because Kafka's framings differ from the standard ones; the compression itself
//! is a library's (ADR-0023).
//!
//! Decompression never holds a batch's whole output (ADR-0024). gzip and zstd fill a
//! 16 KiB buffer. snappy and lz4 decompress a block at a time: 32 KiB and 64 KiB as Kafka
//! writes them, and never more than 22 times the block's compressed size or 4 MiB.
//!
//! Kafka counterpart: `clients/.../common/compress/` at 4.4.0.

mod gzip;
mod lz4;
mod snappy;
mod zstd;

use std::fmt;

use alluvium_types::CompressionType;
use bytes::{Bytes, BytesMut};

pub use gzip::GzipError;
pub use lz4::Lz4Error;
pub use snappy::SnappyError;
pub use zstd::ZstdError;

use crate::{BuildError, RECORD_BATCH_OVERHEAD};

/// A codec, and the level to compress at if it has levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compression {
    codec: CompressionType,
    /// Unused by codecs without levels.
    level: i32,
}

impl Compression {
    /// gzip at a level from 1, the fastest, to 9, the smallest, or -1 for zlib's default.
    ///
    /// # Errors
    /// [`BuildError::InvalidLevel`] for any other level.
    // Parity: clients/src/main/java/org/apache/kafka/common/compress/GzipCompression.java@4.4.0 GzipCompression.Builder.level
    pub fn gzip(level: i32) -> Result<Compression, BuildError> {
        let codec = CompressionType::Gzip;
        if !(1..=9).contains(&level) && level != gzip::DEFAULT_LEVEL {
            return Err(BuildError::InvalidLevel { codec, level });
        }
        Ok(Compression { codec, level })
    }

    /// zstd at a level from -131072, the fastest, to 22, the smallest.
    ///
    /// # Errors
    /// [`BuildError::InvalidLevel`] for any other level.
    // Parity: clients/src/main/java/org/apache/kafka/common/compress/ZstdCompression.java@4.4.0 ZstdCompression.Builder.level
    pub fn zstd(level: i32) -> Result<Compression, BuildError> {
        let codec = CompressionType::Zstd;
        if !(-131_072..=22).contains(&level) {
            return Err(BuildError::InvalidLevel { codec, level });
        }
        Ok(Compression { codec, level })
    }

    /// The codec.
    pub fn codec(self) -> CompressionType {
        self.codec
    }
}

/// The codec at Kafka's default level.
impl From<CompressionType> for Compression {
    fn from(codec: CompressionType) -> Compression {
        let level = match codec {
            CompressionType::Gzip => gzip::DEFAULT_LEVEL,
            CompressionType::Zstd => zstd::DEFAULT_LEVEL,
            CompressionType::None | CompressionType::Snappy | CompressionType::Lz4 => 0,
        };
        Compression { codec, level }
    }
}

/// `batch`, which is a header and encoded records, with the records compressed. The
/// header's bytes are kept as they are, for the caller to fill. Without a codec the batch
/// is returned untouched.
pub(crate) fn compress(compression: Compression, batch: BytesMut) -> Result<BytesMut, BuildError> {
    if compression.codec == CompressionType::None {
        return Ok(batch);
    }
    let (header, records) = batch
        .split_at_checked(RECORD_BATCH_OVERHEAD)
        .unwrap_or_default();
    // Most data at least halves; the buffer grows if this doesn't.
    let mut out = BytesMut::with_capacity(batch.len().div_ceil(2));
    out.extend_from_slice(header);
    match compression.codec {
        CompressionType::None => out.extend_from_slice(records),
        CompressionType::Gzip => gzip::compress(compression.level, records, &mut out)?,
        CompressionType::Snappy => snappy::compress(records, &mut out)?,
        CompressionType::Lz4 => lz4::compress(records, &mut out)?,
        CompressionType::Zstd => zstd::compress(compression.level, records, &mut out)?,
    }
    Ok(out)
}

/// How much compressed records may decompress to (ADR-0024). The default is Kafka's: no
/// practical limit on a record, and none on a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecompressionLimits {
    /// The largest record body accepted, checked against its declared length before
    /// anything is allocated for it: Kafka's `max.decompressed.message.bytes`.
    pub max_record_bytes: u32,
    /// The most data one batch may decompress to, which bounds the CPU it costs.
    /// `None`, Kafka's behavior, is no limit: `alluvium.max.decompressed.batch.bytes`.
    pub max_batch_bytes: Option<u64>,
}

impl Default for DecompressionLimits {
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/Records.java@4.4.0 Records.SOFT_MAX_ARRAY_LENGTH
    fn default() -> DecompressionLimits {
        DecompressionLimits {
            max_record_bytes: 2_147_483_639,
            max_batch_bytes: None,
        }
    }
}

/// Why compressed data could not be read, with the codec's own reason.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecompressionError {
    /// Invalid gzip.
    #[error("invalid gzip data: {0}")]
    Gzip(GzipError),
    /// Invalid snappy.
    #[error("invalid snappy data: {0}")]
    Snappy(SnappyError),
    /// Invalid lz4.
    #[error("invalid lz4 data: {0}")]
    Lz4(Lz4Error),
    /// Invalid zstd.
    #[error("invalid zstd data: {0}")]
    Zstd(ZstdError),
    /// The data decompresses to more than [`DecompressionLimits::max_batch_bytes`].
    #[error("the data decompresses to more than the limit of {max} bytes")]
    BatchTooLarge {
        /// The limit.
        max: u64,
    },
}

/// What one codec's decoder reports.
enum Failure<E> {
    /// The data is invalid.
    Invalid(E),
    /// The next piece declares more data than is left of the limit. Nothing was allocated
    /// or decompressed for it.
    OverBudget,
}

impl<E> From<E> for Failure<E> {
    fn from(error: E) -> Failure<E> {
        Failure::Invalid(error)
    }
}

impl<E> Failure<E> {
    /// The error to return, given the codec's variant and the limit.
    fn into_error(self, codec: fn(E) -> DecompressionError, max: u64) -> DecompressionError {
        match self {
            Failure::Invalid(error) => codec(error),
            Failure::OverBudget => DecompressionError::BatchTooLarge { max },
        }
    }
}

/// One codec's decoder. Each holds the chunk it decompressed last.
enum Decoder {
    /// No compression: the input is the only chunk.
    Stored {
        input: Bytes,
        is_read: bool,
    },
    Gzip(Box<gzip::Decoder>),
    Snappy(snappy::Decoder),
    Lz4(lz4::Decoder),
    Zstd(zstd::Decoder),
}

/// Decompresses data a chunk at a time, in memory that doesn't grow with its output.
///
/// The first error ends it: after an error, as after the end, there are no more chunks.
pub struct Decompressor {
    decoder: Decoder,
    /// Data decompressed so far.
    produced: u64,
    max_bytes: Option<u64>,
    is_finished: bool,
}

impl Decompressor {
    /// Decompresses `compressed`, which is read only as chunks are asked for. Only
    /// `limits.max_batch_bytes` applies here; the cap on records is the record iterator's.
    // Parity: clients/src/main/java/org/apache/kafka/common/compress/Compression.java@4.4.0 Compression.wrapForInput
    pub fn new(
        codec: CompressionType,
        compressed: Bytes,
        limits: &DecompressionLimits,
    ) -> Decompressor {
        let decoder = match codec {
            CompressionType::None => Decoder::Stored {
                input: compressed,
                is_read: false,
            },
            CompressionType::Gzip => Decoder::Gzip(Box::new(gzip::Decoder::new(compressed))),
            CompressionType::Snappy => Decoder::Snappy(snappy::Decoder::new(compressed)),
            CompressionType::Lz4 => Decoder::Lz4(lz4::Decoder::new(compressed)),
            CompressionType::Zstd => Decoder::Zstd(zstd::Decoder::new(compressed)),
        };
        Decompressor {
            decoder,
            produced: 0,
            max_bytes: limits.max_batch_bytes,
            is_finished: false,
        }
    }

    /// The next chunk, which is never empty, or `None` at the end.
    ///
    /// # Errors
    /// The codec's error, or [`DecompressionError::BatchTooLarge`].
    pub fn next_chunk(&mut self) -> Result<Option<&[u8]>, DecompressionError> {
        Ok(self.advance()?.then_some(self.chunk()))
    }

    /// The chunk that [`Decompressor::advance`] read last.
    pub(crate) fn chunk(&self) -> &[u8] {
        match &self.decoder {
            Decoder::Stored { input, is_read } if *is_read => input,
            Decoder::Stored { .. } => &[],
            Decoder::Gzip(decoder) => decoder.chunk(),
            Decoder::Snappy(decoder) => decoder.chunk(),
            Decoder::Lz4(decoder) => decoder.chunk(),
            Decoder::Zstd(decoder) => decoder.chunk(),
        }
    }

    /// Data decompressed so far, the current chunk included.
    pub(crate) fn produced(&self) -> u64 {
        self.produced
    }

    /// Reads the next chunk; false at the end.
    pub(crate) fn advance(&mut self) -> Result<bool, DecompressionError> {
        if self.is_finished {
            return Ok(false);
        }
        let more = self.advance_decoder();
        self.is_finished = !matches!(more, Ok(true));
        more
    }

    fn advance_decoder(&mut self) -> Result<bool, DecompressionError> {
        let max = self.max_bytes.unwrap_or(u64::MAX);
        let budget = max.saturating_sub(self.produced);
        let more = match &mut self.decoder {
            Decoder::Stored { input, is_read } => {
                !std::mem::replace(is_read, true) && !input.is_empty()
            }
            Decoder::Gzip(decoder) => decoder.advance().map_err(DecompressionError::Gzip)?,
            Decoder::Snappy(decoder) => decoder
                .advance(budget)
                .map_err(|failure| failure.into_error(DecompressionError::Snappy, max))?,
            Decoder::Lz4(decoder) => decoder.advance().map_err(DecompressionError::Lz4)?,
            Decoder::Zstd(decoder) => decoder
                .advance(budget)
                .map_err(|failure| failure.into_error(DecompressionError::Zstd, max))?,
        };
        if more {
            let size = u64::try_from(self.chunk().len()).unwrap_or(u64::MAX);
            if size > budget {
                return Err(DecompressionError::BatchTooLarge { max });
            }
            self.produced = self.produced.saturating_add(size);
        }
        Ok(more)
    }
}

/// The codec and progress, never data.
impl fmt::Debug for Decompressor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let codec = match self.decoder {
            Decoder::Stored { .. } => CompressionType::None,
            Decoder::Gzip(_) => CompressionType::Gzip,
            Decoder::Snappy(_) => CompressionType::Snappy,
            Decoder::Lz4(_) => CompressionType::Lz4,
            Decoder::Zstd(_) => CompressionType::Zstd,
        };
        f.debug_struct("Decompressor")
            .field("codec", &codec)
            .field("produced", &self.produced)
            .field("max_bytes", &self.max_bytes)
            .field("is_finished", &self.is_finished)
            .finish_non_exhaustive()
    }
}
