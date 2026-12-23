//! Record errors and their Kafka response codes, and the errors of building a batch.

use crate::DecompressionError;
use alluvium_protocol::{DecodeError, ErrorCode};
use alluvium_types::{CompressionType, IdError, Offset, OffsetError, TimeError};

/// Why a batch could not be interpreted. No record payloads are retained.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    /// The declared size is below even the smallest legacy record's overhead.
    #[error(
        "Record size {size} is less than the minimum record overhead ({})",
        crate::framing::MIN_RECORD_SIZE
    )]
    RecordSizeTooSmall {
        /// Signed size from the wire.
        size: i32,
    },
    /// The declared size exceeds the caller's bound.
    #[error("Record size {size} exceeds the largest allowable message size ({max}).")]
    RecordSizeTooLarge {
        /// Signed size from the wire.
        size: i32,
        /// Configured maximum, not including the log prefix.
        max: u32,
    },
    /// No Kafka record format has this magic byte.
    #[error("Invalid magic found in record: {magic}")]
    InvalidMagic {
        /// Magic as a signed byte.
        magic: i8,
    },
    /// A complete legacy batch was passed to the v2-only record decoder (KIP-724).
    #[error(
        "record batch at base offset {base_offset} has unsupported magic {magic}; expected magic 2"
    )]
    UnsupportedMagic {
        /// Recognized legacy format (0 or 1).
        magic: i8,
        /// The common prefix's signed offset, before any record interpretation.
        base_offset: i64,
    },
    /// Not enough bytes for all the fields in the v2 header.
    #[error(
        "record batch header requires {} bytes, got {size}",
        crate::RECORD_BATCH_OVERHEAD
    )]
    ShortHeader {
        /// Bytes actually available.
        size: usize,
    },
    /// The complete v2 frame is smaller than its fixed header.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.ensureValid
    #[error(
        "Record batch is corrupt (the size {size} is smaller than the minimum allowed overhead {})",
        crate::RECORD_BATCH_OVERHEAD
    )]
    BatchTooSmall {
        /// Total batch size, including the log prefix.
        size: usize,
    },
    /// The stored CRC isn't the CRC of the batch's bytes.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.ensureValid
    #[error("Record is corrupt (stored crc = {stored}, computed crc = {computed})")]
    CorruptRecord {
        /// The batch's base offset as written; the CRC doesn't cover it.
        base_offset: i64,
        /// The CRC field.
        stored: u32,
        /// The CRC of the bytes after it.
        computed: u32,
    },
    /// Attribute bits 0–2 name no codec (ids 5 to 7).
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/CompressionType.java@4.4.0 CompressionType.forId
    #[error("Unknown compression type id: {id}")]
    UnknownCompressionCodec {
        /// The id from attribute bits 0–2.
        id: i8,
    },
    /// The required base offset was not representable as an `Offset`.
    #[error("invalid record batch base offset: {0}")]
    BaseOffset(#[from] OffsetError),
    /// The last or next offset, derived from the base offset, is outside `[0, i64::MAX]`.
    /// Kafka computes these with wrapping `long` arithmetic and has no such error.
    #[error("record batch offset out of range: {0}")]
    OffsetOverflow(OffsetError),
    /// The header declares a negative number of records.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.RecordIterator
    #[error("Found invalid record count {count} in magic v{magic} batch")]
    InvalidRecordCount {
        /// The count as written.
        count: i32,
        /// The batch's magic byte, which Kafka's message names.
        magic: i8,
    },
    /// A producer/leader field was neither a valid ID/epoch/sequence nor its sentinel.
    #[error("invalid record batch field: {0}")]
    Identifier(#[from] IdError),
    /// A timestamp field was negative but not Kafka's `NO_TIMESTAMP` (-1).
    #[error("invalid record batch timestamp: {0}")]
    Timestamp(#[from] TimeError),
    /// The batch's compressed records could not be decompressed.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.StreamRecordIterator
    #[error("failed to decompress the records of the batch at base offset {base_offset}")]
    Decompression {
        /// The batch's base offset, as written.
        base_offset: i64,
        /// The codec's reason.
        #[source]
        error: DecompressionError,
    },
    /// A record in a compressed batch declares more than
    /// [`DecompressionLimits::max_record_bytes`](crate::DecompressionLimits::max_record_bytes).
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.readFrom(InputStream)
    #[error("Invalid record size: {size} exceeds the configured maximum record size of {max}.")]
    RecordTooLarge {
        /// The length as written.
        size: i32,
        /// The limit.
        max: u32,
    },
    /// A compressed batch's data ended inside a record.
    #[error(
        "Invalid record size: expected {size} bytes in record payload, but the record payload reached EOF."
    )]
    RecordPayloadEnded {
        /// The length as written.
        size: i32,
    },
    /// A compressed batch's data ended inside a field that was being passed over.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.skipBytes
    #[error("Reached end of input stream before skipping all bytes. Remaining bytes:{remaining}")]
    SkipPastEnd {
        /// The field's bytes that were missing.
        remaining: usize,
    },
    /// The batch ended before a record's length did, so it holds fewer records than it
    /// declares.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.uncompressedIterator
    #[error("Incorrect declared batch size, premature EOF reached")]
    PrematureEnd,
    /// Bytes follow the last record the batch declares.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.RecordIterator
    #[error("Incorrect declared batch size, records still remaining in file")]
    RecordsRemaining,
    /// A record's length is a varint of more than 5 bytes.
    #[error("invalid record length")]
    RecordLengthTooLong(#[source] DecodeError),
    /// A record's length is negative.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.readFrom
    #[error("Invalid record size: {size} is negative.")]
    NegativeRecordSize {
        /// The length as written.
        size: i32,
    },
    /// A record's length is more than the bytes left in the batch.
    #[error(
        "Invalid record size: expected {size} bytes in record payload, but instead the buffer has only {remaining} remaining bytes."
    )]
    RecordTruncated {
        /// The length as written.
        size: i32,
        /// The bytes left after the length.
        remaining: usize,
    },
    /// A record's fields take more or fewer bytes than its length says.
    #[error(
        "Invalid record size: expected to read {size} bytes in record payload, but instead read {read}"
    )]
    RecordSizeMismatch {
        /// The length as written.
        size: i32,
        /// The bytes its fields took.
        read: usize,
    },
    /// A record field runs past the end of the batch, or is a varint that is too long.
    #[error("Found invalid record structure")]
    RecordStructure(#[source] DecodeError),
    /// A record declares a negative number of headers.
    #[error("Found invalid number of record headers {count}")]
    NegativeHeaderCount {
        /// The count as written.
        count: i32,
    },
    /// A record declares more headers than there are bytes left to hold them.
    #[error(
        "Found invalid number of record headers. {count} is larger than the remaining size of the buffer"
    )]
    HeaderCountTooLarge {
        /// The count as written.
        count: u32,
    },
    /// A header's key length is negative. Only its value may be null.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.readHeaders
    #[error("Invalid negative header key size {size}")]
    NegativeHeaderKeySize {
        /// The length as written.
        size: i32,
    },
}

impl RecordError {
    /// The Kafka error code corresponding to this failure.
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::ShortHeader { .. }
            | Self::BatchTooSmall { .. }
            | Self::CorruptRecord { .. }
            | Self::RecordSizeTooSmall { .. }
            | Self::RecordSizeTooLarge { .. }
            | Self::InvalidMagic { .. } => ErrorCode::CorruptMessage,
            // Kafka's `forId` throws IllegalArgumentException, not an ApiException. Produce
            // v3-v6 hit it in validateRecords, which KafkaApis.handle turns into an error
            // response; v7+ hit it in UnifiedLog's append, which ReplicaManager keeps as the
            // partition error. Both report it through Errors.forException, so the code is
            // UNKNOWN_SERVER_ERROR. REC-0158 confirms it against a live broker.
            // Parity: core/src/main/scala/kafka/server/KafkaApis.scala@4.4.0 KafkaApis.handleProduceRequest
            // Parity: storage/src/main/java/org/apache/kafka/storage/internals/log/UnifiedLog.java@4.4.0 UnifiedLog.analyzeAndValidateRecords
            // A record length of more than 5 bytes is the same exception: `readVarint` runs
            // outside `readFrom`'s catch, and the iterator catches only the buffer's end.
            // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.uncompressedIterator
            Self::UnknownCompressionCodec { .. } | Self::RecordLengthTooLong(_) => {
                ErrorCode::UnknownServerError
            }
            // Kafka's iterator throws a plain KafkaException for any other failure to
            // decompress, which Errors.forException has no code for.
            // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.StreamRecordIterator.readNext
            // Parity: core/src/main/scala/kafka/server/ReplicaManager.scala@4.4.0 ReplicaManager.appendRecordsToLeader
            Self::Decompression {
                error:
                    DecompressionError::Gzip(_)
                    | DecompressionError::Snappy(_)
                    | DecompressionError::Lz4(_)
                    | DecompressionError::Zstd(_),
                ..
            } => ErrorCode::UnknownServerError,
            // Parity: clients/src/main/java/org/apache/kafka/common/requests/ProduceRequest.java@4.4.0 ProduceRequest.validateRecords
            // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.RecordIterator
            // Offsets out of range are grouped with the other invalid header fields. Kafka
            // wraps instead of raising this; its nearest check, the client offset-range rule,
            // throws InvalidRecordException.
            // Parity: storage/src/main/java/org/apache/kafka/storage/internals/log/LogValidator.java@4.4.0 LogValidator.validateBatch
            // The limit on a batch's decompressed size is Alluvium's own, off by default
            // (ADR-0024). It refuses the records as Kafka's limit on one record does.
            Self::UnsupportedMagic { .. }
            | Self::Decompression {
                error: DecompressionError::BatchTooLarge { .. },
                ..
            }
            | Self::BaseOffset(_)
            | Self::OffsetOverflow(_)
            | Self::InvalidRecordCount { .. }
            | Self::Identifier(_)
            | Self::PrematureEnd
            | Self::RecordTooLarge { .. }
            | Self::RecordPayloadEnded { .. }
            | Self::SkipPastEnd { .. }
            | Self::RecordsRemaining
            | Self::NegativeRecordSize { .. }
            | Self::RecordTruncated { .. }
            | Self::RecordSizeMismatch { .. }
            | Self::RecordStructure(_)
            | Self::NegativeHeaderCount { .. }
            | Self::HeaderCountTooLarge { .. }
            | Self::NegativeHeaderKeySize { .. } => ErrorCode::InvalidRecord,
            // The code Kafka's LogValidator uses when it does reject a timestamp.
            // Parity: storage/src/main/java/org/apache/kafka/storage/internals/log/LogValidator.java@4.4.0 LogValidator.validateTimestamp
            Self::Timestamp(_) => ErrorCode::InvalidTimestamp,
        }
    }
}

/// Why a batch could not be built: something the caller asked for that the format or
/// Kafka's builder doesn't allow. Kafka throws `IllegalArgumentException` for these.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BuildError {
    /// A transactional batch without a producer.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecordsBuilder.java@4.4.0 MemoryRecordsBuilder.validateProducerState
    #[error("Cannot write transactional messages without a valid producer ID")]
    TransactionWithoutProducer,
    /// A producer without a base sequence, in a batch that isn't a control batch.
    #[error("Invalid negative sequence number used")]
    MissingSequence,
    /// An ordinary record appended to a control batch.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecordsBuilder.java@4.4.0 MemoryRecordsBuilder.appendWithOffset
    #[error("Control records can only be appended to control batches")]
    NotAControlRecord,
    /// An offset at or below the last one appended.
    #[error(
        "Illegal offset {offset} following previous offset {previous} (Offsets must increase monotonically)."
    )]
    OffsetNotIncreasing {
        /// The record's offset.
        offset: Offset,
        /// The last record's.
        previous: Offset,
    },
    /// An offset below the batch's base offset.
    #[error("offset {offset} is below the batch's base offset {base_offset}")]
    OffsetBelowBase {
        /// The record's offset.
        offset: Offset,
        /// The batch's base offset.
        base_offset: Offset,
    },
    /// No offset follows the last record's.
    #[error("no offset is left for the record: {0}")]
    NoNextOffset(OffsetError),
    /// A timestamp below -1, which means none.
    #[error("Invalid negative timestamp {timestamp_ms}")]
    NegativeTimestamp {
        /// The record's timestamp.
        timestamp_ms: i64,
    },
    /// An offset too far from the base offset for the format's 32-bit delta.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecordsBuilder.java@4.4.0 MemoryRecordsBuilder.recordWritten
    #[error("Maximum offset delta exceeded, base offset: {base_offset}, last offset: {offset}")]
    OffsetDeltaTooLarge {
        /// The record's offset.
        offset: Offset,
        /// The batch's base offset.
        base_offset: Offset,
    },
    /// More records than the format's 32-bit count.
    #[error(
        "Maximum number of records per batch exceeded, max records: {}",
        i32::MAX
    )]
    TooManyRecords,
    /// A record whose length doesn't fit its varint.
    #[error("a record of {size} bytes is larger than the format allows")]
    RecordTooLarge {
        /// The record's size, without its length.
        size: usize,
    },
    /// A batch whose length doesn't fit the length field.
    #[error("a batch of {size} bytes is larger than the format allows")]
    BatchTooLarge {
        /// The batch's size, header included.
        size: usize,
    },
    /// A compression level the codec doesn't have.
    // Parity: clients/src/main/java/org/apache/kafka/common/compress/GzipCompression.java@4.4.0 GzipCompression.Builder.level
    #[error("{codec} doesn't support given compression level: {level}")]
    InvalidLevel {
        /// The codec.
        codec: CompressionType,
        /// The level asked for.
        level: i32,
    },
    /// The codec's library failed. No data causes this.
    #[error("compressing with {codec} failed: {reason}")]
    CompressionFailed {
        /// The codec.
        codec: CompressionType,
        /// What failed.
        reason: &'static str,
    },
}
