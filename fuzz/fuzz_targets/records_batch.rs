//! Frame arbitrary input with bounded reads and no lost bytes, then compare v2
//! layout reads with a sequential cursor independent of the layout table. Then rewrite
//! the timestamp and iterate the records: an error ends the iteration, and headers that
//! parsed once decode again.
#![no_main]

use alluvium_records::{
    BatchFrames, DecompressionLimits, RECORD_BATCH_OVERHEAD, RecordBatch, RecordError,
};
use alluvium_types::{
    CompressionType, LeaderEpoch, Offset, ProducerEpoch, ProducerId, Sequence, TimestampType,
    WallTime,
};
use bytes::{Buf, Bytes};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    let bytes = Bytes::copy_from_slice(input);
    let mut frames = BatchFrames::new(bytes.clone(), 65536);
    let mut rest = input;
    let mut corrupt = false;
    while let Some(frame) = frames.next() {
        let Ok(frame) = frame else {
            assert!(frames.next().is_none() && frames.partial_tail().is_none());
            corrupt = true;
            break;
        };
        let wire = frame.as_bytes();
        assert!(!wire.is_empty());
        rest = rest.strip_prefix(wire.as_ref()).unwrap();
        let mut prefix = wire.as_ref();
        prefix.advance(8);
        assert_eq!(
            usize::try_from(prefix.get_i32()).unwrap(),
            prefix.remaining()
        );
        let magic = wire[16].cast_signed();
        let size = wire.len();
        let base_offset = wire.as_ref().get_i64();
        match (magic, frame.into_v2()) {
            (
                0 | 1,
                Err(RecordError::UnsupportedMagic {
                    magic: actual,
                    base_offset: offset,
                }),
            ) => {
                assert_eq!((actual, offset), (magic, base_offset));
            }
            (2, Ok(batch)) => {
                assert!(size >= RECORD_BATCH_OVERHEAD);
                assert_eq!(batch.as_bytes().len(), size);
            }
            (2, Err(RecordError::BatchTooSmall { size: actual })) => {
                assert_eq!(size, actual);
                assert!(size < RECORD_BATCH_OVERHEAD);
            }
            _ => panic!("framed magic and dispatch disagree"),
        }
    }
    if !corrupt {
        assert_eq!(
            frames.partial_tail().map(Bytes::as_ref),
            (!rest.is_empty()).then_some(rest)
        );
    }
    let Ok(batch) = RecordBatch::view_header(bytes) else {
        assert!(input.len() < RECORD_BATCH_OVERHEAD);
        return;
    };
    assert_eq!(batch.as_bytes().as_ref(), input);
    // The summary is infallible on any header.
    let summary = format!("{batch:?}");
    assert!(summary.starts_with("RecordBatch(magic="));
    let mut cursor = input;
    let base_offset = cursor.get_i64();
    assert_eq!(
        batch.base_offset(),
        Offset::try_from(base_offset).map_err(Into::into)
    );
    assert_eq!(batch.declared_length(), cursor.get_i32());
    assert_eq!(
        batch.partition_leader_epoch(),
        LeaderEpoch::from_wire_nullable(cursor.get_i32()).map_err(Into::into)
    );
    assert_eq!(batch.magic(), cursor.get_i8());
    assert_eq!(batch.checksum(), cursor.get_u32());
    let attributes = cursor.get_i16();
    assert_eq!(batch.attributes(), attributes);
    let codec = i8::try_from(attributes & 0x07).unwrap();
    assert_eq!(
        batch.compression_type().ok(),
        CompressionType::from_id(codec).ok()
    );
    assert_eq!(
        batch.timestamp_type(),
        TimestampType::from_id(i32::from(attributes >> 3 & 1)).unwrap()
    );
    assert_eq!(batch.is_transactional(), attributes >> 4 & 1 == 1);
    assert_eq!(batch.is_control_batch(), attributes >> 5 & 1 == 1);
    let delta = cursor.get_i32();
    assert_eq!(batch.last_offset_delta(), delta);
    // In i128 nothing overflows, so this is an independent model of the checked sums.
    let last = i128::from(base_offset) + i128::from(delta);
    let in_range =
        |n: i128| (base_offset >= 0 && (0..=i128::from(i64::MAX)).contains(&n)).then_some(n);
    assert_eq!(
        batch.last_offset().ok().map(|o| i128::from(o.get())),
        in_range(last)
    );
    assert_eq!(
        batch.next_offset().ok().map(|o| i128::from(o.get())),
        in_range(last).and_then(|_| in_range(last + 1))
    );
    let base_timestamp = cursor.get_i64();
    assert_eq!(batch.base_timestamp_ms(), base_timestamp);
    assert_eq!(
        batch.delete_horizon_ms(),
        (attributes >> 6 & 1 == 1).then_some(base_timestamp)
    );
    let max_timestamp = cursor.get_i64();
    assert_eq!(batch.max_timestamp_ms(), max_timestamp);
    // -1 is absent, any other negative is rejected, the rest are wall times.
    let typed = |millis: i64| match millis {
        -1 => Some(None),
        m if m < 0 => None,
        m => Some(Some(m)),
    };
    let millis = |t: Option<WallTime>| t.map(WallTime::as_millis);
    assert_eq!(
        batch.base_timestamp().ok().map(millis),
        typed(base_timestamp)
    );
    assert_eq!(batch.max_timestamp().ok().map(millis), typed(max_timestamp));
    let producer_id = cursor.get_i64();
    assert_eq!(
        batch.producer_id(),
        ProducerId::from_wire_nullable(producer_id).map_err(Into::into)
    );
    assert_eq!(batch.has_producer_id(), producer_id >= 0);
    assert_eq!(
        batch.producer_epoch(),
        ProducerEpoch::from_wire_nullable(cursor.get_i16()).map_err(Into::into)
    );
    let base_sequence = cursor.get_i32();
    assert_eq!(
        batch.base_sequence(),
        Sequence::from_wire_nullable(base_sequence).map_err(Into::into)
    );
    // Kafka's incrementSequence, exact in i64 then wrapped once to a Java int.
    let (s, i, max) = (
        i64::from(base_sequence),
        i64::from(delta),
        i64::from(i32::MAX),
    );
    let java_int = |exact: i64| exact as i32;
    let kafka_last = if base_sequence > java_int(max - i) {
        java_int(i - (max - s) - 1)
    } else {
        java_int(s + i)
    };
    let expected_last = match base_sequence {
        -1 => Some(None),
        base if base < 0 => None,
        _ => Sequence::try_from(kafka_last).ok().map(Some),
    };
    assert_eq!(batch.last_sequence().ok(), expected_last);
    assert_eq!(
        batch.record_count().ok(),
        u32::try_from(cursor.get_i32()).ok()
    );
    // A new max timestamp seals the batch, whatever its CRC was before.
    let mut rewritten = batch.clone().into_mut();
    let moved = max_timestamp.wrapping_add(1);
    if rewritten
        .set_max_timestamp(TimestampType::LogAppendTime, moved)
        .is_ok()
    {
        let rewritten = rewritten.freeze();
        assert_eq!(rewritten.max_timestamp_ms(), moved);
        assert!(matches!(
            rewritten.ensure_valid(),
            Ok(()) | Err(RecordError::BatchTooSmall { .. })
        ));
    } else {
        assert!(codec > 4);
        assert_eq!(rewritten.freeze().as_bytes().as_ref(), input);
    }
    // Compressed records have a target of their own.
    if codec != 0 {
        return;
    }
    let Ok(mut records) = batch.records(&DecompressionLimits::default()) else {
        return;
    };
    let mut partial = batch
        .partial_records(&DecompressionLimits::default())
        .unwrap();
    let mut count = 0_u32;
    while let Some(record) = records.next() {
        count += 1;
        // The partial iterator returns the same records and errors.
        let passed_over = partial.next().unwrap();
        assert_eq!(
            passed_over.map(|p| (
                p.offset_delta(),
                p.timestamp_ms(),
                p.size_in_bytes(),
                p.has_key()
            )),
            record.clone().map(|r| {
                (
                    r.offset_delta(),
                    r.timestamp_ms(),
                    r.size_in_bytes(),
                    r.key().is_some(),
                )
            })
        );
        let Ok(record) = record else {
            assert!(records.next().is_none());
            return;
        };
        assert_eq!(record.headers().iter().count(), record.headers().len());
        // Every field is backed by input bytes.
        let headers = record.headers().iter();
        let held = headers.fold(0, |held, header| {
            held + header.key_bytes().len() + header.value().map_or(0, Bytes::len)
        }) + record.key().map_or(0, Bytes::len)
            + record.value().map_or(0, Bytes::len);
        assert!(held < record.size_in_bytes() && record.size_in_bytes() < input.len());
    }
    assert_eq!(batch.record_count(), Ok(count));
});
