//! Lazy iteration over a batch's records.

use std::fmt;
use std::iter::FusedIterator;

use alluvium_protocol::Reader;
use bytes::Bytes;

use crate::RecordError;
use crate::record::{BatchBase, PartialRecord, Payload, Record, SkippedPayload};
use crate::record_stream::RecordStream;

/// Iterates over a batch's records, parsing each, and decompressing it if need be, as it
/// is reached.
///
/// The first error ends the iteration. If bytes follow the last declared record, that
/// record's place is taken by [`RecordError::RecordsRemaining`], as in Kafka, so a batch
/// is known to be well formed only once every item has been `Ok`.
///
/// It yields [`Record`]s, or [`PartialRecord`]s for a `RecordIter<SkippedPayload>`.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.RecordIterator, DefaultRecordBatch.uncompressedIterator, DefaultRecordBatch.compressedIterator
pub struct RecordIter<P = Payload> {
    source: Source,
    /// Records declared and not yet read.
    left: u32,
    read: fn(&mut Source) -> Result<Record<P>, RecordError>,
}

/// Where the records come from.
pub(crate) enum Source {
    /// An uncompressed batch: the records are slices of it.
    Batch { reader: Reader, base: BatchBase },
    /// A compressed one.
    Stream(RecordStream),
}

impl Source {
    /// An uncompressed batch's `records`, which holds nothing else.
    pub(crate) fn batch(records: Bytes, base: BatchBase) -> Source {
        Source::Batch {
            reader: Reader::new(records),
            base,
        }
    }

    fn is_at_end(&mut self) -> Result<bool, RecordError> {
        match self {
            Source::Batch { reader, .. } => Ok(reader.remaining() == 0),
            Source::Stream(stream) => stream.is_at_end(),
        }
    }
}

impl RecordIter {
    pub(crate) fn new(source: Source, count: u32) -> RecordIter {
        RecordIter {
            source,
            left: count,
            read: |source| match source {
                Source::Batch { reader, base } => Record::read(reader, base, Payload::read),
                Source::Stream(stream) => stream.read_record(),
            },
        }
    }
}

impl RecordIter<SkippedPayload> {
    pub(crate) fn partial(source: Source, count: u32) -> RecordIter<SkippedPayload> {
        RecordIter {
            source,
            left: count,
            read: |source| match source {
                Source::Batch { reader, base } => Record::read(reader, base, SkippedPayload::read),
                Source::Stream(stream) => stream.read_partial_record(),
            },
        }
    }
}

impl<P> RecordIter<P> {
    fn advance(&mut self) -> Option<Result<Record<P>, RecordError>> {
        self.left = self.left.checked_sub(1)?;
        let record = (self.read)(&mut self.source).and_then(|record| {
            if self.left == 0 && !self.source.is_at_end()? {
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

impl Iterator for RecordIter {
    type Item = Result<Record, RecordError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance()
    }
}

impl Iterator for RecordIter<SkippedPayload> {
    type Item = Result<PartialRecord, RecordError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance()
    }
}

impl FusedIterator for RecordIter {}
impl FusedIterator for RecordIter<SkippedPayload> {}

impl<P> fmt::Debug for RecordIter<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut shown = f.debug_struct("RecordIter");
        shown.field("records_left", &self.left);
        match &self.source {
            Source::Batch { reader, .. } => shown.field("bytes_left", &reader.remaining()),
            Source::Stream(stream) => shown.field("stream", stream),
        };
        shown.finish_non_exhaustive()
    }
}
