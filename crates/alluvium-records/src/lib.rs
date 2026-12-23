//! Kafka record batches: zero-copy stream framing, a fixed header view in the magic 2
//! layout, CRC validation, lazy iteration over a batch's records, in-place header rewrites,
//! a batch builder, and the four compression codecs.
//!
//! Layer: 0. The codec does no I/O. It uses `alluvium-types` for field values and
//! `alluvium-protocol` for Kafka error codes ([ADR-0022](../../../docs/adr/0022-records-reuses-protocol-codecs.md)).
//!
//! Kafka counterpart: `clients/.../common/record/internal/DefaultRecordBatch.java` and
//! `DefaultRecord.java`, and `MemoryRecordsBuilder.java`, and
//! `clients/.../common/compress/`, at 4.4.0. [`RecordBatch::view_header`] checks that every fixed field is accessible,
//! not that the input is a valid frame, has a valid CRC, or contains valid records.
#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

mod batch;
mod builder;
mod checksum;
mod compression;
mod error;
mod framing;
mod record;
mod record_iter;
mod record_stream;
mod rewrite;
#[cfg(feature = "test-util")]
pub mod test_util;

pub use batch::{LOG_OVERHEAD, RECORD_BATCH_OVERHEAD, RecordBatch, increment_sequence};
pub use builder::{
    BatchBuilder, BatchOptions, BatchProducer, BatchTimestamps, NewHeader, NewRecord,
};
pub use checksum::{crc32c, crc32c_append};
pub use compression::{
    Compression, DecompressionError, DecompressionLimits, Decompressor, GzipError, Lz4Error,
    SnappyError, ZstdError,
};
pub use error::{BuildError, RecordError};
pub use framing::{BatchFrame, BatchFrames};
pub use record::{
    PartialRecord, Payload, Record, RecordHeader, RecordHeaderIter, RecordHeaders, SkippedPayload,
};
pub use record_iter::RecordIter;
pub use rewrite::RecordBatchMut;
