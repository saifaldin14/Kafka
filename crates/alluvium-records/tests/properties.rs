//! Property tests for the v2 header (REC-0015): a test-only encoder writes arbitrary
//! field values, built from the shared boundary strategies (TEST-F16) so every
//! sentinel and extreme is common; each accessor must then read back what its
//! independent model says. Corrupting the length or magic must give the documented
//! framing and validation errors.
//!
//! Proptest persists each failing case beside this file, in
//! `tests/properties.proptest-regressions`; commit that file with the fix.

use alluvium_protocol::ErrorCode;
use alluvium_records::{BatchFrames, RecordBatch, RecordError, increment_sequence};
use alluvium_types::strategies::{boundary_i16, boundary_i32, boundary_i64, boundary_u32};
use alluvium_types::{CompressionType, TimestampType};
use bytes::{BufMut as _, Bytes, BytesMut};
use proptest::prelude::*;

/// The largest declared record size the framer is given in these tests.
const MAX_RECORD_SIZE: u32 = 1 << 20;

/// Every field of a v2 header, as raw wire values.
#[derive(Debug, Clone)]
struct Header {
    base_offset: i64,
    leader_epoch: i32,
    crc: u32,
    attributes: i16,
    last_offset_delta: i32,
    base_timestamp: i64,
    max_timestamp: i64,
    producer_id: i64,
    producer_epoch: i16,
    base_sequence: i32,
    record_count: i32,
}

fn header() -> impl Strategy<Value = Header> {
    (
        (
            boundary_i64(),
            boundary_i32(),
            boundary_u32(),
            boundary_i16(),
        ),
        (boundary_i32(), boundary_i64(), boundary_i64()),
        (
            boundary_i64(),
            boundary_i16(),
            boundary_i32(),
            boundary_i32(),
        ),
    )
        .prop_map(
            |(
                (base_offset, leader_epoch, crc, attributes),
                (last_offset_delta, base_timestamp, max_timestamp),
                (producer_id, producer_epoch, base_sequence, record_count),
            )| Header {
                base_offset,
                leader_epoch,
                crc,
                attributes,
                last_offset_delta,
                base_timestamp,
                max_timestamp,
                producer_id,
                producer_epoch,
                base_sequence,
                record_count,
            },
        )
}

/// The 61 header bytes, with `magic` and a declared record size of `size`. A size of
/// 49 makes them one complete, empty frame; nothing is ever padded to a declared size,
/// so a huge corrupt size allocates nothing.
fn encode(header: &Header, magic: i8, size: i32) -> Bytes {
    let mut wire = BytesMut::new();
    wire.put_i64(header.base_offset);
    wire.put_i32(size);
    wire.put_i32(header.leader_epoch);
    wire.put_i8(magic);
    wire.put_u32(header.crc);
    wire.put_i16(header.attributes);
    wire.put_i32(header.last_offset_delta);
    wire.put_i64(header.base_timestamp);
    wire.put_i64(header.max_timestamp);
    wire.put_i64(header.producer_id);
    wire.put_i16(header.producer_epoch);
    wire.put_i32(header.base_sequence);
    wire.put_i32(header.record_count);
    wire.freeze()
}

/// What reading one of Kafka's nullable fields gives.
#[derive(Debug, PartialEq)]
enum Field {
    /// Kafka's -1 sentinel.
    Absent,
    /// Any other negative value: an error.
    Invalid,
    Present(i64),
}

/// The model: -1 is absent, any other negative is invalid.
fn nullable(value: i64) -> Field {
    match value {
        -1 => Field::Absent,
        v if v < 0 => Field::Invalid,
        v => Field::Present(v),
    }
}

/// What an accessor actually gave, in the model's terms.
fn read<T>(result: Result<Option<T>, RecordError>, value: impl Fn(T) -> i64) -> Field {
    match result {
        Ok(None) => Field::Absent,
        Err(_) => Field::Invalid,
        Ok(Some(v)) => Field::Present(value(v)),
    }
}

/// The first frame of `bytes` as a v2 header, or `None` if no frame is complete.
fn frame_v2(bytes: Bytes) -> Option<Result<RecordBatch, RecordError>> {
    let mut frames = BatchFrames::new(bytes, MAX_RECORD_SIZE);
    let first = frames
        .next()?
        .and_then(alluvium_records::BatchFrame::into_v2);
    assert!(frames.next().is_none() && frames.partial_tail().is_none());
    Some(first)
}

/// Every attribute accessor against an independent bit model, for all 65 536 values:
/// what a strategy could only sample, an exhaustive loop covers.
#[test]
fn every_attribute_combination_reads_each_bit_independently() -> Result<(), RecordError> {
    let codecs = [
        CompressionType::None,
        CompressionType::Gzip,
        CompressionType::Snappy,
        CompressionType::Lz4,
        CompressionType::Zstd,
    ];
    let mut wire = BytesMut::zeroed(61);
    for attributes in i16::MIN..=i16::MAX {
        wire[21..23].copy_from_slice(&attributes.to_be_bytes());
        let batch = RecordBatch::view_header(wire.clone().freeze())?;
        let bit = |n: u32| attributes.cast_unsigned() >> n & 1 == 1;
        let id = usize::from(attributes.cast_unsigned() & 0x07);
        assert_eq!(batch.attributes(), attributes);
        assert_eq!(batch.compression_type().ok(), codecs.get(id).copied());
        let expected_type = if bit(3) {
            TimestampType::LogAppendTime
        } else {
            TimestampType::CreateTime
        };
        assert_eq!(batch.timestamp_type(), expected_type);
        assert_eq!(batch.is_transactional(), bit(4));
        assert_eq!(batch.is_control_batch(), bit(5));
        assert_eq!(batch.delete_horizon_ms().is_some(), bit(6));
    }
    Ok(())
}

proptest! {
    #[test]
    fn encoded_headers_read_back_through_framing(header in header()) {
        let batch = frame_v2(encode(&header, 2, 49)).unwrap().unwrap();
        let h = &header;
        prop_assert_eq!(batch.base_offset().ok().map(alluvium_types::Offset::get), (h.base_offset >= 0).then_some(h.base_offset));
        prop_assert_eq!(batch.declared_length(), 49);
        prop_assert_eq!(batch.magic(), 2);
        prop_assert_eq!(batch.checksum(), h.crc);
        prop_assert_eq!(batch.attributes(), h.attributes);
        prop_assert_eq!(batch.last_offset_delta(), h.last_offset_delta);
        prop_assert_eq!(batch.base_timestamp_ms(), h.base_timestamp);
        prop_assert_eq!(batch.max_timestamp_ms(), h.max_timestamp);

        let in_range = |n: i128| (h.base_offset >= 0 && (0..=i128::from(i64::MAX)).contains(&n)).then_some(n);
        let last = i128::from(h.base_offset) + i128::from(h.last_offset_delta);
        prop_assert_eq!(batch.last_offset().ok().map(|o| i128::from(o.get())), in_range(last));
        prop_assert_eq!(
            batch.next_offset().ok().map(|o| i128::from(o.get())),
            in_range(last).and_then(|_| in_range(last + 1))
        );
        prop_assert_eq!(batch.record_count().ok(), u32::try_from(h.record_count).ok());

        let epoch = |e: alluvium_types::LeaderEpoch| i64::from(e.get());
        prop_assert_eq!(read(batch.partition_leader_epoch(), epoch), nullable(i64::from(h.leader_epoch)));
        prop_assert_eq!(read(batch.producer_id(), alluvium_types::ProducerId::get), nullable(h.producer_id));
        let producer_epoch = |e: alluvium_types::ProducerEpoch| i64::from(e.get());
        prop_assert_eq!(read(batch.producer_epoch(), producer_epoch), nullable(i64::from(h.producer_epoch)));
        let sequence = |s: alluvium_types::Sequence| i64::from(s.get());
        prop_assert_eq!(read(batch.base_sequence(), sequence), nullable(i64::from(h.base_sequence)));
        prop_assert_eq!(batch.has_producer_id(), h.producer_id >= 0);
        let millis = alluvium_types::WallTime::as_millis;
        prop_assert_eq!(read(batch.base_timestamp(), millis), nullable(h.base_timestamp));
        prop_assert_eq!(read(batch.max_timestamp(), millis), nullable(h.max_timestamp));

        // A valid base gives Kafka's formula unless it is negative, which is an error.
        let expected_last_sequence = match nullable(i64::from(h.base_sequence)) {
            Field::Present(_) => match increment_sequence(h.base_sequence, h.last_offset_delta) {
                last if last >= 0 => Field::Present(i64::from(last)),
                _ => Field::Invalid,
            },
            other => other,
        };
        prop_assert_eq!(read(batch.last_sequence(), sequence), expected_last_sequence);
    }

    #[test]
    fn a_corrupt_length_or_magic_gives_the_documented_error(
        header in header(),
        small in i32::MIN..14,
        large in (MAX_RECORD_SIZE.cast_signed() + 1)..=i32::MAX,
        bad_magic in prop_oneof![i8::MIN..0, 3..=i8::MAX],
        legacy_magic in 0..=1_i8,
        undersized in 14..49_i32,
    ) {
        let first = |bytes| BatchFrames::new(bytes, MAX_RECORD_SIZE).next().expect("an error or a frame");

        let error = first(encode(&header, 2, small)).unwrap_err();
        prop_assert_eq!(&error, &RecordError::RecordSizeTooSmall { size: small });
        prop_assert_eq!(error.error_code(), ErrorCode::CorruptMessage);

        let error = first(encode(&header, 2, large)).unwrap_err();
        prop_assert_eq!(&error, &RecordError::RecordSizeTooLarge { size: large, max: MAX_RECORD_SIZE });
        prop_assert_eq!(error.error_code(), ErrorCode::CorruptMessage);

        let error = first(encode(&header, bad_magic, 49)).unwrap_err();
        prop_assert_eq!(&error, &RecordError::InvalidMagic { magic: bad_magic });
        prop_assert_eq!(error.error_code(), ErrorCode::CorruptMessage);

        let error = frame_v2(encode(&header, legacy_magic, 49)).unwrap().unwrap_err();
        let expected = RecordError::UnsupportedMagic { magic: legacy_magic, base_offset: header.base_offset };
        prop_assert_eq!(&error, &expected);
        prop_assert_eq!(error.error_code(), ErrorCode::InvalidRecord);

        // A complete v2 frame shorter than the fixed header; only its prefix is written.
        let total = usize::try_from(undersized).unwrap() + 12;
        let error = frame_v2(encode(&header, 2, undersized).slice(..total)).unwrap().unwrap_err();
        prop_assert_eq!(&error, &RecordError::BatchTooSmall { size: total });
        prop_assert_eq!(error.error_code(), ErrorCode::CorruptMessage);
    }
}
