//! Kafka framing boundaries, validation order, and recovery of the original slices.

use alluvium_protocol::ErrorCode;
use alluvium_records::BatchFrames;
use bytes::{BufMut as _, BytesMut};
use proptest::prelude::*;

fn prefix(size: i32, magic: i8) -> BytesMut {
    let mut bytes = BytesMut::new();
    bytes.put_i64(37);
    bytes.put_i32(size);
    bytes.put_i32(-1);
    bytes.put_i8(magic);
    bytes
}

#[test]
fn reports_corruption_as_soon_as_the_offending_field_is_available() {
    for (size, magic, available, message) in [
        (
            -1,
            2,
            12,
            "Record size -1 is less than the minimum record overhead (14)",
        ),
        (
            13,
            -1,
            17,
            "Record size 13 is less than the minimum record overhead (14)",
        ),
        (
            101,
            2,
            12,
            "Record size 101 exceeds the largest allowable message size (100).",
        ),
        (100, -1, 17, "Invalid magic found in record: -1"),
        (100, 3, 17, "Invalid magic found in record: 3"),
    ] {
        let input = prefix(size, magic).freeze().slice(..available);
        let mut frames = BatchFrames::new(input, 100);
        let error = frames.next().unwrap().unwrap_err();
        assert_eq!(error.to_string(), message);
        assert_eq!(error.error_code(), ErrorCode::CorruptMessage);
        assert!(frames.next().is_none());
        assert!(frames.partial_tail().is_none());
    }
}

#[test]
fn partial_input_is_neither_corruption_nor_clean_eof() {
    for (size, magic, n) in [(13, 2, 11), (14, -1, 16), (i32::MAX, 2, 17)] {
        let bytes = prefix(size, magic).freeze().slice(..n);
        let mut frames = BatchFrames::new(bytes.clone(), i32::MAX.unsigned_abs());
        assert!(frames.next().is_none());
        let tail = frames.partial_tail().unwrap();
        assert_eq!(tail, &bytes);
        assert_eq!(tail.as_ptr(), bytes.as_ptr());
        assert!(frames.next().is_none());
    }
    for magic in 0..=2 {
        let mut input = prefix(14, magic);
        input.resize(26, 0);
        let mut frames = BatchFrames::new(input.freeze(), 14);
        assert_eq!(frames.next().unwrap().unwrap().as_bytes().len(), 26);
        assert!(frames.next().is_none());
        assert!(frames.partial_tail().is_none());
    }
}

proptest! {
    #[test]
    fn splits_complete_frames_and_preserves_the_exact_tail(
        bodies in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..96), 0..12),
        tail_len in 0..61usize,
    ) {
        let mut stream = BytesMut::new();
        let mut expected = Vec::new();
        for body in bodies {
            let mut frame = prefix(49 + i32::try_from(body.len()).unwrap(), 2);
            frame.resize(61, 0);
            frame.put_slice(&body);
            stream.put_slice(&frame);
            expected.push(frame.freeze());
        }
        let mut last = prefix(49, 2);
        last.resize(61, 0);
        stream.put_slice(&last[..tail_len]);
        let mut remaining = stream.freeze();
        let mut frames = BatchFrames::new(remaining.clone(), 144);
        for frame in expected {
            let actual = frames.next().unwrap().unwrap();
            prop_assert_eq!(actual.as_bytes(), &frame);
            prop_assert_eq!(actual.as_bytes().as_ptr(), remaining.as_ptr());
            remaining = remaining.slice(frame.len()..);
        }
        prop_assert!(frames.next().is_none());
        prop_assert_eq!(frames.partial_tail(), (!remaining.is_empty()).then_some(&remaining));
    }
}
