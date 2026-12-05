//! Record errors and their Kafka response codes.

use alluvium_protocol::ErrorCode;
use alluvium_types::{IdError, OffsetError};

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
    /// The required base offset was not representable as an `Offset`.
    #[error("invalid record batch base offset: {0}")]
    BaseOffset(#[from] OffsetError),
    /// A producer/leader field was neither a valid ID/epoch/sequence nor its sentinel.
    #[error("invalid record batch field: {0}")]
    Identifier(#[from] IdError),
}

impl RecordError {
    /// The Kafka error code corresponding to this failure.
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::ShortHeader { .. }
            | Self::BatchTooSmall { .. }
            | Self::RecordSizeTooSmall { .. }
            | Self::RecordSizeTooLarge { .. }
            | Self::InvalidMagic { .. } => ErrorCode::CorruptMessage,
            // Parity: clients/src/main/java/org/apache/kafka/common/requests/ProduceRequest.java@4.4.0 ProduceRequest.validateRecords
            Self::UnsupportedMagic { .. } | Self::BaseOffset(_) | Self::Identifier(_) => {
                ErrorCode::InvalidRecord
            }
        }
    }
}
