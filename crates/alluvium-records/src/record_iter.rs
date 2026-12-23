//! Lazy iteration over the records of an uncompressed batch.

use std::fmt;
use std::iter::FusedIterator;

use alluvium_protocol::Reader;
use bytes::Bytes;

use crate::RecordError;
use crate::record::{BatchBase, Record};

/// Iterates over a batch's records, parsing each as it is reached.
///
/// The first error ends the iteration. If bytes follow the last declared record, that
/// record's place is taken by [`RecordError::RecordsRemaining`], as in Kafka, so a batch
/// is known to be well formed only once every item has been `Ok`.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.RecordIterator, DefaultRecordBatch.uncompressedIterator
pub struct RecordIter {
    reader: Reader,
    base: BatchBase,
    /// Records declared and not yet read.
    left: u32,
}

impl RecordIter {
    /// `count` records from `records`, which holds nothing else.
    pub(crate) fn new(records: Bytes, count: u32, base: BatchBase) -> RecordIter {
        RecordIter {
            reader: Reader::new(records),
            base,
            left: count,
        }
    }
}

impl Iterator for RecordIter {
    type Item = Result<Record, RecordError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.left = self.left.checked_sub(1)?;
        let record = Record::read(&mut self.reader, &self.base).and_then(|record| {
            if self.left == 0 && self.reader.remaining() > 0 {
                return Err(RecordError::RecordsRemaining);
            }
            Ok(record)
        });
        if record.is_err() {
            self.left = 0;
        }
        Some(record)
    }
}

impl FusedIterator for RecordIter {}

impl fmt::Debug for RecordIter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordIter")
            .field("records_left", &self.left)
            .field("bytes_left", &self.reader.remaining())
            .finish_non_exhaustive()
    }
}
