//! Kafka framing boundaries, validation order, and recovery of the original slices.

use alluvium_protocol::ErrorCode;
use alluvium_records::{BatchFrames, RecordError};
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

#[test]
fn legacy_magic_needs_no_v2_fields_but_requires_a_complete_frame() {
    for (magic, size) in [(0, 14), (1, 22)] {
        let mut bytes = prefix(size, magic);
        bytes.resize(12 + usize::try_from(size).unwrap(), 0);
        let wire = bytes.freeze();
        let mut complete = BatchFrames::new(wire.clone(), 100);
        let error = complete.next().unwrap().unwrap().into_v2().unwrap_err();
        assert_eq!(
            error,
            RecordError::UnsupportedMagic {
                magic,
                base_offset: 37
            }
        );
        assert_eq!(error.error_code(), ErrorCode::InvalidRecord);
        let partial = wire.slice(..wire.len() - 1);
        let mut frames = BatchFrames::new(partial.clone(), 100);
        assert!(frames.next().is_none());
        assert_eq!(frames.partial_tail(), Some(&partial));
    }
}

#[test]
fn v2_dispatch_keeps_the_original_bytes() -> Result<(), RecordError> {
    let mut bytes = prefix(49, 2);
    bytes.resize(61, 0);
    let wire = bytes.freeze();
    let batch = BatchFrames::new(wire.clone(), 49)
        .next()
        .unwrap()?
        .into_v2()?;
    assert_eq!(batch.magic(), 2);
    assert_eq!(batch.as_bytes().as_ptr(), wire.as_ptr());
    Ok(())
}

#[test]
fn v2_minimum_uses_the_complete_frame_not_the_available_buffer() -> Result<(), RecordError> {
    let mut short = prefix(48, 2);
    short.resize(60, 0);
    let mut minimum = prefix(49, 2);
    minimum.resize(61, 0);
    let partial = minimum.clone().freeze().slice(..60);

    // The first frame is corrupt even though the buffer also contains the next frame.
    short.extend_from_slice(&minimum);
    short.extend_from_slice(&partial);
    let mut frames = BatchFrames::new(short.freeze(), 49);
    let error = frames.next().unwrap()?.into_v2().unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::CorruptMessage);
    assert_eq!(
        error.to_string(),
        "Record batch is corrupt (the size 60 is smaller than the minimum allowed overhead 61)"
    );
    assert_eq!(frames.next().unwrap()?.into_v2()?.as_bytes().len(), 61);
    assert!(frames.next().is_none());
    assert_eq!(frames.partial_tail(), Some(&partial));
    Ok(())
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
