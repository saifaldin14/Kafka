//! Producer fields: whether a batch has a producer id, and its last sequence, against an
//! independent model of Kafka's Java `int` arithmetic.

use alluvium_records::{RecordBatch, RecordError, increment_sequence};
use alluvium_types::Sequence;
use bytes::BytesMut;
use proptest::prelude::*;

/// What Java's `int` arithmetic leaves of an exact sum: its low 32 bits, two's complement.
#[expect(
    clippy::cast_possible_truncation,
    reason = "truncating to 32 bits is exactly how a Java int wraps"
)]
fn java_int(exact: i64) -> i32 {
    exact as i32
}

/// Kafka's `incrementSequence`, computed exactly in `i64` and wrapped once at the end.
/// Wrapping commutes with addition, so this equals Java's step-by-step wrapping.
fn model(sequence: i32, increment: i32) -> i32 {
    let (s, i, max) = (
        i64::from(sequence),
        i64::from(increment),
        i64::from(i32::MAX),
    );
    if sequence > java_int(max - i) {
        java_int(i - (max - s) - 1)
    } else {
        java_int(s + i)
    }
}

/// A header with the producer id at 43, last offset delta at 23 and base sequence at 53.
fn with_producer(
    producer_id: i64,
    base_sequence: i32,
    delta: i32,
) -> Result<RecordBatch, RecordError> {
    let mut wire = BytesMut::zeroed(61);
    wire[23..27].copy_from_slice(&delta.to_be_bytes());
    wire[43..51].copy_from_slice(&producer_id.to_be_bytes());
    wire[53..57].copy_from_slice(&base_sequence.to_be_bytes());
    RecordBatch::view_header(wire.freeze())
}

#[test]
fn increment_wraps_from_max_to_zero() {
    for (sequence, increment, expected) in [
        (7, 3, 10),
        (0, i32::MAX, i32::MAX),
        (i32::MAX, 1, 0),
        (i32::MAX - 2, 5, 2),
        (i32::MAX, i32::MAX, i32::MAX - 1),
        // Only malformed input has a negative increment; Kafka's formula then goes
        // negative, and so does this.
        (i32::MAX, -1, -2),
    ] {
        assert_eq!(
            increment_sequence(sequence, increment),
            expected,
            "{sequence} + {increment}"
        );
    }
}

#[test]
fn has_producer_id_iff_the_raw_id_is_not_negative() -> Result<(), RecordError> {
    for (producer_id, has) in [
        (i64::MIN, false),
        (-2, false),
        (-1, false),
        (0, true),
        (i64::MAX, true),
    ] {
        assert_eq!(
            with_producer(producer_id, -1, 0)?.has_producer_id(),
            has,
            "{producer_id}"
        );
    }
    Ok(())
}

#[test]
fn last_sequence_rejects_a_negative_result() -> Result<(), RecordError> {
    assert_eq!(with_producer(0, -1, 5)?.last_sequence()?, None);
    assert_eq!(
        with_producer(0, i32::MAX, 1)?.last_sequence()?,
        Some(Sequence::ZERO)
    );
    // A negative delta can drive Kafka's formula negative (here to -2); that is an
    // error, never a sequence and never "no sequence".
    let negative = with_producer(0, i32::MAX, -1)?.last_sequence();
    assert!(matches!(negative, Err(RecordError::Identifier(_))));
    Ok(())
}

proptest! {
    #[test]
    fn increment_matches_kafkas_int_formula(sequence: i32, increment: i32) {
        prop_assert_eq!(increment_sequence(sequence, increment), model(sequence, increment));
    }

    #[test]
    fn increment_agrees_with_sequence_wrapping_for_valid_inputs(
        sequence in 0..=i32::MAX,
        increment in 0..=i32::MAX,
    ) {
        let wrapped = Sequence::try_from(sequence).unwrap().wrapping_add(increment.unsigned_abs());
        prop_assert_eq!(increment_sequence(sequence, increment), wrapped.get());
    }

    #[test]
    fn last_sequence_matches_kafkas_last_sequence(base: i32, delta: i32) {
        let actual = with_producer(0, base, delta).unwrap().last_sequence();
        match base {
            -1 => prop_assert_eq!(actual, Ok(None)),
            base if base < 0 => prop_assert!(matches!(actual, Err(RecordError::Identifier(_)))),
            base => match model(base, delta) {
                // The doc claims a valid base never yields Kafka's NO_SEQUENCE.
                -1 => prop_assert!(false, "base {} delta {} gives -1", base, delta),
                last if last >= 0 => prop_assert_eq!(actual.unwrap().map(Sequence::get), Some(last)),
                _ => prop_assert!(matches!(actual, Err(RecordError::Identifier(_)))),
            },
        }
    }
}
