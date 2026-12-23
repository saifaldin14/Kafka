//! [`BatchBuilder`]: builds one v2 batch from records.
//!
//! Records are encoded into one buffer, behind room for the header. [`BatchBuilder::build`]
//! compresses them if the batch names a codec, then writes the header and CRC, so an
//! uncompressed batch is built in place.
//!
//! The checks are Kafka's `MemoryRecordsBuilder`'s, made as early as possible: the
//! producer fields when the builder is made rather than when the batch is closed. Their
//! failures are the caller's mistakes, so they are a [`BuildError`], apart from the
//! [`RecordError`](crate::RecordError)s that describe bad input.
//!
//! Kafka counterpart: `clients/.../common/record/internal/MemoryRecordsBuilder.java` at
//! 4.4.0.

use std::fmt;

use alluvium_protocol::{Writer, size_of_varint, size_of_varlong};
use alluvium_types::{
    CompressionType, LeaderEpoch, Offset, PayloadSummary, ProducerEpoch, ProducerId, Sequence,
    WallTime,
};
use bytes::BytesMut;

use crate::batch::{
    ATTRIBUTES, BASE_OFFSET, BASE_SEQUENCE, BASE_TIMESTAMP, CONTROL_FLAG_MASK,
    DELETE_HORIZON_FLAG_MASK, LAST_OFFSET_DELTA, LEADER_EPOCH, LENGTH, MAGIC, MAX_TIMESTAMP,
    NO_SEQUENCE, NO_TIMESTAMP, PRODUCER_EPOCH, PRODUCER_ID, RECORD_COUNT, TIMESTAMP_TYPE_MASK,
    TRANSACTIONAL_FLAG_MASK, put_field,
};
use crate::checksum::write_checksum;
use crate::compression;
use crate::framing::V2_MAGIC;
use crate::{BuildError, Compression, LOG_OVERHEAD, RECORD_BATCH_OVERHEAD, RecordBatch};

/// The header fields of a batch to build. Start from [`BatchOptions::new`] and set the
/// fields that differ.
#[derive(Debug, Clone)]
pub struct BatchOptions {
    /// The offset the records' offset deltas count from, usually the first record's.
    pub base_offset: Offset,
    /// Who sets the records' timestamps.
    pub timestamps: BatchTimestamps,
    /// The codec the records are compressed with, and its level.
    pub compression: Compression,
    /// The idempotent or transactional producer writing the batch.
    pub producer: Option<BatchProducer>,
    /// Whether the batch belongs to a transaction, which needs a producer.
    pub is_transactional: bool,
    /// Whether the batch holds control records, and only those.
    pub is_control_batch: bool,
    /// The epoch of the leader appending the batch.
    pub partition_leader_epoch: Option<LeaderEpoch>,
    /// When compaction may remove the batch's tombstones and transaction markers. It
    /// takes the place of the base timestamp.
    pub delete_horizon: Option<WallTime>,
    /// The batch size [`BatchBuilder::has_room_for`] and [`BatchBuilder::is_full`] compare
    /// with, in bytes, header included. Appending never enforces it.
    pub write_limit: usize,
}

impl BatchOptions {
    /// An uncompressed batch at `base_offset`, with `CreateTime` timestamps and no
    /// producer, leader epoch or write limit.
    pub fn new(base_offset: Offset) -> BatchOptions {
        BatchOptions {
            base_offset,
            timestamps: BatchTimestamps::CreateTime,
            compression: CompressionType::None.into(),
            producer: None,
            is_transactional: false,
            is_control_batch: false,
            partition_leader_epoch: None,
            delete_horizon: None,
            write_limit: usize::MAX,
        }
    }
}

/// Who sets the timestamps of a batch's records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchTimestamps {
    /// The producer: each record has its own, and the batch the largest.
    CreateTime,
    /// The broker: this append time becomes the batch's max timestamp, which every record
    /// then reads as its own. The records' own timestamps are still written.
    LogAppendTime(WallTime),
}

/// The producer fields of a batch, valid by construction: Kafka's checks that the id,
/// epoch and sequence aren't negative are made where these types are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchProducer {
    /// The producer's id.
    pub id: ProducerId,
    /// The producer's epoch.
    pub epoch: ProducerEpoch,
    /// The first record's sequence number. Only control batches may have none.
    pub base_sequence: Option<Sequence>,
}

/// A record to append.
#[derive(Clone, Copy, Default)]
pub struct NewRecord<'a> {
    /// Milliseconds since the Unix epoch, or -1 for none.
    pub timestamp_ms: i64,
    /// The key, or `None` for null.
    pub key: Option<&'a [u8]>,
    /// The value, or `None` for null.
    pub value: Option<&'a [u8]>,
    /// The headers, in order.
    pub headers: &'a [NewHeader<'a>],
}

/// A header of a [`NewRecord`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NewHeader<'a> {
    /// The name. It is text, as Kafka's is, so a header read with invalid UTF-8 in its
    /// name ([`RecordHeader::key`](crate::RecordHeader::key)) is written back with the
    /// replacement characters, as Kafka writes it.
    pub key: &'a str,
    /// The value, or `None` for null.
    pub value: Option<&'a [u8]>,
}

/// Builds one batch.
pub struct BatchBuilder {
    options: BatchOptions,
    /// [`RECORD_BATCH_OVERHEAD`] zero bytes, then the encoded records.
    encoded: Writer,
    count: i32,
    /// The delete horizon, or the first record's timestamp.
    base_timestamp_ms: Option<i64>,
    max_timestamp_ms: i64,
    last_offset: Option<Offset>,
}

impl BatchBuilder {
    /// A builder for a batch with these header fields.
    ///
    /// # Errors
    /// [`BuildError::TransactionWithoutProducer`] or [`BuildError::MissingSequence`].
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecordsBuilder.java@4.4.0 MemoryRecordsBuilder.validateProducerState
    pub fn new(options: BatchOptions) -> Result<BatchBuilder, BuildError> {
        match options.producer {
            None if options.is_transactional => {
                return Err(BuildError::TransactionWithoutProducer);
            }
            Some(producer) if producer.base_sequence.is_none() && !options.is_control_batch => {
                return Err(BuildError::MissingSequence);
            }
            _ => {}
        }
        let mut encoded = Writer::new();
        encoded.write_slice(&[0; RECORD_BATCH_OVERHEAD]);
        Ok(BatchBuilder {
            base_timestamp_ms: options.delete_horizon.map(WallTime::as_millis),
            options,
            encoded,
            count: 0,
            max_timestamp_ms: NO_TIMESTAMP,
            last_offset: None,
        })
    }

    /// Appends a record at the offset after the last one's, or at the base offset.
    ///
    /// # Errors
    /// As [`BatchBuilder::append_with_offset`], and [`BuildError::NoNextOffset`] after
    /// offset `i64::MAX`.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecordsBuilder.java@4.4.0 MemoryRecordsBuilder.append
    pub fn append(&mut self, record: &NewRecord<'_>) -> Result<(), BuildError> {
        let offset = match self.last_offset {
            Some(last) => last.next().map_err(BuildError::NoNextOffset)?,
            None => self.options.base_offset,
        };
        self.append_with_offset(offset, record)
    }

    /// Appends a record at `offset`, which may leave a gap after the last one, as
    /// compaction does. An error leaves the builder as it was.
    ///
    /// # Errors
    /// [`BuildError::NotAControlRecord`] in a control batch;
    /// [`BuildError::OffsetNotIncreasing`] or [`BuildError::OffsetBelowBase`];
    /// [`BuildError::NegativeTimestamp`]; [`BuildError::OffsetDeltaTooLarge`],
    /// [`BuildError::TooManyRecords`] or [`BuildError::RecordTooLarge`] past the format's
    /// limits.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecordsBuilder.java@4.4.0 MemoryRecordsBuilder.appendWithOffset, MemoryRecordsBuilder.recordWritten
    pub fn append_with_offset(
        &mut self,
        offset: Offset,
        record: &NewRecord<'_>,
    ) -> Result<(), BuildError> {
        if self.options.is_control_batch {
            return Err(BuildError::NotAControlRecord);
        }
        if let Some(previous) = self.last_offset.filter(|&previous| offset <= previous) {
            return Err(BuildError::OffsetNotIncreasing { offset, previous });
        }
        let timestamp_ms = record.timestamp_ms;
        if timestamp_ms < 0 && timestamp_ms != NO_TIMESTAMP {
            return Err(BuildError::NegativeTimestamp { timestamp_ms });
        }
        let count = self
            .count
            .checked_add(1)
            .ok_or(BuildError::TooManyRecords)?;
        let offset_delta = self.offset_delta(offset)?;
        let base_timestamp_ms = self.base_timestamp_ms.unwrap_or(timestamp_ms);
        let timestamp_delta = timestamp_ms.wrapping_sub(base_timestamp_ms);

        record.encode(offset_delta, timestamp_delta, &mut self.encoded)?;
        self.count = count;
        self.base_timestamp_ms = Some(base_timestamp_ms);
        self.max_timestamp_ms = self.max_timestamp_ms.max(timestamp_ms);
        self.last_offset = Some(offset);
        Ok(())
    }

    /// `offset` relative to the base offset. Kafka lets an offset below the base become
    /// a negative delta; no Kafka caller does that, so here it is an error.
    fn offset_delta(&self, offset: Offset) -> Result<i32, BuildError> {
        let base_offset = self.options.base_offset;
        let delta = offset
            .get()
            .checked_sub(base_offset.get())
            .filter(|&delta| delta >= 0)
            .ok_or(BuildError::OffsetBelowBase {
                offset,
                base_offset,
            })?;
        i32::try_from(delta).map_err(|_| BuildError::OffsetDeltaTooLarge {
            offset,
            base_offset,
        })
    }

    /// Whether a record appended next, at the offset after the last one's, would keep the
    /// batch within its write limit. The first record always fits, so a record larger than
    /// the limit gets a batch of its own.
    ///
    /// The batch's size is exact without compression, and with it 5% more than its records
    /// take uncompressed. The record's is its size before compression.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecordsBuilder.java@4.4.0 MemoryRecordsBuilder.hasRoomFor
    pub fn has_room_for(&self, record: &NewRecord<'_>) -> bool {
        let Some(last_offset) = self.last_offset else {
            return true;
        };
        let offset_delta = last_offset
            .next()
            .ok()
            .and_then(|offset| self.offset_delta(offset).ok());
        let base_timestamp_ms = self.base_timestamp_ms.unwrap_or(record.timestamp_ms);
        let timestamp_delta = record.timestamp_ms.wrapping_sub(base_timestamp_ms);
        // A record too large to encode, or with no offset left for it, never fits.
        offset_delta
            .and_then(|offset_delta| record.encoded_size(offset_delta, timestamp_delta).ok())
            .and_then(|size| self.estimated_size().checked_add(size))
            .is_some_and(|size| size <= self.options.write_limit)
    }

    /// Whether the batch has reached its write limit. An empty one never has.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecordsBuilder.java@4.4.0 MemoryRecordsBuilder.isFull
    pub fn is_full(&self) -> bool {
        self.last_offset.is_some() && self.estimated_size() >= self.options.write_limit
    }

    /// The size of the batch if it were built now: exact without compression. With it, 5%
    /// more than the uncompressed records, Kafka's conservative guess before it has seen
    /// how well a producer's records compress.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecordsBuilder.java@4.4.0 MemoryRecordsBuilder.estimatedBytesWritten
    fn estimated_size(&self) -> usize {
        let size = self.encoded.len();
        if self.options.compression.codec() == CompressionType::None {
            return size;
        }
        let records = size.saturating_sub(RECORD_BATCH_OVERHEAD);
        size.saturating_add(records.div_euclid(20))
    }

    /// The finished batch, or `None` if nothing was appended.
    ///
    /// # Errors
    /// [`BuildError::BatchTooLarge`] if the batch's length doesn't fit its length field,
    /// or [`BuildError::CompressionFailed`].
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/MemoryRecordsBuilder.java@4.4.0 MemoryRecordsBuilder.build, MemoryRecordsBuilder.writeDefaultBatchHeader
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.writeHeader, DefaultRecordBatch.computeAttributes
    pub fn build(self) -> Result<Option<RecordBatch>, BuildError> {
        let Some(last_offset) = self.last_offset else {
            return Ok(None);
        };
        let last_offset_delta = self.offset_delta(last_offset)?;
        let options = &self.options;
        let producer = options.producer.as_ref();

        // The writer's bytes have no other handle, so this takes them over uncopied.
        let encoded = BytesMut::from(self.encoded.into_bytes());
        let mut batch = compression::compress(options.compression, encoded)?;
        let size = batch.len();
        let length = size
            .checked_sub(LOG_OVERHEAD)
            .and_then(|length| i32::try_from(length).ok())
            .ok_or(BuildError::BatchTooLarge { size })?;

        let flag = |set: bool, mask: u8| if set { mask } else { 0 };
        let (timestamp_flag, max_timestamp_ms) = match options.timestamps {
            BatchTimestamps::CreateTime => (0, self.max_timestamp_ms),
            BatchTimestamps::LogAppendTime(time) => (TIMESTAMP_TYPE_MASK, time.as_millis()),
        };
        let attributes = options.compression.codec().id().cast_unsigned()
            | timestamp_flag
            | flag(options.is_transactional, TRANSACTIONAL_FLAG_MASK)
            | flag(options.is_control_batch, CONTROL_FLAG_MASK)
            | flag(options.delete_horizon.is_some(), DELETE_HORIZON_FLAG_MASK);

        let epoch = options.partition_leader_epoch.map_or(-1, LeaderEpoch::get);
        let base_timestamp_ms = self.base_timestamp_ms.unwrap_or(NO_TIMESTAMP);
        let producer_id = producer.map_or(-1, |producer| producer.id.get());
        let producer_epoch = producer.map_or(-1, |producer| producer.epoch.get());
        let base_sequence = producer
            .and_then(|producer| producer.base_sequence)
            .map_or(NO_SEQUENCE, Sequence::get);

        put_field::<BASE_OFFSET, 8>(&mut batch, options.base_offset.get().to_be_bytes());
        put_field::<LENGTH, 4>(&mut batch, length.to_be_bytes());
        put_field::<LEADER_EPOCH, 4>(&mut batch, epoch.to_be_bytes());
        put_field::<MAGIC, 1>(&mut batch, V2_MAGIC.to_be_bytes());
        put_field::<ATTRIBUTES, 2>(&mut batch, [0, attributes]);
        put_field::<LAST_OFFSET_DELTA, 4>(&mut batch, last_offset_delta.to_be_bytes());
        put_field::<BASE_TIMESTAMP, 8>(&mut batch, base_timestamp_ms.to_be_bytes());
        put_field::<MAX_TIMESTAMP, 8>(&mut batch, max_timestamp_ms.to_be_bytes());
        put_field::<PRODUCER_ID, 8>(&mut batch, producer_id.to_be_bytes());
        put_field::<PRODUCER_EPOCH, 2>(&mut batch, producer_epoch.to_be_bytes());
        put_field::<BASE_SEQUENCE, 4>(&mut batch, base_sequence.to_be_bytes());
        put_field::<RECORD_COUNT, 4>(&mut batch, self.count.to_be_bytes());
        write_checksum(&mut batch);
        Ok(Some(RecordBatch::from_checked(batch.freeze())))
    }
}

/// The header fields and how much was appended, never records.
impl fmt::Debug for BatchBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchBuilder")
            .field("options", &self.options)
            .field("count", &self.count)
            .field("last_offset", &self.last_offset)
            .field("encoded", &self.encoded.len())
            .finish_non_exhaustive()
    }
}

impl NewRecord<'_> {
    /// The bytes the record takes, its length included.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.sizeInBytes
    fn encoded_size(&self, offset_delta: i32, timestamp_delta: i64) -> Result<usize, BuildError> {
        let (body, length) = self.body_size(offset_delta, timestamp_delta)?;
        Ok(body.saturating_add(size_of_varint(length)))
    }

    /// The size of everything after the length, and that size as the length is written.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.sizeOfBodyInBytes
    fn body_size(
        &self,
        offset_delta: i32,
        timestamp_delta: i64,
    ) -> Result<(usize, i32), BuildError> {
        // Saturating, so a sum past usize::MAX still fails the i32 check below.
        let field = |bytes: Option<&[u8]>| match bytes {
            None => size_of_varint(NULL_LENGTH),
            Some(bytes) => bytes.len().saturating_add(size_of_varint(
                // A length over i32::MAX fails below with the whole size.
                i32::try_from(bytes.len()).unwrap_or(i32::MAX),
            )),
        };
        let headers = i32::try_from(self.headers.len()).unwrap_or(i32::MAX);
        let body = self.headers.iter().fold(
            size_of::<i8>()
                .saturating_add(size_of_varlong(timestamp_delta))
                .saturating_add(size_of_varint(offset_delta))
                .saturating_add(field(self.key))
                .saturating_add(field(self.value))
                .saturating_add(size_of_varint(headers)),
            |size, header| {
                size.saturating_add(field(Some(header.key.as_bytes())))
                    .saturating_add(field(header.value))
            },
        );
        let length = i32::try_from(body).map_err(|_| BuildError::RecordTooLarge { size: body })?;
        Ok((body, length))
    }

    /// Writes the record, or nothing if it is too large.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.writeTo
    fn encode(
        &self,
        offset_delta: i32,
        timestamp_delta: i64,
        out: &mut Writer,
    ) -> Result<(), BuildError> {
        let (size, length) = self.body_size(offset_delta, timestamp_delta)?;
        // Every length below is part of the body's, which fits an i32.
        let as_length =
            |length: usize| i32::try_from(length).map_err(|_| BuildError::RecordTooLarge { size });
        let nullable = |out: &mut Writer, bytes: Option<&[u8]>| match bytes {
            None => {
                out.write_varint(NULL_LENGTH);
                Ok(())
            }
            Some(bytes) => {
                out.write_varint(as_length(bytes.len())?);
                out.write_slice(bytes);
                Ok(())
            }
        };
        out.write_varint(length);
        out.write_i8(0); // Attributes: magic 2 defines none.
        out.write_varlong(timestamp_delta);
        out.write_varint(offset_delta);
        nullable(out, self.key)?;
        nullable(out, self.value)?;
        out.write_varint(as_length(self.headers.len())?);
        for header in self.headers {
            nullable(out, Some(header.key.as_bytes()))?;
            nullable(out, header.value)?;
        }
        Ok(())
    }
}

/// The length written for a null key or value.
const NULL_LENGTH: i32 = -1;

/// Never the key, value or headers, which may hold personal or secret data.
impl fmt::Debug for NewRecord<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewRecord")
            .field("timestamp_ms", &self.timestamp_ms)
            .field("key", &self.key.map(PayloadSummary))
            .field("value", &self.value.map(PayloadSummary))
            .field("headers", &self.headers.len())
            .finish()
    }
}

/// Never the name or value.
impl fmt::Debug for NewHeader<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewHeader")
            .field("key", &PayloadSummary(self.key.as_bytes()))
            .field("value", &self.value.map(PayloadSummary))
            .finish()
    }
}
