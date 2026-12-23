//! lz4 in the part of the LZ4 frame format that Kafka reads and writes: one frame of
//! independent blocks.
//!
//! What Kafka's `Lz4BlockInputStream` does, and so does this:
//!
//! - the declared content size is skipped, never trusted or checked;
//! - the content checksum is read but not verified;
//! - whatever follows the end mark is ignored.
//!
//! Kafka also has a mode for the wrong header checksum that old clients wrote with
//! message format v0. Format v0 isn't supported here (ADR-0007), so neither is that.
//!
//! Kafka counterpart: `clients/.../common/compress/Lz4BlockInputStream.java` and
//! `Lz4BlockOutputStream.java` at 4.4.0.

use alluvium_types::CompressionType;
use bytes::{Buf as _, BufMut as _, Bytes, BytesMut};
use lz4_flex::block;
use twox_hash::XxHash32;

use crate::BuildError;

const MAGIC: u32 = 0x184D_2204;
/// The bit of a block's size that says the block is stored, not compressed.
const STORED: u32 = 0x8000_0000;
const VERSION: u8 = 1;
/// What Kafka writes: version 1, independent blocks, no checksums and no content size.
const FLAGS: u8 = VERSION << 6 | 1 << 5;
/// What Kafka writes: blocks of at most 64 KiB, size code 4.
const BLOCK_DESCRIPTOR: u8 = 4 << 4;
const BLOCK_SIZE: usize = 64 * 1024;
/// More than any lz4 block expands: one more byte of match length is at most 255 bytes.
const MAX_EXPANSION: usize = 255;

/// Why lz4 data could not be read. The messages are Kafka's.
// Parity: clients/src/main/java/org/apache/kafka/common/compress/Lz4BlockInputStream.java@4.4.0 Lz4BlockInputStream
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Lz4Error {
    /// The input ended before the end mark.
    #[error("Stream ended prematurely")]
    Truncated,
    /// The input doesn't start with the frame's magic number.
    #[error("Stream unsupported (invalid magic bytes)")]
    BadMagic,
    /// A reserved bit of the header is set.
    #[error("{field} must be 0")]
    ReservedBits {
        /// Which bits, as Kafka names them.
        field: &'static str,
    },
    /// The blocks refer to the ones before them.
    #[error("Dependent block stream is unsupported")]
    DependentBlocks,
    /// The frame's version isn't 1.
    #[error("Version {version} is unsupported")]
    UnsupportedVersion {
        /// The version as written.
        version: u8,
    },
    /// The code for the largest block size isn't one the format defines.
    #[error("Block size value must be between 4 and 7")]
    BadBlockSizeCode,
    /// The header's checksum is wrong.
    #[error("Stream frame descriptor corrupted")]
    HeaderChecksum,
    /// A block is larger than the header allows.
    #[error("Block size {size} exceeded max: {max}")]
    BlockTooLarge {
        /// The block's size as written.
        size: usize,
        /// The largest the header allows.
        max: usize,
    },
    /// A block isn't valid lz4, or decompresses to more than the header allows.
    #[error("invalid lz4 block")]
    InvalidBlock,
    /// A block's checksum is wrong.
    #[error("Block checksum mismatch")]
    BlockChecksum,
}

/// The parts of the frame header that reading the blocks needs.
#[derive(Debug, Clone, Copy)]
struct Header {
    max_block_size: usize,
    has_block_checksums: bool,
    has_content_checksum: bool,
}

#[derive(Debug, Clone, Copy)]
enum State {
    Start,
    Blocks(Header),
    End,
}

/// Decompresses one block at a time. A stored block is a slice of the input.
pub(super) struct Decoder {
    input: Bytes,
    state: State,
    /// Where compressed blocks go. It never grows past the header's largest block.
    buffer: Vec<u8>,
    filled: usize,
    stored: Bytes,
}

impl Decoder {
    pub(super) fn new(input: Bytes) -> Decoder {
        Decoder {
            input,
            state: State::Start,
            buffer: Vec::new(),
            filled: 0,
            stored: Bytes::new(),
        }
    }

    pub(super) fn chunk(&self) -> &[u8] {
        if self.stored.is_empty() {
            self.buffer.get(..self.filled).unwrap_or_default()
        } else {
            &self.stored
        }
    }

    /// Decompresses the next block that holds data; false at the end.
    pub(super) fn advance(&mut self) -> Result<bool, Lz4Error> {
        self.filled = 0;
        self.stored = Bytes::new();
        loop {
            match self.state {
                State::Start => self.state = State::Blocks(read_header(&mut self.input)?),
                State::Blocks(header) => {
                    if !self.next_block(header)? {
                        self.state = State::End;
                    } else if !self.chunk().is_empty() {
                        return Ok(true);
                    }
                }
                State::End => return Ok(false),
            }
        }
    }

    /// Reads one block; false for the end mark.
    // Parity: clients/src/main/java/org/apache/kafka/common/compress/Lz4BlockInputStream.java@4.4.0 Lz4BlockInputStream.readBlock
    fn next_block(&mut self, header: Header) -> Result<bool, Lz4Error> {
        let prefix = read_u32(&mut self.input)?;
        let is_stored = prefix & STORED != 0;
        let size = usize::try_from(prefix & !STORED).unwrap_or(usize::MAX);
        if size == 0 {
            if header.has_content_checksum {
                read_u32(&mut self.input)?;
            }
            return Ok(false);
        }
        if size > header.max_block_size {
            return Err(Lz4Error::BlockTooLarge {
                size,
                max: header.max_block_size,
            });
        }
        if size > self.input.len() {
            return Err(Lz4Error::Truncated);
        }
        let block = self.input.split_to(size);
        // Kafka decompresses first too, so a block wrong in both ways is an invalid block.
        if !is_stored {
            let capacity = size
                .saturating_mul(MAX_EXPANSION)
                .min(header.max_block_size);
            if self.buffer.len() < capacity {
                self.buffer.resize(capacity, 0);
            }
            let out = self.buffer.get_mut(..capacity).unwrap_or_default();
            self.filled =
                block::decompress_into(&block, out).map_err(|_| Lz4Error::InvalidBlock)?;
        }
        if header.has_block_checksums && read_u32(&mut self.input)? != XxHash32::oneshot(0, &block)
        {
            return Err(Lz4Error::BlockChecksum);
        }
        if is_stored {
            self.stored = block;
        }
        Ok(true)
    }
}

fn read_u32(input: &mut Bytes) -> Result<u32, Lz4Error> {
    input.try_get_u32_le().map_err(|_| Lz4Error::Truncated)
}

/// The magic number and frame descriptor, in the order Kafka checks them.
// Parity: clients/src/main/java/org/apache/kafka/common/compress/Lz4BlockInputStream.java@4.4.0 Lz4BlockInputStream.readHeader
// Parity: clients/src/main/java/org/apache/kafka/common/compress/Lz4BlockOutputStream.java@4.4.0 FLG.validate, BD.validate
fn read_header(input: &mut Bytes) -> Result<Header, Lz4Error> {
    if input.len() < 6 {
        return Err(Lz4Error::Truncated);
    }
    if read_u32(input)? != MAGIC {
        return Err(Lz4Error::BadMagic);
    }
    let descriptor = input.clone();
    let byte = |input: &mut Bytes| input.try_get_u8().map_err(|_| Lz4Error::Truncated);
    let flags = byte(input)?;
    let bit = |shift: u32| flags.wrapping_shr(shift) & 1 == 1;
    if flags & 0b11 != 0 {
        return Err(Lz4Error::ReservedBits {
            field: "Reserved bits",
        });
    }
    if !bit(5) {
        return Err(Lz4Error::DependentBlocks);
    }
    let version = flags.wrapping_shr(6);
    if version != VERSION {
        return Err(Lz4Error::UnsupportedVersion { version });
    }
    let block_descriptor = byte(input)?;
    if block_descriptor & 0x0f != 0 {
        return Err(Lz4Error::ReservedBits {
            field: "Reserved2 field",
        });
    }
    let max_block_size = match block_descriptor.wrapping_shr(4) & 0b111 {
        4 => 64 * 1024,
        5 => 256 * 1024,
        6 => 1024 * 1024,
        7 => 4 * 1024 * 1024,
        _ => return Err(Lz4Error::BadBlockSizeCode),
    };
    if block_descriptor & 0x80 != 0 {
        return Err(Lz4Error::ReservedBits {
            field: "Reserved3 field",
        });
    }
    if bit(3) {
        input.try_get_u64_le().map_err(|_| Lz4Error::Truncated)?;
    }
    let size = descriptor.len().saturating_sub(input.len());
    let expected = header_checksum(descriptor.get(..size).unwrap_or_default());
    if byte(input)? != expected {
        return Err(Lz4Error::HeaderChecksum);
    }
    Ok(Header {
        max_block_size,
        has_block_checksums: bit(4),
        has_content_checksum: bit(2),
    })
}

/// The second byte of the descriptor's hash.
fn header_checksum(descriptor: &[u8]) -> u8 {
    let [_, second, ..] = XxHash32::oneshot(0, descriptor).to_le_bytes();
    second
}

/// Appends `data` as the frame Kafka writes.
// Parity: clients/src/main/java/org/apache/kafka/common/compress/Lz4BlockOutputStream.java@4.4.0 Lz4BlockOutputStream
pub(super) fn compress(data: &[u8], out: &mut BytesMut) -> Result<(), BuildError> {
    let failed = |reason| BuildError::CompressionFailed {
        codec: CompressionType::Lz4,
        reason,
    };
    let descriptor = [FLAGS, BLOCK_DESCRIPTOR];
    out.put_u32_le(MAGIC);
    out.put_slice(&descriptor);
    out.put_u8(header_checksum(&descriptor));
    let mut compressed = vec![0; block::get_maximum_output_size(BLOCK_SIZE)];
    for block in data.chunks(BLOCK_SIZE) {
        let length =
            block::compress_into(block, &mut compressed).map_err(|_| failed("lz4 failed"))?;
        // A block that doesn't shrink is stored as it is.
        let (bytes, flag) = match compressed.get(..length) {
            Some(compressed) if length < block.len() => (compressed, 0),
            _ => (block, STORED),
        };
        let size = u32::try_from(bytes.len()).map_err(|_| failed("a block is too large"))?;
        out.put_u32_le(size | flag);
        out.put_slice(bytes);
    }
    out.put_u32_le(0); // The end mark.
    Ok(())
}
