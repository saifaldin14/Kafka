//! Wire layout, typed conversions and ownership of a v2 header.

use alluvium_protocol::ErrorCode;
use alluvium_records::{RecordBatch, RecordError};
use alluvium_types::{
    CompressionType, LeaderEpoch, Offset, ProducerEpoch, ProducerId, Sequence, TimestampType,
    WallTime,
};
use bytes::{BufMut as _, Bytes, BytesMut};

/// A zeroed 61-byte header with `attributes` at offset 21 and the base timestamp at
/// offset 27, the v2 layout's positions.
fn with_attributes_and_base_timestamp(
    attributes: i16,
    base_timestamp: i64,
) -> Result<RecordBatch, RecordError> {
    let mut wire = BytesMut::zeroed(61);
    wire[21..23].copy_from_slice(&attributes.to_be_bytes());
    wire[27..35].copy_from_slice(&base_timestamp.to_be_bytes());
    RecordBatch::view_header(wire.freeze())
}

fn with_attributes(attributes: i16) -> Result<RecordBatch, RecordError> {
    with_attributes_and_base_timestamp(attributes, 0)
}

/// A magic 2 header with the base offset at 0, last offset delta at 23 and record
/// count at 57.
fn with_offsets(base: i64, delta: i32, count: i32) -> Result<RecordBatch, RecordError> {
    let mut wire = BytesMut::zeroed(61);
    wire[0..8].copy_from_slice(&base.to_be_bytes());
    wire[16] = 2;
    wire[23..27].copy_from_slice(&delta.to_be_bytes());
    wire[57..61].copy_from_slice(&count.to_be_bytes());
    RecordBatch::view_header(wire.freeze())
}

#[test]
fn last_and_next_offsets_are_checked() -> Result<(), RecordError> {
    for (base, delta, last, next) in [
        (10, 5, Some(15), Some(16)),
        (0, 0, Some(0), Some(1)),
        (5, -5, Some(0), Some(1)),
        (i64::MAX - 1, 1, Some(i64::MAX), None),
        (i64::MAX, 0, Some(i64::MAX), None),
        (i64::MAX, 1, None, None),
        (i64::MAX, i32::MAX, None, None),
        (3, -4, None, None),
        (0, i32::MIN, None, None),
    ] {
        let batch = with_offsets(base, delta, 0)?;
        let case = format!("base {base} delta {delta}");
        assert_eq!(batch.last_offset().ok().map(Offset::get), last, "{case}");
        assert_eq!(batch.next_offset().ok().map(Offset::get), next, "{case}");
        for error in [batch.last_offset().err(), batch.next_offset().err()]
            .into_iter()
            .flatten()
        {
            assert!(matches!(error, RecordError::OffsetOverflow(_)), "{case}");
            assert_eq!(error.error_code(), ErrorCode::InvalidRecord);
        }
    }
    // A negative base offset is reported as such, not as an overflow.
    let negative = with_offsets(-1, 1, 0)?;
    assert!(matches!(
        negative.last_offset(),
        Err(RecordError::BaseOffset(_))
    ));
    assert!(matches!(
        negative.next_offset(),
        Err(RecordError::BaseOffset(_))
    ));
    Ok(())
}

#[test]
fn a_negative_record_count_fails_with_kafkas_message() -> Result<(), RecordError> {
    for count in [0, 1, i32::MAX] {
        assert_eq!(
            with_offsets(0, 0, count)?.record_count()?,
            count.unsigned_abs()
        );
    }
    for count in [-1, i32::MIN] {
        let error = with_offsets(0, 0, count)?.record_count().unwrap_err();
        assert_eq!(error, RecordError::InvalidRecordCount { count, magic: 2 });
        assert_eq!(
            error.to_string(),
            format!("Found invalid record count {count} in magic v2 batch")
        );
        assert_eq!(error.error_code(), ErrorCode::InvalidRecord);
    }
    Ok(())
}

#[test]
fn each_flag_reads_its_own_bit_in_every_combination() -> Result<(), RecordError> {
    // Bits 0–2 and 7–15 clear, then all set: the flags must ignore both.
    for others in [0x0000_u16, 0xff87] {
        for flags in 0_u16..16 {
            let attributes = (others | flags << 3).cast_signed();
            let batch = with_attributes(attributes)?;
            let bit = |n: u16| flags & 1 << n != 0;
            let expected_type = if bit(0) {
                TimestampType::LogAppendTime
            } else {
                TimestampType::CreateTime
            };
            assert_eq!(batch.timestamp_type(), expected_type, "{attributes:#06x}");
            assert_eq!(batch.is_transactional(), bit(1), "{attributes:#06x}");
            assert_eq!(batch.is_control_batch(), bit(2), "{attributes:#06x}");
            assert_eq!(
                batch.delete_horizon_ms().is_some(),
                bit(3),
                "{attributes:#06x}"
            );
            assert_eq!(batch.attributes(), attributes);
        }
    }
    Ok(())
}

#[test]
fn transactional_and_control_are_independent() -> Result<(), RecordError> {
    for (attributes, transactional, control) in
        [(0x10, true, false), (0x20, false, true), (0x30, true, true)]
    {
        let batch = with_attributes(attributes)?;
        assert_eq!(batch.is_transactional(), transactional);
        assert_eq!(batch.is_control_batch(), control);
    }
    Ok(())
}

#[test]
fn delete_horizon_is_the_base_timestamp_only_when_flagged() -> Result<(), RecordError> {
    for base_timestamp in [i64::MIN, -1, 0, 1_700_000_000_000, i64::MAX] {
        let without = with_attributes_and_base_timestamp(0x00, base_timestamp)?;
        assert_eq!(without.delete_horizon_ms(), None);
        let with = with_attributes_and_base_timestamp(0x40, base_timestamp)?;
        assert_eq!(with.delete_horizon_ms(), Some(base_timestamp));
        assert_eq!(with.base_timestamp_ms(), base_timestamp);
    }
    Ok(())
}

#[test]
fn compression_reads_only_bits_0_to_2_and_attributes_keep_every_bit() -> Result<(), RecordError> {
    let codecs = [
        Ok(CompressionType::None),
        Ok(CompressionType::Gzip),
        Ok(CompressionType::Snappy),
        Ok(CompressionType::Lz4),
        Ok(CompressionType::Zstd),
        Err(5),
        Err(6),
        Err(7),
    ];
    // No other bits; all of them; and two alternating patterns over bits 3–15.
    for others in [0x0000_u16, 0xfff8, 0x5550, 0xaaa8] {
        for (id, expected) in (0_u16..).zip(codecs) {
            let attributes = (others | id).cast_signed();
            let batch = with_attributes(attributes)?;
            assert_eq!(batch.attributes(), attributes);
            match (batch.compression_type(), expected) {
                (Ok(actual), Ok(codec)) => assert_eq!(actual, codec),
                (Err(error), Err(id)) => {
                    assert_eq!(error, RecordError::UnknownCompressionCodec { id });
                    assert_eq!(
                        error.to_string(),
                        format!("Unknown compression type id: {id}")
                    );
                    assert_eq!(error.error_code(), ErrorCode::UnknownServerError);
                }
                (actual, expected) => panic!("{attributes:#06x}: {actual:?} != {expected:?}"),
            }
        }
    }
    Ok(())
}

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
    assert_eq!(batch.record_count()?, 0x0302_0100);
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

/// A header with the leader epoch at 12 and the base and max timestamps at 27 and 35.
fn with_epoch_and_timestamps(epoch: i32, base: i64, max: i64) -> Result<RecordBatch, RecordError> {
    let mut wire = BytesMut::zeroed(61);
    wire[12..16].copy_from_slice(&epoch.to_be_bytes());
    wire[27..35].copy_from_slice(&base.to_be_bytes());
    wire[35..43].copy_from_slice(&max.to_be_bytes());
    RecordBatch::view_header(wire.freeze())
}

#[test]
fn timestamps_and_leader_epoch_read_their_sentinels_as_none() -> Result<(), RecordError> {
    let absent = with_epoch_and_timestamps(-1, -1, -1)?;
    assert_eq!(absent.partition_leader_epoch()?, None);
    assert_eq!(absent.base_timestamp()?, None);
    assert_eq!(absent.max_timestamp()?, None);

    for millis in [0, 1_700_000_000_000, i64::MAX] {
        let batch = with_epoch_and_timestamps(0, millis, millis)?;
        assert_eq!(
            batch.base_timestamp()?.map(WallTime::as_millis),
            Some(millis)
        );
        assert_eq!(
            batch.max_timestamp()?.map(WallTime::as_millis),
            Some(millis)
        );
    }
    for epoch in [0, i32::MAX] {
        let batch = with_epoch_and_timestamps(epoch, 0, 0)?;
        assert_eq!(
            batch.partition_leader_epoch()?.map(LeaderEpoch::get),
            Some(epoch)
        );
    }
    Ok(())
}

#[test]
fn other_negative_timestamps_are_errors_but_stay_readable_raw() -> Result<(), RecordError> {
    for millis in [-2, i64::MIN] {
        let batch = with_epoch_and_timestamps(0, millis, millis)?;
        for error in [
            batch.base_timestamp().unwrap_err(),
            batch.max_timestamp().unwrap_err(),
        ] {
            assert!(matches!(error, RecordError::Timestamp(_)), "{millis}");
            assert_eq!(error.error_code(), ErrorCode::InvalidTimestamp);
        }
        // Kafka doesn't reject the header field itself, so the raw value stays readable.
        assert_eq!(batch.base_timestamp_ms(), millis);
        assert_eq!(batch.max_timestamp_ms(), millis);
    }
    let epoch = with_epoch_and_timestamps(-2, 0, 0)?.partition_leader_epoch();
    assert!(matches!(epoch, Err(RecordError::Identifier(_))));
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
