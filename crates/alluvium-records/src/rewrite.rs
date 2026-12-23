//! In-place rewrites of a v2 batch's header: what a leader changes when it appends a
//! batch, without touching its records.
//!
//! The base offset and partition leader epoch lie before the checksummed bytes, so
//! assigning them needs no new CRC. The attributes and max timestamp lie among them.

use std::fmt;

use alluvium_types::{LeaderEpoch, Offset, TimestampType};
use bytes::BytesMut;

use crate::batch::{
    ATTRIBUTES, BASE_OFFSET, LAST_OFFSET_DELTA, LEADER_EPOCH, MAX_TIMESTAMP, codec, get_field,
    put_field, timestamp_type,
};
use crate::batch::{DEFINED_ATTRIBUTES_MASK, TIMESTAMP_TYPE_MASK};
use crate::checksum::write_checksum;
use crate::{RecordBatch, RecordError};

/// A v2 batch whose header can be rewritten, made by [`RecordBatch::into_mut`].
pub struct RecordBatchMut {
    /// INVARIANT: at least the fixed header, as in [`RecordBatch`].
    bytes: BytesMut,
}

impl RecordBatch {
    /// The batch for rewriting. It takes over the buffer if this is the only handle on all
    /// of it, and otherwise copies the batch, records included. So other handles, such as
    /// the request frame a batch arrived in, never see a rewrite.
    pub fn into_mut(self) -> RecordBatchMut {
        RecordBatchMut {
            bytes: BytesMut::from(self.into_bytes()),
        }
    }
}

impl RecordBatchMut {
    /// Moves the batch so that its last record has `offset`: sets the base offset to
    /// `offset` minus the last offset delta. The CRC doesn't cover it.
    ///
    /// # Errors
    /// [`RecordError::OffsetOverflow`] if the base offset would be outside
    /// `[0, i64::MAX]`. Kafka writes whatever the subtraction gives.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.setLastOffset
    pub fn set_last_offset(&mut self, offset: Offset) -> Result<(), RecordError> {
        let delta = i32::from_be_bytes(get_field::<LAST_OFFSET_DELTA, 4>(&self.bytes));
        let base = offset
            .checked_sub(i64::from(delta))
            .map_err(RecordError::OffsetOverflow)?;
        put_field::<BASE_OFFSET, 8>(&mut self.bytes, base.get().to_be_bytes());
        Ok(())
    }

    /// Sets the epoch of the leader appending the batch. The CRC doesn't cover it.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.setPartitionLeaderEpoch
    pub fn set_partition_leader_epoch(&mut self, epoch: LeaderEpoch) {
        put_field::<LEADER_EPOCH, 4>(&mut self.bytes, epoch.get().to_be_bytes());
    }

    /// Sets the timestamp type and max timestamp and recomputes the CRC, unless both
    /// already have these values. Then nothing is written, so a wrong CRC stays wrong.
    ///
    /// A change also clears attribute bits 7–15: Kafka rebuilds the attributes from the
    /// bits it defines.
    ///
    /// # Errors
    /// [`RecordError::UnknownCompressionCodec`] if there is a change to make and the
    /// attributes name no codec. Nothing is written.
    // Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.setMaxTimestamp, DefaultRecordBatch.computeAttributes
    pub fn set_max_timestamp(
        &mut self,
        new_type: TimestampType,
        max_timestamp_ms: i64,
    ) -> Result<(), RecordError> {
        let [_, low] = get_field::<ATTRIBUTES, 2>(&self.bytes);
        let current_ms = i64::from_be_bytes(get_field::<MAX_TIMESTAMP, 8>(&self.bytes));
        if timestamp_type(low) == new_type && current_ms == max_timestamp_ms {
            return Ok(());
        }
        codec(low)?;
        let kept = low & DEFINED_ATTRIBUTES_MASK & !TIMESTAMP_TYPE_MASK;
        let timestamp_bit = match new_type {
            TimestampType::CreateTime => 0,
            TimestampType::LogAppendTime => TIMESTAMP_TYPE_MASK,
        };
        put_field::<ATTRIBUTES, 2>(&mut self.bytes, [0, kept | timestamp_bit]);
        put_field::<MAX_TIMESTAMP, 8>(&mut self.bytes, max_timestamp_ms.to_be_bytes());
        write_checksum(&mut self.bytes);
        Ok(())
    }

    /// The rewritten batch, in the same buffer.
    pub fn freeze(self) -> RecordBatch {
        RecordBatch::from_checked(self.bytes.freeze())
    }
}

impl fmt::Debug for RecordBatchMut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordBatchMut")
            .field("size", &self.bytes.len())
            .finish_non_exhaustive()
    }
}
