//! Reads records from a compressed batch's data as it decompresses, holding one chunk of
//! it and, for whole records, the record being read.
//!
//! Kafka reads these batches through an `InputStream`, and its two iterators check
//! different things there. The full one reads a record's body into a buffer of its
//! declared length and parses that. The partial one parses the stream itself, and never
//! compares what it read with the declared length. So a record whose length is wrong can
//! pass the partial iterator, in Kafka and here, and fail the full one. A broker validates
//! an append with the partial iterator, so refusing such a batch would refuse a produce
//! request Kafka accepts.
//!
//! Kafka counterpart: `DefaultRecord.readFrom(InputStream)` and `readPartiallyFrom`, in
//! `clients/.../common/record/internal/DefaultRecord.java` at 4.4.0.

use std::fmt;

use alluvium_protocol::{DecodeError, DecodeErrorKind, Reader};
use bytes::Bytes;

use crate::compression::Decompressor;
use crate::record::{BatchBase, PartialRecord, Payload, Record, RecordStart, SkippedPayload};
use crate::{DecompressionError, RecordError};

/// The most reserved for a record before any of its bytes have arrived.
const INITIAL_CAPACITY: usize = 16 * 1024;

/// A batch's records as they decompress.
pub(crate) struct RecordStream {
    decompressor: Decompressor,
    /// How much of the decompressor's chunk was used.
    used: usize,
    max_record_bytes: u32,
    base: BatchBase,
}

/// Why a varint could not be read.
enum VarintError {
    /// The stream ended inside it, or it is too long. Kafka can't tell these apart: at the
    /// end its stream reads -1, which looks like one more continuation byte.
    Malformed(DecodeErrorKind),
    Record(RecordError),
}

impl From<RecordError> for VarintError {
    fn from(error: RecordError) -> VarintError {
        VarintError::Record(error)
    }
}

impl RecordStream {
    pub(crate) fn new(
        decompressor: Decompressor,
        max_record_bytes: u32,
        base: BatchBase,
    ) -> RecordStream {
        RecordStream {
            decompressor,
            used: 0,
            max_record_bytes,
            base,
        }
    }

    /// Data decompressed and not used yet, reading a chunk if there is none; empty at the
    /// end.
    fn fill(&mut self) -> Result<&[u8], RecordError> {
        if self.used >= self.decompressor.chunk().len() {
            self.used = 0;
            let more = self.decompressor.advance();
            if !more.map_err(|error| self.failed(error))? {
                return Ok(&[]);
            }
        }
        Ok(self
            .decompressor
            .chunk()
            .get(self.used..)
            .unwrap_or_default())
    }

    fn failed(&self, error: DecompressionError) -> RecordError {
        RecordError::Decompression {
            base_offset: self.base.offset,
            error,
        }
    }

    /// Whether every byte was used. It may have to decompress more, and so may fail.
    pub(crate) fn is_at_end(&mut self) -> Result<bool, RecordError> {
        Ok(self.fill()?.is_empty())
    }

    fn read_byte(&mut self) -> Result<Option<u8>, RecordError> {
        let byte = self.fill()?.first().copied();
        self.used = self.used.saturating_add(usize::from(byte.is_some()));
        Ok(byte)
    }

    /// Up to `max_bytes` groups of 7 bits, least significant first. Bits past the 64th
    /// are dropped, as they are in Kafka.
    // Parity: clients/src/main/java/org/apache/kafka/common/utils/internals/ByteUtils.java@4.4.0 ByteUtils.readUnsignedVarint(InputStream), ByteUtils.readVarlong(InputStream)
    fn read_groups(
        &mut self,
        max_bytes: u32,
        too_long: DecodeErrorKind,
    ) -> Result<u64, VarintError> {
        let mut value = 0_u64;
        for index in 0..max_bytes {
            let Some(byte) = self.read_byte()? else {
                return Err(VarintError::Malformed(DecodeErrorKind::Truncated {
                    needed: 1,
                    remaining: 0,
                }));
            };
            let group = u64::from(byte & 0x7f);
            value |= group.wrapping_shl(index.saturating_mul(7));
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(VarintError::Malformed(too_long))
    }

    fn read_varint(&mut self) -> Result<i32, VarintError> {
        let raw = self.read_groups(5, DecodeErrorKind::VarintTooLong)?;
        // Bits above the 32nd are dropped, as in Kafka.
        let [a, b, c, d, ..] = raw.to_le_bytes();
        let raw = u32::from_le_bytes([a, b, c, d]);
        Ok(raw.wrapping_shr(1).cast_signed() ^ (raw & 1).cast_signed().wrapping_neg())
    }

    fn read_varlong(&mut self) -> Result<i64, VarintError> {
        let raw = self.read_groups(10, DecodeErrorKind::VarlongTooLong)?;
        Ok(raw.wrapping_shr(1).cast_signed() ^ (raw & 1).cast_signed().wrapping_neg())
    }

    /// A malformed varint inside a record.
    fn structure(&self, error: VarintError) -> RecordError {
        match error {
            VarintError::Record(error) => error,
            VarintError::Malformed(kind) => RecordError::RecordStructure(DecodeError {
                offset: usize::try_from(self.decompressor.produced()).unwrap_or(usize::MAX),
                field_path: Vec::new(),
                kind,
            }),
        }
    }

    /// A record's length, checked against the cap before anything is done with it.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.readFrom(InputStream), DefaultRecord.readPartiallyFrom(InputStream)
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.StreamRecordIterator.readNext
    fn read_size(&mut self) -> Result<i32, RecordError> {
        let size = self.read_varint().map_err(|error| match error {
            VarintError::Record(error) => error,
            VarintError::Malformed(_) => RecordError::PrematureEnd,
        })?;
        let unsigned = u32::try_from(size).map_err(|_| RecordError::NegativeRecordSize { size })?;
        if unsigned > self.max_record_bytes {
            return Err(RecordError::RecordTooLarge {
                size,
                max: self.max_record_bytes,
            });
        }
        Ok(size)
    }

    /// The next record, with its key, value and headers in a buffer of their own.
    pub(crate) fn read_record(&mut self) -> Result<Record, RecordError> {
        let size = self.read_size()?;
        let length = usize::try_from(size).map_err(|_| RecordError::NegativeRecordSize { size })?;
        // It grows as data arrives, so a false length costs nothing.
        let mut body = Vec::with_capacity(length.min(INITIAL_CAPACITY));
        while body.len() < length {
            let wanted = length.saturating_sub(body.len());
            let available = self.fill()?;
            let part = available.get(..wanted).unwrap_or(available);
            if part.is_empty() {
                return Err(RecordError::RecordPayloadEnded { size });
            }
            body.extend_from_slice(part);
            let read = part.len();
            self.used = self.used.saturating_add(read);
        }
        let mut reader = Reader::new(Bytes::from(body));
        Record::read_body(&mut reader, size, &self.base, Payload::read)
    }

    /// The next record's position and timestamp, passing over the rest.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.readPartiallyFrom
    pub(crate) fn read_partial_record(&mut self) -> Result<PartialRecord, RecordError> {
        let size = self.read_size()?;
        let attributes = match self.read_byte()? {
            Some(byte) => byte.cast_signed(),
            // Kafka reads -1 here, and fails at the next field with the same error.
            None => {
                return Err(
                    self.structure(VarintError::Malformed(DecodeErrorKind::Truncated {
                        needed: 1,
                        remaining: 0,
                    })),
                );
            }
        };
        let timestamp_delta = self.read_varlong().map_err(|error| self.structure(error))?;
        let offset_delta = self.read_varint().map_err(|error| self.structure(error))?;
        let has_key = self.skip_nullable()?;
        self.skip_nullable()?;
        let count = self.read_varint().map_err(|error| self.structure(error))?;
        // Unlike the full iterator, no comparison with the bytes left: a stream has no
        // such number. A false count ends with the stream.
        let count = u32::try_from(count).map_err(|_| RecordError::NegativeHeaderCount { count })?;
        for _ in 0..count {
            let size = self.read_varint().map_err(|error| self.structure(error))?;
            if size < 0 {
                return Err(RecordError::NegativeHeaderKeySize { size });
            }
            self.skip(size)?;
            self.skip_nullable()?;
        }
        let start = RecordStart {
            attributes,
            timestamp_delta,
            offset_delta,
        };
        Ok(Record::from_parts(
            size,
            start,
            &self.base,
            SkippedPayload::new(has_key),
        ))
    }

    /// Passes over a length and that many bytes, and says whether it wasn't null.
    fn skip_nullable(&mut self) -> Result<bool, RecordError> {
        let length = self.read_varint().map_err(|error| self.structure(error))?;
        self.skip(length)?;
        Ok(length >= 0)
    }

    /// Passes over `length` bytes; none if it is negative.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.skipBytes
    fn skip(&mut self, length: i32) -> Result<(), RecordError> {
        let mut left = usize::try_from(length).unwrap_or(0);
        while left > 0 {
            let passed = self.fill()?.len().min(left);
            if passed == 0 {
                return Err(RecordError::SkipPastEnd { remaining: left });
            }
            self.used = self.used.saturating_add(passed);
            left = left.saturating_sub(passed);
        }
        Ok(())
    }
}

impl fmt::Debug for RecordStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordStream")
            .field("decompressor", &self.decompressor)
            .field("max_record_bytes", &self.max_record_bytes)
            .finish_non_exhaustive()
    }
}
