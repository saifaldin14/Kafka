//! One record of a v2 batch: its fields, as slices of the batch buffer.
//!
//! A record is read once, front to back, and every length is checked before its bytes
//! are taken. Headers are checked then too, but kept as one slice and decoded only when
//! iterated, so a record costs no heap allocation
//! beyond what its bytes were read into.
//!
//! As in Kafka, a record's fields are read against all the bytes left in the batch, and
//! only then is the length they took compared with the record's own. So a key that runs
//! into the next record is a [`RecordError::RecordSizeMismatch`], and one that runs past
//! the batch a [`RecordError::RecordStructure`].
//!
//! Kafka counterpart: `clients/.../common/record/internal/DefaultRecord.java` at 4.4.0.

use std::borrow::Cow;
use std::fmt;
use std::iter::FusedIterator;

use alluvium_protocol::{
    DecodeError, DecodeErrorKind, Reader, decode_utf8_as_java, size_of_varint,
};
use alluvium_types::{Offset, PayloadSummary, Sequence};
use bytes::Bytes;

use crate::RecordError;
use crate::batch::{NO_SEQUENCE, increment_sequence};

/// The batch header fields a record's deltas are added to, as raw wire values.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BatchBase {
    pub(crate) offset: i64,
    pub(crate) timestamp_ms: i64,
    /// The batch's max timestamp, if its timestamp type is `LogAppendTime`.
    pub(crate) log_append_time_ms: Option<i64>,
    pub(crate) sequence: i32,
}

/// A record in a v2 batch. Its key, value and headers share the batch's allocation.
///
/// Offsets and sequences that only malformed input can produce are reported when they
/// are read, not when the record is parsed: Kafka parses such records too.
///
/// `P` is what was kept of the key, value and headers: all of it, or for a
/// [`PartialRecord`] only what validation needs.
#[derive(Clone, PartialEq, Eq)]
pub struct Record<P = Payload> {
    size_in_bytes: usize,
    attributes: i8,
    base_offset: i64,
    offset_delta: i32,
    timestamp_ms: i64,
    sequence: i32,
    payload: P,
}

/// A record whose key, value and headers were checked and passed over: its position,
/// timestamp and size, and whether it has a key.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/PartialDefaultRecord.java@4.4.0 PartialDefaultRecord
pub type PartialRecord = Record<SkippedPayload>;

/// A record's key, value and headers.
#[derive(Clone, PartialEq, Eq)]
pub struct Payload {
    key: Option<Bytes>,
    value: Option<Bytes>,
    headers: RecordHeaders,
}

/// What is left of a [`Payload`] that was passed over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkippedPayload {
    has_key: bool,
}

impl Payload {
    pub(crate) fn read(reader: &mut Reader) -> Result<Payload, RecordError> {
        Ok(Payload {
            key: read_nullable(reader)?,
            value: read_nullable(reader)?,
            headers: RecordHeaders::read(reader)?,
        })
    }
}

impl SkippedPayload {
    pub(crate) fn new(has_key: bool) -> SkippedPayload {
        SkippedPayload { has_key }
    }

    /// Checks what [`Payload::read`] checks, without taking a handle on any of it.
    pub(crate) fn read(reader: &mut Reader) -> Result<SkippedPayload, RecordError> {
        let has_key = skip_nullable(reader)?;
        skip_nullable(reader)?;
        let count = read_header_count(reader)?;
        skip_headers(reader, count)?;
        Ok(SkippedPayload { has_key })
    }
}

/// A record's fields before its key.
#[derive(Clone, Copy)]
pub(crate) struct RecordStart {
    pub(crate) attributes: i8,
    pub(crate) timestamp_delta: i64,
    pub(crate) offset_delta: i32,
}

impl<P> Record<P> {
    /// The record at the front of `reader`, which holds the rest of the batch.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.readFrom
    pub(crate) fn read(
        reader: &mut Reader,
        base: &BatchBase,
        payload: fn(&mut Reader) -> Result<P, RecordError>,
    ) -> Result<Record<P>, RecordError> {
        let size = reader.read_varint().map_err(|error| match error.kind {
            DecodeErrorKind::Truncated { .. } => RecordError::PrematureEnd,
            _ => RecordError::RecordLengthTooLong(error),
        })?;
        Record::read_body(reader, size, base, payload)
    }

    /// The rest of a record whose length was `size`.
    pub(crate) fn read_body(
        reader: &mut Reader,
        size: i32,
        base: &BatchBase,
        payload: fn(&mut Reader) -> Result<P, RecordError>,
    ) -> Result<Record<P>, RecordError> {
        // Kafka's uncompressed path has no check of its own for a negative size, and
        // fails later with another InvalidRecordException; its compressed path has this.
        let expected =
            usize::try_from(size).map_err(|_| RecordError::NegativeRecordSize { size })?;
        let start = reader.remaining();
        if start < expected {
            return Err(RecordError::RecordTruncated {
                size,
                remaining: start,
            });
        }
        let start_fields = RecordStart {
            attributes: reader.read_i8().map_err(RecordError::RecordStructure)?,
            timestamp_delta: reader
                .read_varlong()
                .map_err(RecordError::RecordStructure)?,
            offset_delta: reader.read_varint().map_err(RecordError::RecordStructure)?,
        };
        let payload = payload(reader)?;
        let read = start.saturating_sub(reader.remaining());
        if read != expected {
            return Err(RecordError::RecordSizeMismatch { size, read });
        }
        Ok(Record::from_parts(size, start_fields, base, payload))
    }

    /// A record of `size` bytes after its length, with its deltas added to the batch's
    /// values.
    pub(crate) fn from_parts(
        size: i32,
        start: RecordStart,
        base: &BatchBase,
        payload: P,
    ) -> Record<P> {
        let body = usize::try_from(size).unwrap_or(0);
        Record {
            size_in_bytes: size_of_varint(size).saturating_add(body),
            attributes: start.attributes,
            base_offset: base.offset,
            offset_delta: start.offset_delta,
            // Java's `long` addition wraps, so extreme deltas give what Kafka gives.
            timestamp_ms: base
                .log_append_time_ms
                .unwrap_or_else(|| base.timestamp_ms.wrapping_add(start.timestamp_delta)),
            sequence: if base.sequence >= 0 {
                increment_sequence(base.sequence, start.offset_delta)
            } else {
                NO_SEQUENCE
            },
            payload,
        }
    }

    /// The record's size in the batch, before compression, its length varint included.
    pub fn size_in_bytes(&self) -> usize {
        self.size_in_bytes
    }

    /// The attributes byte as written. Magic 2 defines no record attributes.
    pub fn attributes(&self) -> i8 {
        self.attributes
    }

    /// The record's offset: the batch's base offset plus [`Record::offset_delta`]. Kafka
    /// adds them as Java `long`s, which wrap; here a result outside `[0, i64::MAX]` is an
    /// error, as for [`RecordBatch::last_offset`](crate::RecordBatch::last_offset).
    ///
    /// # Errors
    /// [`RecordError::BaseOffset`] for a negative base offset, or
    /// [`RecordError::OffsetOverflow`] if the sum is out of range.
    pub fn offset(&self) -> Result<Offset, RecordError> {
        Offset::try_from(self.base_offset)?
            .checked_add(i64::from(self.offset_delta))
            .map_err(RecordError::OffsetOverflow)
    }

    /// The offset relative to the batch's base offset, as written.
    pub fn offset_delta(&self) -> i32 {
        self.offset_delta
    }

    /// The record's timestamp in milliseconds: the batch's base timestamp plus the
    /// record's delta, wrapping as Java's `long` does, or the batch's max timestamp if its
    /// timestamp type is `LogAppendTime`. Raw, because Kafka accepts most negative ones
    /// ([`RecordBatch::base_timestamp`](crate::RecordBatch::base_timestamp)).
    pub fn timestamp_ms(&self) -> i64 {
        self.timestamp_ms
    }

    /// The record's sequence number, wrapping from `i32::MAX` to 0, or `None` if the
    /// batch has no base sequence.
    ///
    /// # Errors
    /// [`RecordError::Identifier`] if a negative offset delta, which only malformed input
    /// has, makes Kafka's formula negative.
    pub fn sequence(&self) -> Result<Option<Sequence>, RecordError> {
        Ok(Sequence::from_wire_nullable(self.sequence)?)
    }
}

impl PartialRecord {
    /// Whether the record has a key, which compacted topics require.
    pub fn has_key(&self) -> bool {
        self.payload.has_key
    }
}

impl Record {
    /// The key, or `None` if it is null.
    pub fn key(&self) -> Option<&Bytes> {
        self.payload.key.as_ref()
    }

    /// The value, or `None` if it is null: a tombstone in a compacted topic.
    pub fn value(&self) -> Option<&Bytes> {
        self.payload.value.as_ref()
    }

    /// The headers, in order. Names may repeat.
    pub fn headers(&self) -> &RecordHeaders {
        &self.payload.headers
    }
}

/// Never the key, value or headers themselves, which may hold personal or secret data.
impl<P: fmt::Debug> fmt::Debug for Record<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record")
            .field("base_offset", &self.base_offset)
            .field("offset_delta", &self.offset_delta)
            .field("timestamp_ms", &self.timestamp_ms)
            .field("sequence", &self.sequence)
            .field("attributes", &self.attributes)
            .field("size_in_bytes", &self.size_in_bytes)
            .field("payload", &self.payload)
            .finish()
    }
}

impl fmt::Debug for Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Payload")
            .field("key", &self.key.as_deref().map(PayloadSummary))
            .field("value", &self.value.as_deref().map(PayloadSummary))
            .field("headers", &self.headers.len())
            .finish()
    }
}

/// A varint length and that many bytes. Any negative length is null.
// Parity: clients/src/main/java/org/apache/kafka/common/utils/Utils.java@4.4.0 Utils.readBytes
fn read_nullable(reader: &mut Reader) -> Result<Option<Bytes>, RecordError> {
    let length = reader.read_varint().map_err(RecordError::RecordStructure)?;
    match usize::try_from(length) {
        Ok(length) => reader
            .read_slice(length)
            .map(Some)
            .map_err(RecordError::RecordStructure),
        Err(_) => Ok(None),
    }
}

/// Passes over a varint length and that many bytes, and says whether it wasn't null.
fn skip_nullable(reader: &mut Reader) -> Result<bool, RecordError> {
    let length = reader.read_varint().map_err(RecordError::RecordStructure)?;
    match usize::try_from(length) {
        Ok(length) => reader
            .skip(length)
            .map(|()| true)
            .map_err(RecordError::RecordStructure),
        Err(_) => Ok(false),
    }
}

/// The header count: at most one header per byte left, so that a false count can't make
/// a reader loop for long.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.readFrom
fn read_header_count(reader: &mut Reader) -> Result<u32, RecordError> {
    let count = reader.read_varint().map_err(RecordError::RecordStructure)?;
    let count = u32::try_from(count).map_err(|_| RecordError::NegativeHeaderCount { count })?;
    if usize::try_from(count).map_or(true, |count| count > reader.remaining()) {
        return Err(RecordError::HeaderCountTooLarge { count });
    }
    Ok(count)
}

/// Checks and passes over `count` headers.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java@4.4.0 DefaultRecord.readHeaders
fn skip_headers(reader: &mut Reader, count: u32) -> Result<(), RecordError> {
    for _ in 0..count {
        let size = reader.read_varint().map_err(RecordError::RecordStructure)?;
        let key = usize::try_from(size).map_err(|_| RecordError::NegativeHeaderKeySize { size })?;
        reader.skip(key).map_err(RecordError::RecordStructure)?;
        skip_nullable(reader)?;
    }
    Ok(())
}

/// A record's headers: checked when the record was read, decoded when iterated.
///
/// Equality compares the encoded bytes.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct RecordHeaders {
    count: u32,
    /// Exactly `count` well-formed headers.
    encoded: Bytes,
}

impl RecordHeaders {
    /// The headers are checked without taking a handle on each key and value, and kept as
    /// one slice.
    fn read(reader: &mut Reader) -> Result<RecordHeaders, RecordError> {
        let count = read_header_count(reader)?;
        if count == 0 {
            return Ok(RecordHeaders::default());
        }
        let mut encoded = reader.unread().clone();
        skip_headers(reader, count)?;
        encoded.truncate(encoded.len().saturating_sub(reader.remaining()));
        Ok(RecordHeaders { count, encoded })
    }

    /// The number of headers.
    pub fn len(&self) -> usize {
        usize::try_from(self.count).unwrap_or(usize::MAX)
    }

    /// Whether the record has no headers.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Decodes each header as it is reached.
    pub fn iter(&self) -> RecordHeaderIter {
        RecordHeaderIter {
            reader: Reader::new(self.encoded.clone()),
        }
    }
}

impl IntoIterator for &RecordHeaders {
    type Item = RecordHeader;
    type IntoIter = RecordHeaderIter;

    fn into_iter(self) -> RecordHeaderIter {
        self.iter()
    }
}

/// The count only, never names or values.
impl fmt::Debug for RecordHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RecordHeaders({})", self.count)
    }
}

/// Iterates over a record's headers.
pub struct RecordHeaderIter {
    reader: Reader,
}

impl RecordHeaderIter {
    fn read(&mut self) -> Result<RecordHeader, DecodeError> {
        let key = self.reader.read_varint()?;
        // `RecordHeaders::read` rejected negative key lengths.
        let key = self.reader.read_slice(usize::try_from(key).unwrap_or(0))?;
        let value = self.reader.read_varint()?;
        let value = match usize::try_from(value) {
            Ok(length) => Some(self.reader.read_slice(length)?),
            Err(_) => None,
        };
        Ok(RecordHeader { key, value })
    }
}

impl Iterator for RecordHeaderIter {
    type Item = RecordHeader;

    fn next(&mut self) -> Option<RecordHeader> {
        if self.reader.remaining() == 0 {
            return None;
        }
        #[expect(
            clippy::expect_used,
            reason = "the same reads succeeded on the same bytes"
        )]
        let header = self
            .read()
            .expect("invariant: RecordHeaders holds only headers that parsed");
        Some(header)
    }
}

impl FusedIterator for RecordHeaderIter {}

impl fmt::Debug for RecordHeaderIter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordHeaderIter")
            .field("bytes_left", &self.reader.remaining())
            .finish()
    }
}

/// A record header: a name, which can't be null, and a value, which can.
#[derive(Clone, PartialEq, Eq)]
pub struct RecordHeader {
    key: Bytes,
    value: Option<Bytes>,
}

impl RecordHeader {
    /// The name, with invalid UTF-8 replaced as Java's decoder does.
    // Parity: clients/src/main/java/org/apache/kafka/common/header/internals/RecordHeader.java@4.4.0 RecordHeader.key
    pub fn key(&self) -> Cow<'_, str> {
        decode_utf8_as_java(&self.key)
    }

    /// The name as written.
    pub fn key_bytes(&self) -> &Bytes {
        &self.key
    }

    /// The value, or `None` if it is null.
    pub fn value(&self) -> Option<&Bytes> {
        self.value.as_ref()
    }
}

/// Never the name or value themselves.
impl fmt::Debug for RecordHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordHeader")
            .field("key", &PayloadSummary(&self.key))
            .field("value", &self.value.as_deref().map(PayloadSummary))
            .finish()
    }
}
