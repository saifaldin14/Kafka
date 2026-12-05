//! Wire layout, typed conversions and ownership of a v2 header.

use alluvium_protocol::ErrorCode;
use alluvium_records::{RecordBatch, RecordError};
use alluvium_types::{LeaderEpoch, ProducerEpoch, ProducerId, Sequence};
use bytes::{BufMut as _, Bytes, BytesMut};

#[test]
fn reads_each_field_from_the_original_allocation() -> Result<(), RecordError> {
    let mut wire = BytesMut::new();
    wire.put_i64(0x0102_0304_0506_0708);
    wire.put_i32(56);
    wire.put_i32(0x0102_0304);
    wire.put_i8(2);
    wire.put_u32(0xfe01_0203);
    wire.put_i16(-257);
    wire.put_i32(0x0304_0506);
    wire.put_i64(-0x0506_0708);
    wire.put_i64(0x0807_0605_0403_0201);
    wire.put_i64(0x1020_3040_5060_7080);
    wire.put_i16(0x1234);
    wire.put_i32(0x7654_3210);
    wire.put_i32(0x0302_0100);
    wire.put_slice(b"PAYLOAD");

    let wire = wire.freeze();
    let batch = RecordBatch::view_header(wire.clone())?;
    assert_eq!(batch.as_bytes().as_ptr(), wire.as_ptr());
    assert_eq!(batch.as_bytes(), &wire);
    assert_eq!(batch.base_offset()?.get(), 0x0102_0304_0506_0708);
    assert_eq!(batch.declared_length(), 56);
    assert_eq!(
        batch.partition_leader_epoch()?.map(LeaderEpoch::get),
        Some(0x0102_0304)
    );
    assert_eq!(batch.magic(), 2);
    assert_eq!(batch.checksum(), 0xfe01_0203);
    assert_eq!(batch.attributes(), -257);
    assert_eq!(batch.last_offset_delta(), 0x0304_0506);
    assert_eq!(batch.base_timestamp_ms(), -0x0506_0708);
    assert_eq!(batch.max_timestamp_ms(), 0x0807_0605_0403_0201);
    assert_eq!(
        batch.producer_id()?.map(ProducerId::get),
        Some(0x1020_3040_5060_7080)
    );
    assert_eq!(
        batch.producer_epoch()?.map(ProducerEpoch::get),
        Some(0x1234)
    );
    assert_eq!(batch.base_sequence()?.map(Sequence::get), Some(0x7654_3210));
    assert_eq!(batch.record_count(), 0x0302_0100);
    assert!(!format!("{batch:?}").contains("PAYLOAD"));
    Ok(())
}

#[test]
fn distinguishes_nullable_sentinels_from_invalid_values() -> Result<(), RecordError> {
    let absent = RecordBatch::view_header(Bytes::from_static(&[0xff; 61]))?;
    assert_eq!(absent.partition_leader_epoch()?, None);
    assert_eq!(absent.producer_id()?, None);
    assert_eq!(absent.producer_epoch()?, None);
    assert_eq!(absent.base_sequence()?, None);
    assert!(matches!(
        absent.base_offset(),
        Err(RecordError::BaseOffset(_))
    ));

    let invalid = RecordBatch::view_header(Bytes::from_static(&[0xfe; 61]))?;
    assert!(matches!(
        invalid.partition_leader_epoch(),
        Err(RecordError::Identifier(_))
    ));
    assert!(matches!(
        invalid.producer_id(),
        Err(RecordError::Identifier(_))
    ));
    assert!(matches!(
        invalid.producer_epoch(),
        Err(RecordError::Identifier(_))
    ));
    assert!(matches!(
        invalid.base_sequence(),
        Err(RecordError::Identifier(_))
    ));
    Ok(())
}

#[test]
fn no_short_prefix_yields_a_header_view() {
    let header = Bytes::from_static(&[0; 61]);
    for size in 0..header.len() {
        let error = RecordBatch::view_header(header.slice(..size)).unwrap_err();
        assert_eq!(error, RecordError::ShortHeader { size });
        assert_eq!(error.error_code(), ErrorCode::CorruptMessage);
    }
}
