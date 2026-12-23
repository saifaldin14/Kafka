//! Absolute, big-endian reads from the header of a Kafka `DefaultRecordBatch`.

use std::fmt;

use alluvium_types::{
    CompressionType, LeaderEpoch, Offset, ProducerEpoch, ProducerId, Sequence, TimestampType,
    WallTime,
};
use bytes::Bytes;

use crate::checksum::crc32c;
use crate::record::{BatchBase, SkippedPayload};
use crate::record_iter::Source;
use crate::record_stream::RecordStream;
use crate::{DecompressionLimits, Decompressor, RecordError, RecordIter};

// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch field offsets
pub(crate) const BASE_OFFSET: usize = 0;
pub(crate) const LENGTH: usize = 8;
pub(crate) const LEADER_EPOCH: usize = 12;
pub(crate) const MAGIC: usize = 16;
pub(crate) const CRC: usize = 17;
pub(crate) const ATTRIBUTES: usize = 21;
pub(crate) const LAST_OFFSET_DELTA: usize = 23;
pub(crate) const BASE_TIMESTAMP: usize = 27;
pub(crate) const MAX_TIMESTAMP: usize = 35;
pub(crate) const PRODUCER_ID: usize = 43;
pub(crate) const PRODUCER_EPOCH: usize = 51;
pub(crate) const BASE_SEQUENCE: usize = 53;
pub(crate) const RECORD_COUNT: usize = 57;

/// Bytes before the region measured by the signed length field: offset and length.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/Records.java@4.4.0 Records.LOG_OVERHEAD
pub const LOG_OVERHEAD: usize = LEADER_EPOCH;
/// Bytes through the record count; the first record starts here.
pub const RECORD_BATCH_OVERHEAD: usize = RECORD_COUNT + size_of::<i32>();

// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch attribute masks
// Every mask is in the low byte; bits 7–15 are reserved.
const COMPRESSION_CODEC_MASK: u8 = 0x07;
pub(crate) const TIMESTAMP_TYPE_MASK: u8 = 0x08;
pub(crate) const TRANSACTIONAL_FLAG_MASK: u8 = 0x10;
pub(crate) const CONTROL_FLAG_MASK: u8 = 0x20;
pub(crate) const DELETE_HORIZON_FLAG_MASK: u8 = 0x40;
/// Bits 0–6.
pub(crate) const DEFINED_ATTRIBUTES_MASK: u8 = 0x7f;

/// The `WIDTH` bytes at `OFFSET` of a batch, which holds at least the fixed header.
pub(crate) fn get_field<const OFFSET: usize, const WIDTH: usize>(batch: &[u8]) -> [u8; WIDTH] {
    const { assert!(OFFSET + WIDTH <= RECORD_BATCH_OVERHEAD) };
    #[expect(
        clippy::expect_used,
        reason = "fixed-width fields fit the checked header"
    )]
    *batch
        .get(OFFSET..)
        .and_then(<[u8]>::first_chunk::<WIDTH>)
        .expect("invariant: a batch holds the full fixed header")
}

/// Writes the field [`get_field`] reads.
pub(crate) fn put_field<const OFFSET: usize, const WIDTH: usize>(
    batch: &mut [u8],
    value: [u8; WIDTH],
) {
    const { assert!(OFFSET + WIDTH <= RECORD_BATCH_OVERHEAD) };
    #[expect(
        clippy::expect_used,
        reason = "fixed-width fields fit the checked header"
    )]
    let field = batch
        .get_mut(OFFSET..)
        .and_then(<[u8]>::first_chunk_mut::<WIDTH>)
        .expect("invariant: a batch holds the full fixed header");
    *field = value;
}

/// The codec the low attribute byte names.
pub(crate) fn codec(attributes: u8) -> Result<CompressionType, RecordError> {
    let id = (attributes & COMPRESSION_CODEC_MASK).cast_signed();
    // `from_id` fails only for an unknown id, which the typed error carries.
    CompressionType::from_id(id).map_err(|_| RecordError::UnknownCompressionCodec { id })
}

/// The timestamp type in the low attribute byte.
pub(crate) fn timestamp_type(attributes: u8) -> TimestampType {
    if attributes & TIMESTAMP_TYPE_MASK == 0 {
        TimestampType::CreateTime
    } else {
        TimestampType::LogAppendTime
    }
}

/// The supplied bytes viewed using the v2 header layout; no batch bytes are copied.
#[derive(Clone)]
pub struct RecordBatch(Bytes);

impl RecordBatch {
    /// Interpret the supplied slice as a v2 header and keep its backing allocation alive.
    /// The caller selects the layout. This checks only the accessible header size, not
    /// the magic, length field, checksum, or record body.
    ///
    /// # Errors
    /// [`RecordError::ShortHeader`] if the fixed header does not fit.
    pub fn view_header(bytes: Bytes) -> Result<Self, RecordError> {
        Self::with_header(bytes).map_err(|size| RecordError::ShortHeader { size })
    }

    /// A raw layout view and a complete frame share the same bound, but only the
    /// latter knows that a short input is the *entire* declared batch.
    pub(crate) fn with_header(bytes: Bytes) -> Result<Self, usize> {
        if bytes.len() < RECORD_BATCH_OVERHEAD {
            return Err(bytes.len());
        }
        Ok(Self(bytes))
    }

    /// A batch over bytes already known to hold the fixed header.
    pub(crate) fn from_checked(bytes: Bytes) -> Self {
        debug_assert!(bytes.len() >= RECORD_BATCH_OVERHEAD);
        Self(bytes)
    }

    pub(crate) fn into_bytes(self) -> Bytes {
        self.0
    }

    /// The original wire bytes, without copying or trimming to the length field.
    pub fn as_bytes(&self) -> &Bytes {
        &self.0
    }

    fn field<const OFFSET: usize, const WIDTH: usize>(&self) -> [u8; WIDTH] {
        get_field::<OFFSET, WIDTH>(&self.0)
    }

    /// The first offset in the batch.
    ///
    /// # Errors
    /// [`RecordError::BaseOffset`] for a negative offset.
    pub fn base_offset(&self) -> Result<Offset, RecordError> {
        Ok(Offset::try_from(i64::from_be_bytes(
            self.field::<BASE_OFFSET, 8>(),
        ))?)
    }

    /// Declared length, excluding [`LOG_OVERHEAD`], as written.
    pub fn declared_length(&self) -> i32 {
        i32::from_be_bytes(self.field::<LENGTH, 4>())
    }

    /// The partition leader epoch, or `None` for -1.
    ///
    /// # Errors
    /// [`RecordError::Identifier`] for a negative non-sentinel value.
    pub fn partition_leader_epoch(&self) -> Result<Option<LeaderEpoch>, RecordError> {
        Ok(LeaderEpoch::from_wire_nullable(i32::from_be_bytes(
            self.field::<LEADER_EPOCH, 4>(),
        ))?)
    }

    /// The format byte, as written.
    pub fn magic(&self) -> i8 {
        i8::from_be_bytes(self.field::<MAGIC, 1>())
    }

    /// Stored (not computed) CRC32C.
    pub fn checksum(&self) -> u32 {
        u32::from_be_bytes(self.field::<CRC, 4>())
    }

    /// The CRC-32C of every byte after the CRC field, to the end of the view: what the
    /// stored CRC must equal.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.computeChecksum
    fn compute_checksum(&self) -> u32 {
        crc32c(self.0.get(ATTRIBUTES..).unwrap_or_default())
    }

    /// Whether [`RecordBatch::ensure_valid`] succeeds.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.isValid
    pub fn is_valid(&self) -> bool {
        self.ensure_valid().is_ok()
    }

    /// Checks the declared size against the fixed header and the stored CRC against the
    /// bytes. It reads the whole batch, but says nothing about whether the records inside
    /// are well formed. The base offset, length, leader epoch and magic aren't covered.
    ///
    /// # Errors
    /// [`RecordError::BatchTooSmall`] or [`RecordError::CorruptRecord`].
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.ensureValid
    pub fn ensure_valid(&self) -> Result<(), RecordError> {
        // A negative size, possible only in a view that was never framed, counts as 0.
        let size = usize::try_from(self.declared_length())
            .map_or(0, |length| length.saturating_add(LOG_OVERHEAD));
        if size < RECORD_BATCH_OVERHEAD {
            return Err(RecordError::BatchTooSmall { size });
        }
        let (stored, computed) = (self.checksum(), self.compute_checksum());
        if stored != computed {
            return Err(RecordError::CorruptRecord {
                base_offset: i64::from_be_bytes(self.field::<BASE_OFFSET, 8>()),
                stored,
                computed,
            });
        }
        Ok(())
    }

    /// Raw attributes, including the reserved bits 7–15, exactly as written.
    pub fn attributes(&self) -> i16 {
        i16::from_be_bytes(self.field::<ATTRIBUTES, 2>())
    }

    /// The low attribute byte, which holds every defined bit.
    fn attribute_bits(&self) -> u8 {
        let [_, low] = self.field::<ATTRIBUTES, 2>();
        low
    }

    /// The codec in attribute bits 0–2. Every other bit is ignored here.
    ///
    /// # Errors
    /// [`RecordError::UnknownCompressionCodec`] for ids 5 to 7.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.compressionType
    pub fn compression_type(&self) -> Result<CompressionType, RecordError> {
        codec(self.attribute_bits())
    }

    /// Attribute bit 3: who set the timestamps. Record-level use of `LogAppendTime`
    /// (every record takes the batch max timestamp) belongs to record iteration.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.timestampType
    pub fn timestamp_type(&self) -> TimestampType {
        timestamp_type(self.attribute_bits())
    }

    /// Attribute bit 4: the batch belongs to a transaction.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.isTransactional
    pub fn is_transactional(&self) -> bool {
        self.attribute_bits() & TRANSACTIONAL_FLAG_MASK != 0
    }

    /// Attribute bit 5: the batch holds control records, such as transaction markers.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.isControlBatch
    pub fn is_control_batch(&self) -> bool {
        self.attribute_bits() & CONTROL_FLAG_MASK != 0
    }

    /// Attribute bit 6: compaction set a delete horizon, stored in the base timestamp
    /// field. `None` without the flag; with it, the base timestamp as written.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.deleteHorizonMs
    pub fn delete_horizon_ms(&self) -> Option<i64> {
        (self.attribute_bits() & DELETE_HORIZON_FLAG_MASK != 0).then(|| self.base_timestamp_ms())
    }

    /// Last offset relative to the base, as written.
    pub fn last_offset_delta(&self) -> i32 {
        i32::from_be_bytes(self.field::<LAST_OFFSET_DELTA, 4>())
    }

    /// The batch's last offset: base offset plus the last offset delta. Kafka adds them
    /// as Java `long`s, which wrap; here a result outside `[0, i64::MAX]` is an error.
    ///
    /// # Errors
    /// [`RecordError::BaseOffset`] for a negative base offset, or
    /// [`RecordError::OffsetOverflow`] if the sum is out of range.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.lastOffset
    pub fn last_offset(&self) -> Result<Offset, RecordError> {
        self.base_offset()?
            .checked_add(i64::from(self.last_offset_delta()))
            .map_err(RecordError::OffsetOverflow)
    }

    /// The offset after the batch: its last offset plus one.
    ///
    /// # Errors
    /// As [`RecordBatch::last_offset`], and [`RecordError::OffsetOverflow`] if the last
    /// offset is `i64::MAX`.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/AbstractRecordBatch.java@4.4.0 AbstractRecordBatch.nextOffset
    pub fn next_offset(&self) -> Result<Offset, RecordError> {
        self.last_offset()?
            .next()
            .map_err(RecordError::OffsetOverflow)
    }

    /// Raw base timestamp in milliseconds, including sentinel values.
    pub fn base_timestamp_ms(&self) -> i64 {
        i64::from_be_bytes(self.field::<BASE_TIMESTAMP, 8>())
    }

    /// Raw maximum timestamp in milliseconds, including sentinel values.
    pub fn max_timestamp_ms(&self) -> i64 {
        i64::from_be_bytes(self.field::<MAX_TIMESTAMP, 8>())
    }

    /// The base timestamp, `None` for Kafka's `NO_TIMESTAMP` (-1).
    ///
    /// # Errors
    /// [`RecordError::Timestamp`] for any other negative value. Kafka doesn't reject a
    /// negative header field: it validates each record's timestamp (base plus delta),
    /// and its default window admits most negative ones. Code that must accept what
    /// Kafka accepts reads [`RecordBatch::base_timestamp_ms`].
    pub fn base_timestamp(&self) -> Result<Option<WallTime>, RecordError> {
        nullable_timestamp(self.base_timestamp_ms())
    }

    /// The max timestamp, `None` for Kafka's `NO_TIMESTAMP` (-1).
    ///
    /// # Errors
    /// [`RecordError::Timestamp`] for any other negative value; as for
    /// [`RecordBatch::base_timestamp`], Kafka doesn't reject the header field, and
    /// [`RecordBatch::max_timestamp_ms`] reads it raw.
    pub fn max_timestamp(&self) -> Result<Option<WallTime>, RecordError> {
        nullable_timestamp(self.max_timestamp_ms())
    }

    /// The producer ID, or `None` for -1.
    ///
    /// # Errors
    /// [`RecordError::Identifier`] for a negative non-sentinel value.
    pub fn producer_id(&self) -> Result<Option<ProducerId>, RecordError> {
        Ok(ProducerId::from_wire_nullable(i64::from_be_bytes(
            self.field::<PRODUCER_ID, 8>(),
        ))?)
    }

    /// The producer epoch, or `None` for -1.
    ///
    /// # Errors
    /// [`RecordError::Identifier`] for a negative non-sentinel value.
    pub fn producer_epoch(&self) -> Result<Option<ProducerEpoch>, RecordError> {
        Ok(ProducerEpoch::from_wire_nullable(i16::from_be_bytes(
            self.field::<PRODUCER_EPOCH, 2>(),
        ))?)
    }

    /// The base sequence, or `None` for -1.
    ///
    /// # Errors
    /// [`RecordError::Identifier`] for a negative non-sentinel value.
    pub fn base_sequence(&self) -> Result<Option<Sequence>, RecordError> {
        Ok(Sequence::from_wire_nullable(i32::from_be_bytes(
            self.field::<BASE_SEQUENCE, 4>(),
        ))?)
    }

    /// Whether the batch carries a producer id: true exactly when the raw field is ≥ 0,
    /// so a malformed negative id is `false` here and an error from
    /// [`RecordBatch::producer_id`].
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/AbstractRecordBatch.java@4.4.0 AbstractRecordBatch.hasProducerId
    pub fn has_producer_id(&self) -> bool {
        i64::from_be_bytes(self.field::<PRODUCER_ID, 8>()) >= 0
    }

    /// The sequence of the batch's last record, `None` without a base sequence. Computed
    /// with [`increment_sequence`] from the last offset delta, as Kafka does.
    ///
    /// # Errors
    /// [`RecordError::Identifier`] for an invalid base sequence, or when a negative last
    /// offset delta, which only malformed input has, makes Kafka's formula negative
    /// (at most -2, so never Kafka's `NO_SEQUENCE`).
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.lastSequence
    pub fn last_sequence(&self) -> Result<Option<Sequence>, RecordError> {
        let Some(base) = self.base_sequence()? else {
            return Ok(None);
        };
        let last = increment_sequence(base.get(), self.last_offset_delta());
        Ok(Some(Sequence::try_from(last)?))
    }

    /// The number of records the header declares. It doesn't iterate the records, so it
    /// says nothing about whether that many are present.
    ///
    /// # Errors
    /// [`RecordError::InvalidRecordCount`] for a negative count.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.RecordIterator
    pub fn record_count(&self) -> Result<u32, RecordError> {
        let count = i32::from_be_bytes(self.field::<RECORD_COUNT, 4>());
        u32::try_from(count).map_err(|_| RecordError::InvalidRecordCount {
            count,
            magic: self.magic(),
        })
    }

    /// Iterates over the records, parsing each as it is reached. The records of an
    /// uncompressed batch are slices of it. A compressed batch is decompressed as it is
    /// read, within `limits`, and each record is a slice of a buffer of its own.
    ///
    /// Every byte after the header belongs to the records, so the view must hold one
    /// batch, as a [`BatchFrame`](crate::BatchFrame) does. A batch that declares no
    /// records yields none, whatever its codec and whatever follows the header, as in
    /// Kafka.
    ///
    /// # Errors
    /// [`RecordError::InvalidRecordCount`] for a negative count, or
    /// [`RecordError::UnknownCompressionCodec`]. Invalid compressed data is the iterator's
    /// error.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.iterator, DefaultRecordBatch.streamingIterator
    pub fn records(&self, limits: &DecompressionLimits) -> Result<RecordIter, RecordError> {
        let (source, count) = self.record_source(limits)?;
        Ok(RecordIter::new(source, count))
    }

    /// Iterates like [`RecordBatch::records`], but over
    /// [`PartialRecord`](crate::PartialRecord)s: for validation, which needs each record's
    /// offset, timestamp and size and not its contents.
    ///
    /// For an uncompressed batch the checks and errors are the same. For a compressed one
    /// a record's length isn't compared with what its fields take: Kafka's validation
    /// doesn't either, so it accepts such a batch.
    ///
    /// # Errors
    /// As [`RecordBatch::records`].
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.skipKeyValueIterator
    pub fn partial_records(
        &self,
        limits: &DecompressionLimits,
    ) -> Result<RecordIter<SkippedPayload>, RecordError> {
        let (source, count) = self.record_source(limits)?;
        Ok(RecordIter::partial(source, count))
    }

    fn record_source(&self, limits: &DecompressionLimits) -> Result<(Source, u32), RecordError> {
        let records = self.0.slice(RECORD_BATCH_OVERHEAD..);
        // Kafka tests the raw count for zero first, then the codec, then a negative count.
        if self.record_count() == Ok(0) {
            return Ok((Source::batch(records, self.base()), 0));
        }
        let source = match self.compression_type()? {
            CompressionType::None => Source::batch(records, self.base()),
            codec => Source::Stream(RecordStream::new(
                Decompressor::new(codec, records, limits),
                limits.max_record_bytes,
                self.base(),
            )),
        };
        Ok((source, self.record_count()?))
    }

    /// The header fields each record's own fields are relative to.
    fn base(&self) -> BatchBase {
        BatchBase {
            offset: i64::from_be_bytes(self.field::<BASE_OFFSET, 8>()),
            timestamp_ms: self.base_timestamp_ms(),
            log_append_time_ms: match self.timestamp_type() {
                TimestampType::CreateTime => None,
                TimestampType::LogAppendTime => Some(self.max_timestamp_ms()),
            },
            sequence: i32::from_be_bytes(self.field::<BASE_SEQUENCE, 4>()),
        }
    }
}

// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/RecordBatch.java@4.4.0 RecordBatch.NO_TIMESTAMP
pub(crate) const NO_TIMESTAMP: i64 = -1;

// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/RecordBatch.java@4.4.0 RecordBatch.NO_SEQUENCE
pub(crate) const NO_SEQUENCE: i32 = -1;

/// A timestamp field: `None` for `NO_TIMESTAMP`, otherwise a non-negative wall time.
fn nullable_timestamp(millis: i64) -> Result<Option<WallTime>, RecordError> {
    if millis == NO_TIMESTAMP {
        return Ok(None);
    }
    Ok(Some(WallTime::try_from(millis)?))
}

/// `sequence + increment` with Kafka's wraparound from `i32::MAX` to 0, as Kafka computes
/// it with Java `int` arithmetic, for any inputs. For a non-negative sequence and
/// increment it equals [`Sequence::wrapping_add`]; a negative increment, which only
/// malformed input supplies, gives what Kafka gives, possibly a negative number.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.incrementSequence
pub fn increment_sequence(sequence: i32, increment: i32) -> i32 {
    if sequence > i32::MAX.wrapping_sub(increment) {
        increment
            .wrapping_sub(i32::MAX.wrapping_sub(sequence))
            .wrapping_sub(1)
    } else {
        sequence.wrapping_add(increment)
    }
}

/// One line, in Kafka's `RecordBatch.toString` order and names, with the record count
/// and producer id and epoch added. Only header fields are read, never record bytes.
/// It can't fail: every field prints its raw value (offsets and sequences as Kafka's
/// wrapping arithmetic gives them), and an unknown codec prints as `unknown(<id>)`.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.toString
impl fmt::Display for RecordBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let base_offset = i64::from_be_bytes(self.field::<BASE_OFFSET, 8>());
        let delta = self.last_offset_delta();
        let base_sequence = i32::from_be_bytes(self.field::<BASE_SEQUENCE, 4>());
        let last_sequence = if base_sequence == NO_SEQUENCE {
            NO_SEQUENCE
        } else {
            increment_sequence(base_sequence, delta)
        };
        write!(
            f,
            "RecordBatch(magic={}, offsets=[{base_offset}, {}], count={}, ",
            self.magic(),
            base_offset.wrapping_add(i64::from(delta)),
            i32::from_be_bytes(self.field::<RECORD_COUNT, 4>()),
        )?;
        write!(
            f,
            "producerId={}, producerEpoch={}, sequence=[{base_sequence}, {last_sequence}], ",
            i64::from_be_bytes(self.field::<PRODUCER_ID, 8>()),
            i16::from_be_bytes(self.field::<PRODUCER_EPOCH, 2>()),
        )?;
        write!(
            f,
            "partitionLeaderEpoch={}, isTransactional={}, isControlBatch={}, ",
            i32::from_be_bytes(self.field::<LEADER_EPOCH, 4>()),
            self.is_transactional(),
            self.is_control_batch(),
        )?;
        match self.compression_type() {
            Ok(codec) => write!(f, "compression={codec}, ")?,
            Err(_) => write!(
                f,
                "compression=unknown({}), ",
                self.attribute_bits() & COMPRESSION_CODEC_MASK
            )?,
        }
        write!(
            f,
            "timestampType={}, crc={})",
            self.timestamp_type(),
            self.checksum()
        )
    }
}

/// The batch's size and its [`Display`](fmt::Display) summary; never record bytes.
impl fmt::Debug for RecordBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self} size={}", self.0.len())
    }
}
