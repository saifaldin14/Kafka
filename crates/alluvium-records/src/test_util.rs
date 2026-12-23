//! Batches for tests, in one call each. Only for tests: a mistake in the arguments panics
//! with the [`BuildError`](crate::BuildError) instead of returning it.
//!
//! Another crate's tests enable the `test-util` feature on their dev-dependency:
//! `alluvium-records = { workspace = true, features = ["test-util"] }`.
//!
//! ```
//! use alluvium_records::NewRecord;
//! use alluvium_records::test_util::with_records;
//! use alluvium_types::{CompressionType, Offset};
//!
//! let record = NewRecord { value: Some(b"hello"), ..NewRecord::default() };
//! let batch = with_records(Offset::ZERO, CompressionType::None, &[record, record]);
//! assert_eq!(batch.last_offset(), Offset::try_from(1).map_err(Into::into));
//! ```

use alluvium_types::Offset;

use crate::{BatchBuilder, BatchOptions, BatchProducer, Compression, NewRecord, RecordBatch};

/// `records` at consecutive offsets from `base_offset`, from an ordinary producer.
///
/// # Panics
/// If `records` is empty or the builder refuses one.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecords.java@4.4.0 MemoryRecords.withRecords
pub fn with_records(
    base_offset: Offset,
    compression: impl Into<Compression>,
    records: &[NewRecord<'_>],
) -> RecordBatch {
    build(
        BatchOptions {
            compression: compression.into(),
            ..BatchOptions::new(base_offset)
        },
        records,
    )
}

/// [`with_records`] from an idempotent producer.
///
/// # Panics
/// As [`with_records`].
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecords.java@4.4.0 MemoryRecords.withIdempotentRecords
pub fn with_idempotent_records(
    base_offset: Offset,
    compression: impl Into<Compression>,
    producer: BatchProducer,
    records: &[NewRecord<'_>],
) -> RecordBatch {
    build(
        BatchOptions {
            compression: compression.into(),
            producer: Some(producer),
            ..BatchOptions::new(base_offset)
        },
        records,
    )
}

/// [`with_records`] in a transaction.
///
/// # Panics
/// As [`with_records`].
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecords.java@4.4.0 MemoryRecords.withTransactionalRecords
pub fn with_transactional_records(
    base_offset: Offset,
    compression: impl Into<Compression>,
    producer: BatchProducer,
    records: &[NewRecord<'_>],
) -> RecordBatch {
    build(
        BatchOptions {
            compression: compression.into(),
            producer: Some(producer),
            is_transactional: true,
            ..BatchOptions::new(base_offset)
        },
        records,
    )
}

#[expect(
    clippy::expect_used,
    reason = "test support: the arguments are the test's own"
)]
fn build(options: BatchOptions, records: &[NewRecord<'_>]) -> RecordBatch {
    let mut builder = BatchBuilder::new(options).expect("valid options");
    for record in records {
        builder.append(record).expect("a valid record");
    }
    builder
        .build()
        .expect("a batch that fits")
        .expect("at least one record")
}
