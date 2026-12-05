//! Kafka record batches: a zero-copy view of the fixed header in the magic 2 layout.
//!
//! Layer: 0. The codec does no I/O. It uses `alluvium-types` for field values and
//! `alluvium-protocol` for Kafka error codes ([ADR-0022](../../../docs/adr/0022-records-reuses-protocol-codecs.md)).
//!
//! Kafka counterpart: `clients/.../common/record/internal/DefaultRecordBatch.java` at
//! 4.4.0. [`RecordBatch::view_header`] checks that every fixed field is accessible,
//! not that the input is a valid frame, has a valid CRC, or contains valid records.
#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

mod batch;
mod error;

pub use batch::{LOG_OVERHEAD, RECORD_BATCH_OVERHEAD, RecordBatch};
pub use error::RecordError;
