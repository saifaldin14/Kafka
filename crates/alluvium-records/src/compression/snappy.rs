//! snappy in the framing of snappy-java, Kafka's library: a 16-byte header, then blocks
//! of raw snappy, each after its compressed length as a big-endian `int`.
//!
//! What its `SnappyInputStream` does, and so does this:
//!
//! - input that doesn't start with the header, or is shorter than one, is one raw snappy
//!   block. Some clients send that;
//! - only the magic of the first header is looked at, never its version. A header may
//!   appear again between blocks, where streams were joined, and there the version counts;
//! - fewer than 4 bytes after the last block are ignored.
//!
//! The source is `org/xerial/snappy/SnappyInputStream.java` at 1.1.10.7, the version
//! Kafka 4.4.0 ships.

use alluvium_types::CompressionType;
use bytes::{Buf as _, BufMut as _, Bytes, BytesMut};
use snap::raw;

use super::Failure;
use crate::BuildError;

const MAGIC: [u8; 8] = [0x82, b'S', b'N', b'A', b'P', b'P', b'Y', 0];
/// The first four bytes of the magic, where a block's length would be.
const MAGIC_HEAD: i32 = i32::from_be_bytes([0x82, b'S', b'N', b'A']);
/// The magic, the version and the lowest version that can read it.
const HEADER_SIZE: usize = 16;
const VERSION: i32 = 1;
/// How much of the data snappy-java puts in a block.
const BLOCK_SIZE: usize = 32 * 1024;
/// More than any snappy block expands: its densest element is 3 bytes for 64.
const MAX_EXPANSION: usize = 22;

/// Why snappy data could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SnappyError {
    /// There is no input: even no data compresses to one byte.
    #[error("Cannot decompress empty stream")]
    Empty,
    /// A block's length is negative.
    #[error("chunkSize is too big or negative : {size}")]
    NegativeBlockSize {
        /// The length as written.
        size: i32,
    },
    /// The input ended inside a block.
    #[error("failed to read chunk")]
    Truncated,
    /// The input ended inside a second header.
    #[error("Insufficient header size in a concatenated block")]
    TruncatedHeader,
    /// A second header has a version this format never had.
    #[error(
        "Compressed with an incompatible codec version {version}. At least version {VERSION} is required"
    )]
    IncompatibleVersion {
        /// The version as written.
        version: i32,
    },
    /// A block declares more data than snappy can pack into its size. This is found
    /// before anything is allocated.
    #[error("a block of {compressed} bytes declares {declared} bytes of data")]
    ImpossibleSize {
        /// The block's compressed size.
        compressed: usize,
        /// The size it says it decompresses to.
        declared: usize,
    },
    /// A block isn't valid snappy.
    #[error("invalid snappy data")]
    InvalidData,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    Blocks,
    End,
}

/// Decompresses one block at a time into one buffer, which grows to the largest block.
pub(super) struct Decoder {
    input: Bytes,
    state: State,
    block: Vec<u8>,
    filled: usize,
}

impl Decoder {
    pub(super) fn new(input: Bytes) -> Decoder {
        Decoder {
            input,
            state: State::Start,
            block: Vec::new(),
            filled: 0,
        }
    }

    pub(super) fn chunk(&self) -> &[u8] {
        self.block.get(..self.filled).unwrap_or_default()
    }

    /// Decompresses the next block that holds data; false at the end. `budget` is how much
    /// more the caller accepts: a block that declares more fails before
    /// anything is allocated for it.
    pub(super) fn advance(&mut self, budget: u64) -> Result<bool, Failure<SnappyError>> {
        self.filled = 0;
        if self.state == State::Start {
            if self.input.is_empty() {
                return Err(SnappyError::Empty.into());
            }
            if self.input.len() < HEADER_SIZE || !self.input.starts_with(&MAGIC) {
                self.state = State::End;
                let block = std::mem::take(&mut self.input);
                self.decompress(&block, budget)?;
                return Ok(self.filled > 0);
            }
            self.input.advance(HEADER_SIZE);
            self.state = State::Blocks;
        }
        while self.state == State::Blocks && self.filled == 0 {
            self.next_block(budget)?;
        }
        Ok(self.filled > 0)
    }

    /// Reads a block, a repeated header, or the end.
    // Parity: org.xerial.snappy:snappy-java 1.1.10.7 SnappyInputStream.hasNextChunk
    fn next_block(&mut self, budget: u64) -> Result<(), Failure<SnappyError>> {
        let Ok(size) = self.input.try_get_i32() else {
            self.state = State::End;
            return Ok(());
        };
        if size == MAGIC_HEAD {
            return Ok(self.repeated_header()?);
        }
        let length = usize::try_from(size).map_err(|_| SnappyError::NegativeBlockSize { size })?;
        if length > self.input.len() {
            return Err(SnappyError::Truncated.into());
        }
        let block = self.input.split_to(length);
        self.decompress(&block, budget)
    }

    /// The rest of a header whose first four bytes were read as a length.
    fn repeated_header(&mut self) -> Result<(), SnappyError> {
        let magic_tail = self.input.try_get_u32();
        let version = self.input.try_get_i32();
        let compatible_version = self.input.try_get_i32();
        let (Ok(magic_tail), Ok(version), Ok(_)) = (magic_tail, version, compatible_version) else {
            return Err(SnappyError::TruncatedHeader);
        };
        if magic_tail.to_be_bytes().as_slice() != MAGIC.get(4..).unwrap_or_default() {
            self.state = State::End;
        } else if version < VERSION {
            return Err(SnappyError::IncompatibleVersion { version });
        }
        Ok(())
    }

    fn decompress(&mut self, block: &[u8], budget: u64) -> Result<(), Failure<SnappyError>> {
        // `snap` reads no bytes as no data; snappy's own library, as an error.
        if block.is_empty() {
            return Err(SnappyError::InvalidData.into());
        }
        let declared = raw::decompress_len(block).map_err(|_| SnappyError::InvalidData)?;
        if declared > block.len().saturating_mul(MAX_EXPANSION) {
            return Err(SnappyError::ImpossibleSize {
                compressed: block.len(),
                declared,
            }
            .into());
        }
        if u64::try_from(declared).map_or(true, |declared| declared > budget) {
            return Err(Failure::OverBudget);
        }
        if self.block.len() < declared {
            self.block.resize(declared, 0);
        }
        let out = self.block.get_mut(..declared).unwrap_or_default();
        self.filled = raw::Decoder::new()
            .decompress(block, out)
            .map_err(|_| SnappyError::InvalidData)?;
        Ok(())
    }
}

/// Appends `data` in snappy-java's framing, in blocks of its default size.
// Parity: clients/src/main/java/org/apache/kafka/common/compress/SnappyCompression.java@4.4.0 SnappyCompression.wrapForOutput
pub(super) fn compress(data: &[u8], out: &mut BytesMut) -> Result<(), BuildError> {
    out.put_slice(&MAGIC);
    out.put_i32(VERSION);
    out.put_i32(VERSION);
    let mut encoder = raw::Encoder::new();
    let mut compressed = vec![0; raw::max_compress_len(BLOCK_SIZE)];
    let failed = |reason| BuildError::CompressionFailed {
        codec: CompressionType::Snappy,
        reason,
    };
    for block in data.chunks(BLOCK_SIZE) {
        let length = encoder
            .compress(block, &mut compressed)
            .map_err(|_| failed("snappy failed"))?;
        let prefix = i32::try_from(length).map_err(|_| failed("a block is too large"))?;
        out.put_i32(prefix);
        out.put_slice(compressed.get(..length).unwrap_or_default());
    }
    Ok(())
}
