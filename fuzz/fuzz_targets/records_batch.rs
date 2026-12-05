//! Read every v2 header field from arbitrary bytes; compare absolute reads and
//! typed sentinels with a sequential big-endian cursor independent of the layout table.
#![no_main]

use alluvium_records::{RECORD_BATCH_OVERHEAD, RecordBatch};
use alluvium_types::{LeaderEpoch, Offset, ProducerEpoch, ProducerId, Sequence};
use bytes::{Buf, Bytes};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    let bytes = Bytes::copy_from_slice(input);
    let Ok(batch) = RecordBatch::view_header(bytes) else {
        assert!(input.len() < RECORD_BATCH_OVERHEAD);
        return;
    };
    assert_eq!(batch.as_bytes().as_ref(), input);
    let mut cursor = input;
    assert_eq!(
        batch.base_offset(),
        Offset::try_from(cursor.get_i64()).map_err(Into::into)
    );
    assert_eq!(batch.declared_length(), cursor.get_i32());
    assert_eq!(
        batch.partition_leader_epoch(),
        LeaderEpoch::from_wire_nullable(cursor.get_i32()).map_err(Into::into)
    );
    assert_eq!(batch.magic(), cursor.get_i8());
    assert_eq!(batch.checksum(), cursor.get_u32());
    assert_eq!(batch.attributes(), cursor.get_i16());
    assert_eq!(batch.last_offset_delta(), cursor.get_i32());
    assert_eq!(batch.base_timestamp_ms(), cursor.get_i64());
    assert_eq!(batch.max_timestamp_ms(), cursor.get_i64());
    assert_eq!(
        batch.producer_id(),
        ProducerId::from_wire_nullable(cursor.get_i64()).map_err(Into::into)
    );
    assert_eq!(
        batch.producer_epoch(),
        ProducerEpoch::from_wire_nullable(cursor.get_i16()).map_err(Into::into)
    );
    assert_eq!(
        batch.base_sequence(),
        Sequence::from_wire_nullable(cursor.get_i32()).map_err(Into::into)
    );
    assert_eq!(batch.record_count(), cursor.get_i32());
});
