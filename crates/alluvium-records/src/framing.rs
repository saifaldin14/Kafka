//! Bound one batch at a time without interpreting its records. A fetch can end mid-batch.

use std::fmt;
use std::iter::FusedIterator;
use std::mem;

use bytes::{Buf as _, Bytes};

use crate::batch::{LENGTH, MAGIC};
use crate::{LOG_OVERHEAD, RecordBatch, RecordError};

// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/LegacyRecord.java@4.4.0 LegacyRecord.RECORD_OVERHEAD_V0
pub(crate) const MIN_RECORD_SIZE: i32 = 14;
pub(crate) const V2_MAGIC: i8 = 2;

/// One complete batch in its original allocation. Only length and magic are checked.
#[derive(Clone)]
pub struct BatchFrame(Bytes);

impl BatchFrame {
    /// Includes the 12-byte offset/length prefix, and no bytes from another batch.
    pub fn as_bytes(&self) -> &Bytes {
        &self.0
    }

    /// Interpret a complete frame at the v2-only boundary ([ADR-0007](../../../docs/adr/0007-record-batches-stored-in-wire-format.md)).
    /// Legacy frames are identified using only the common prefix. No CRC or records are read.
    ///
    /// # Errors
    /// [`RecordError::UnsupportedMagic`] for v0/v1, or [`RecordError::BatchTooSmall`]
    /// if the complete v2 frame is shorter than the fixed header.
    // Parity: clients/src/main/java/org/apache/kafka/common/requests/ProduceRequest.java@4.4.0 ProduceRequest.validateRecords (KIP-724)
    pub fn into_v2(self) -> Result<RecordBatch, RecordError> {
        let magic = self
            .0
            .get(MAGIC)
            .ok_or(RecordError::ShortHeader { size: self.0.len() })?
            .cast_signed();
        if magic != V2_MAGIC {
            // These first eight bytes precede magic in every format, even if the
            // offset itself is malformed. Preserve it as received for diagnostics.
            return Err(RecordError::UnsupportedMagic {
                magic,
                base_offset: self.0.as_ref().get_i64(),
            });
        }
        RecordBatch::with_header(self.0).map_err(|size| RecordError::BatchTooSmall { size })
    }
}

impl fmt::Debug for BatchFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchFrame")
            .field("size", &self.0.len())
            .finish_non_exhaustive()
    }
}

/// Iterates over complete batches. On exhaustion, [`Self::partial_tail`] distinguishes
/// an incomplete final batch from a clean end. A corrupt prefix yields one error and stops.
pub struct BatchFrames {
    remaining: Bytes,
    max_record_size: u32,
    tail: Option<Bytes>,
}

impl BatchFrames {
    /// `max_record_size` bounds the signed length field, **excluding** the log prefix.
    pub fn new(bytes: Bytes, max_record_size: u32) -> Self {
        Self {
            remaining: bytes,
            max_record_size,
            tail: None,
        }
    }

    /// The untouched, nonempty trailing bytes, after the iterator encountered a partial
    /// batch. `None` before that point, at a clean end, or on corruption.
    pub fn partial_tail(&self) -> Option<&Bytes> {
        self.tail.as_ref()
    }
}

impl fmt::Debug for BatchFrames {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchFrames")
            .field("remaining", &self.remaining.len())
            .field("max_record_size", &self.max_record_size)
            .finish_non_exhaustive()
    }
}

impl Iterator for BatchFrames {
    type Item = Result<BatchFrame, RecordError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining.is_empty() {
            return None;
        }
        match complete_size(&self.remaining, self.max_record_size) {
            Ok(Some(size)) => Some(Ok(BatchFrame(self.remaining.split_to(size)))),
            Ok(None) => {
                self.tail = Some(mem::take(&mut self.remaining));
                None
            }
            Err(error) => {
                self.remaining = Bytes::new();
                Some(Err(error))
            }
        }
    }
}

impl FusedIterator for BatchFrames {}

// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/ByteBufferLogInputStream.java@4.4.0 ByteBufferLogInputStream.nextBatchSize, nextBatch
fn complete_size(bytes: &[u8], max: u32) -> Result<Option<usize>, RecordError> {
    let Some(length) = bytes.get(LENGTH..).and_then(<[u8]>::first_chunk::<4>) else {
        return Ok(None);
    };
    let size = i32::from_be_bytes(*length);
    if size < MIN_RECORD_SIZE {
        return Err(RecordError::RecordSizeTooSmall { size });
    }
    if size.unsigned_abs() > max {
        return Err(RecordError::RecordSizeTooLarge { size, max });
    }
    let Some(&magic) = bytes.get(MAGIC) else {
        return Ok(None);
    };
    let magic = magic.cast_signed();
    if !(0..=V2_MAGIC).contains(&magic) {
        return Err(RecordError::InvalidMagic { magic });
    }
    // A length that cannot fit in usize cannot be complete in this slice either.
    Ok(usize::try_from(size)
        .ok()
        .and_then(|n| n.checked_add(LOG_OVERHEAD))
        .filter(|&n| n <= bytes.len()))
}
