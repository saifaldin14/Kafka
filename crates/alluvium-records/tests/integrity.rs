//! CRC validation and in-place header rewrites, on batches from the test-only encoder.

#[cfg(test)]
mod wire;

use alluvium_protocol::ErrorCode;
use alluvium_records::{RecordBatch, RecordError, crc32c};
use alluvium_types::strategies::{boundary_i16, boundary_i32, boundary_i64};
use alluvium_types::{LeaderEpoch, Offset, TimestampType};
use bytes::Bytes;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::Index;

use wire::{WireBatch, WireRecord};

/// `bytes` with `value` at `at`.
#[cfg(test)]
fn patched(bytes: &Bytes, at: usize, value: &[u8]) -> Bytes {
    let mut bytes = bytes.to_vec();
    bytes[at..at + value.len()].copy_from_slice(value);
    Bytes::from(bytes)
}

/// A batch with this body, attributes and last offset delta, and the right CRC, written
/// here at its offset in the layout.
#[cfg(test)]
fn sealed(body: &[u8], attributes: i16, last_offset_delta: i32) -> RecordBatch {
    let header = WireBatch {
        attributes,
        max_timestamp: 1_000,
        count: 1,
        ..WireBatch::default()
    };
    let batch = header.with_body(body).unwrap();
    let bytes = patched(batch.as_bytes(), 23, &last_offset_delta.to_be_bytes());
    let crc = crc32c(&bytes[21..]);
    RecordBatch::view_header(patched(&bytes, 17, &crc.to_be_bytes())).unwrap()
}

/// The bytes of a batch that differ from `before`.
#[cfg(test)]
fn changed(before: &Bytes, after: &RecordBatch) -> Vec<usize> {
    let after = after.as_bytes();
    assert_eq!(before.len(), after.len());
    (0..before.len())
        .filter(|&at| before[at] != after[at])
        .collect()
}

#[test]
fn a_wrong_crc_names_both_values_and_the_batch() {
    let batch = sealed(&WireRecord::default().encode(), 0, 0);
    assert_eq!(batch.ensure_valid(), Ok(()));
    let computed = batch.checksum();
    // The top bit set: the CRC is unsigned in the message, as in Kafka.
    let corrupt = patched(batch.as_bytes(), 17, &0xffff_fffe_u32.to_be_bytes());
    let corrupt = patched(&corrupt, 0, &42_i64.to_be_bytes());
    let corrupt = RecordBatch::view_header(corrupt).unwrap();
    assert!(!corrupt.is_valid());
    let error = corrupt.ensure_valid().unwrap_err();
    assert_eq!(
        error,
        RecordError::CorruptRecord {
            base_offset: 42,
            stored: 0xffff_fffe,
            computed
        }
    );
    assert_eq!(
        error.to_string(),
        format!("Record is corrupt (stored crc = 4294967294, computed crc = {computed})")
    );
    assert_eq!(error.error_code(), ErrorCode::CorruptMessage);
}

/// Only a view that was never framed can declare less than its header.
#[test]
fn a_declared_size_below_the_header_is_too_small() {
    let batch = sealed(&[], 0, 0);
    for (declared, size) in [(48, 60), (0, 12), (-1, 0), (i32::MIN, 0)] {
        let bytes = patched(batch.as_bytes(), 8, &i32::to_be_bytes(declared));
        assert_eq!(
            RecordBatch::view_header(bytes).unwrap().ensure_valid(),
            Err(RecordError::BatchTooSmall { size })
        );
    }
}

#[test]
fn a_rewrite_never_reaches_other_handles_on_the_buffer() {
    let batch = sealed(&WireRecord::default().encode(), 0, 0);
    let request = batch.as_bytes().clone();
    let before = request.to_vec();
    let mut rewritten = batch.into_mut();
    rewritten
        .set_last_offset(Offset::try_from(77).unwrap())
        .unwrap();
    let rewritten = rewritten.freeze();
    assert_eq!(rewritten.base_offset().unwrap().get(), 77);
    assert_eq!(request, before);

    // The only handle on the buffer: the rewrite stays in place.
    let address = rewritten.as_bytes().as_ptr();
    assert_eq!(rewritten.into_mut().freeze().as_bytes().as_ptr(), address);
}

#[test]
fn a_base_offset_out_of_range_is_refused() {
    for (last_offset_delta, last) in [(5, 4), (i32::MAX, 0), (-1, i64::MAX)] {
        let batch = sealed(&[], 0, last_offset_delta);
        let before = batch.as_bytes().clone();
        let mut batch = batch.into_mut();
        let error = batch
            .set_last_offset(Offset::try_from(last).unwrap())
            .unwrap_err();
        assert!(matches!(error, RecordError::OffsetOverflow(_)), "{error:?}");
        assert_eq!(changed(&before, &batch.freeze()), []);
    }
}

#[test]
fn an_unchanged_timestamp_writes_nothing_even_over_a_wrong_crc() {
    // Reserved bits, an unknown codec and a wrong CRC: none is looked at.
    let batch = sealed(&[], 0x7f8f_u16.cast_signed(), 0);
    let bytes = patched(batch.as_bytes(), 17, &[1, 2, 3, 4]);
    let mut batch = RecordBatch::view_header(bytes.clone()).unwrap().into_mut();
    batch
        .set_max_timestamp(TimestampType::LogAppendTime, 1_000)
        .unwrap();
    assert_eq!(changed(&bytes, &batch.freeze()), []);
}

#[test]
fn a_changed_timestamp_needs_a_known_codec() {
    let batch = sealed(&[], 5, 0);
    let before = batch.as_bytes().clone();
    let mut batch = batch.into_mut();
    assert_eq!(
        batch.set_max_timestamp(TimestampType::CreateTime, 1),
        Err(RecordError::UnknownCompressionCodec { id: 5 })
    );
    assert_eq!(changed(&before, &batch.freeze()), []);
}

proptest! {
    #[test]
    fn the_crc_covers_exactly_the_bytes_after_it(
        body in vec(any::<u8>(), 0..200),
        attributes in boundary_i16(),
        base_offset in boundary_i64(),
        length in 49..=i32::MAX,
        leader_epoch in boundary_i32(),
        flip in any::<Index>(),
    ) {
        let batch = sealed(&body, attributes, 0);
        prop_assert!(batch.is_valid());
        let bytes = patched(batch.as_bytes(), 0, &base_offset.to_be_bytes());
        let bytes = patched(&bytes, 8, &length.to_be_bytes());
        let bytes = patched(&bytes, 12, &leader_epoch.to_be_bytes());
        prop_assert!(RecordBatch::view_header(bytes.clone()).unwrap().is_valid());

        // Any one bit of the CRC or of what it covers.
        let bit = 17 * 8 + flip.index((bytes.len() - 17) * 8);
        let flipped = bytes[bit / 8] ^ (1 << (bit % 8));
        let bytes = patched(&bytes, bit / 8, &[flipped]);
        prop_assert!(!RecordBatch::view_header(bytes).unwrap().is_valid());
    }

    #[test]
    fn assigning_offset_and_epoch_leaves_the_rest_alone(
        body in vec(any::<u8>(), 0..200),
        attributes in boundary_i16(),
        delta in 0..=i32::MAX,
        base in 0..=i64::MAX - i64::from(i32::MAX),
        epoch in 0..=i32::MAX,
    ) {
        let batch = sealed(&body, attributes, delta);
        let before = batch.as_bytes().clone();
        let mut batch = batch.into_mut();
        let last = Offset::try_from(base + i64::from(delta)).unwrap();
        batch.set_last_offset(last).unwrap();
        batch.set_partition_leader_epoch(LeaderEpoch::try_from(epoch).unwrap());
        let batch = batch.freeze();
        prop_assert_eq!(batch.last_offset(), Ok(last));
        prop_assert_eq!(batch.base_offset().unwrap().get(), base);
        prop_assert_eq!(batch.partition_leader_epoch().unwrap().map(LeaderEpoch::get), Some(epoch));
        // The reserved attribute bits and the CRC among them.
        prop_assert!(changed(&before, &batch).into_iter().all(|at| at < 8 || (12..16).contains(&at)));
        prop_assert!(batch.is_valid());
    }

    #[test]
    fn a_new_timestamp_reseals_the_batch_and_clears_the_reserved_bits(
        body in vec(any::<u8>(), 0..200),
        attributes in boundary_i16(),
        log_append in any::<bool>(),
        max_timestamp in boundary_i64(),
    ) {
        prop_assume!(attributes & 7 <= 4);
        let batch = sealed(&body, attributes, 0);
        let before = batch.as_bytes().clone();
        let timestamp_type = if log_append { TimestampType::LogAppendTime } else { TimestampType::CreateTime };
        let unchanged = batch.timestamp_type() == timestamp_type && max_timestamp == 1_000;
        let mut batch = batch.into_mut();
        batch.set_max_timestamp(timestamp_type, max_timestamp).unwrap();
        let batch = batch.freeze();
        prop_assert_eq!(batch.timestamp_type(), timestamp_type);
        prop_assert_eq!(batch.max_timestamp_ms(), max_timestamp);
        prop_assert!(batch.is_valid());
        let expected = if unchanged {
            attributes
        } else {
            attributes & 0x77 | if log_append { 8 } else { 0 }
        };
        prop_assert_eq!(batch.attributes(), expected);
        prop_assert!(changed(&before, &batch).into_iter().all(|at| (17..23).contains(&at) || (35..43).contains(&at)));
    }
}
