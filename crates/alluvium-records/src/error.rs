//! Record errors and their Kafka response codes.

use alluvium_protocol::ErrorCode;
use alluvium_types::{IdError, OffsetError};

/// Why a batch could not be interpreted. No record payloads are retained.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    /// Not enough bytes for all the fields in the v2 header.
    #[error(
        "record batch header requires {} bytes, got {size}",
        crate::RECORD_BATCH_OVERHEAD
    )]
    ShortHeader {
        /// Bytes actually available.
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
            Self::ShortHeader { .. } => ErrorCode::CorruptMessage,
            Self::BaseOffset(_) | Self::Identifier(_) => ErrorCode::InvalidRecord,
        }
    }
}
