//! Property tests for records (REC-0029): records with arbitrary fields, written by the
//! test-only encoder, parse back to the same fields; and on damaged input the full and
//! partial iterators return the same records and the same errors.
//!
//! Proptest persists each failing case beside this file, in
//! `tests/record_properties.proptest-regressions`; commit that file with the fix.

#[cfg(test)]
mod wire;

use alluvium_records::{DecompressionLimits, Record, RecordBatch, RecordError, increment_sequence};
use alluvium_types::strategies::adversarial::{VarintShape, bad_varint, truncated};
use alluvium_types::strategies::{boundary_i8, boundary_i32, boundary_i64, bytes_up_to};
use alluvium_types::{Offset, Sequence};
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;
use proptest::sample::Index;

use wire::{WireBatch, WireRecord};

/// Mostly short, sometimes past the 63- and 8191-byte limits where a length varint grows.
fn field() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![8 => bytes_up_to(70), 1 => bytes_up_to(9_000)]
}

fn record() -> impl Strategy<Value = WireRecord> {
    (
        boundary_i8(),
        boundary_i64(),
        boundary_i32(),
        option::of(field()),
        option::of(field()),
        vec((bytes_up_to(20), option::of(bytes_up_to(70))), 0..6),
    )
        .prop_map(
            |(attributes, timestamp_delta, offset_delta, key, value, headers)| WireRecord {
                attributes,
                timestamp_delta,
                offset_delta,
                key,
                value,
                headers,
            },
        )
}

/// A batch header over any base values, with its codec bits zero and any timestamp type.
fn header() -> impl Strategy<Value = WireBatch> {
    (
        boundary_i64(),
        any::<bool>(),
        boundary_i64(),
        boundary_i64(),
        boundary_i32(),
    )
        .prop_map(
            |(base_offset, log_append, base_timestamp, max_timestamp, base_sequence)| WireBatch {
                base_offset,
                attributes: if log_append { 0x08 } else { 0 },
                base_timestamp,
                max_timestamp,
                base_sequence,
                count: 0,
            },
        )
}

fn encode(records: &[WireRecord]) -> Vec<u8> {
    records.iter().flat_map(WireRecord::encode).collect()
}

/// The fields `record` holds, as the encoder takes them; the timestamp delta can't be
/// read back.
fn fields(record: &Record, timestamp_delta: i64) -> WireRecord {
    WireRecord {
        attributes: record.attributes(),
        timestamp_delta,
        offset_delta: record.offset_delta(),
        key: record.key().map(|key| key.to_vec()),
        value: record.value().map(|value| value.to_vec()),
        headers: record
            .headers()
            .iter()
            .map(|header| {
                (
                    header.key_bytes().to_vec(),
                    header.value().map(|value| value.to_vec()),
                )
            })
            .collect(),
    }
}

/// What both iterators must agree on for each item.
type Position = Result<(i32, i64, usize, i8, bool), RecordError>;

fn positions(batch: &RecordBatch) -> Result<(Vec<Position>, Vec<Position>), RecordError> {
    let full = batch
        .records(&DecompressionLimits::default())?
        .map(|record| {
            record.map(|r| {
                (
                    r.offset_delta(),
                    r.timestamp_ms(),
                    r.size_in_bytes(),
                    r.attributes(),
                    r.key().is_some(),
                )
            })
        });
    let partial = batch
        .partial_records(&DecompressionLimits::default())?
        .map(|record| {
            record.map(|r| {
                (
                    r.offset_delta(),
                    r.timestamp_ms(),
                    r.size_in_bytes(),
                    r.attributes(),
                    r.has_key(),
                )
            })
        });
    Ok((full.collect(), partial.collect()))
}

proptest! {
    #[test]
    fn encoded_records_parse_back(header in header(), records in vec(record(), 0..5)) {
        let header = WireBatch { count: i32::try_from(records.len()).unwrap(), ..header };
        let batch = header.with_body(&encode(&records)).unwrap();
        let parsed: Vec<Record> = batch.records(&DecompressionLimits::default()).unwrap().collect::<Result<_, _>>().unwrap();
        prop_assert_eq!(parsed.len(), records.len());
        for (parsed, written) in parsed.iter().zip(&records) {
            prop_assert_eq!(&fields(parsed, written.timestamp_delta), written);
            prop_assert_eq!(parsed.size_in_bytes(), written.encode().len());

            let timestamp = if header.attributes == 0 {
                header.base_timestamp.wrapping_add(written.timestamp_delta)
            } else {
                header.max_timestamp
            };
            prop_assert_eq!(parsed.timestamp_ms(), timestamp);

            // In i128 nothing overflows, so this is independent of the checked sum.
            let offset = i128::from(header.base_offset) + i128::from(written.offset_delta);
            let offset = i64::try_from(offset).ok().filter(|_| header.base_offset >= 0);
            prop_assert_eq!(parsed.offset().ok(), offset.and_then(|o| Offset::try_from(o).ok()));

            let sequence = increment_sequence(header.base_sequence, written.offset_delta);
            let sequence = (header.base_sequence >= 0).then_some(sequence);
            match parsed.sequence() {
                Ok(read) => prop_assert_eq!(read.map(Sequence::get), sequence),
                Err(_) => prop_assert!(sequence.is_some_and(|sequence| sequence < 0)),
            }
        }
        let (full, partial) = positions(&batch).unwrap();
        prop_assert_eq!(full, partial);
    }

    #[test]
    fn both_iterators_agree_on_damaged_records(
        header in header(),
        records in vec(record(), 1..4),
        damage in vec((any::<Index>(), any::<u8>()), 0..4),
        miscount in -1..=1_i32,
    ) {
        let mut body = encode(&records);
        for (at, byte) in damage {
            let at = at.index(body.len());
            body[at] = byte;
        }
        let count = i32::try_from(records.len()).unwrap() + miscount;
        let batch = WireBatch { count, ..header }.with_body(&body).unwrap();
        let (full, partial) = positions(&batch).unwrap();
        prop_assert_eq!(&full, &partial);
        // Only the last item can be an error.
        prop_assert!(full.iter().rev().skip(1).all(Result::is_ok));
    }

    #[test]
    fn records_cut_short_are_an_error(
        cut in record().prop_flat_map(|record| truncated(record.encode())),
    ) {
        let batch = WireBatch { count: 1, ..WireBatch::default() }.with_body(&cut).unwrap();
        let (full, partial) = positions(&batch).unwrap();
        prop_assert!(matches!(
            full.as_slice(),
            [Err(RecordError::PrematureEnd | RecordError::RecordTruncated { .. })]
        ), "{:?}", full);
        prop_assert_eq!(full, partial);
    }

    /// An odd varint in the record length: overlong is read, as in Kafka, and the other
    /// shapes have the two errors Kafka's iterator tells apart.
    #[test]
    fn odd_length_varints_are_read_as_kafka_reads_them((varint, shape) in bad_varint(5)) {
        let batch = WireBatch { count: 1, ..WireBatch::default() }.with_body(&varint).unwrap();
        let item = batch.records(&DecompressionLimits::default()).unwrap().next().unwrap();
        match shape {
            VarintShape::Overlong => prop_assert!(!matches!(
                item,
                Err(RecordError::PrematureEnd | RecordError::RecordLengthTooLong(_))
            )),
            VarintShape::TooLong => {
                prop_assert!(matches!(item, Err(RecordError::RecordLengthTooLong(_))));
            }
            VarintShape::Unterminated => prop_assert_eq!(item, Err(RecordError::PrematureEnd)),
        }
    }
}
