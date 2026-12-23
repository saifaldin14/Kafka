//! Record parsing against hand-built bytes: each field, each length check with Kafka's
//! message, and how the iterator ends.

#[cfg(test)]
mod wire;

use std::error::Error as _;

use alluvium_protocol::ErrorCode;
use alluvium_records::{DecompressionLimits, Record, RecordBatch, RecordError};
use alluvium_types::{PayloadSummary, Sequence};
use bytes::Bytes;

use wire::{WireBatch, WireRecord, sized, varint};

fn batch_of(count: i32) -> WireBatch {
    WireBatch {
        base_sequence: -1,
        count,
        ..WireBatch::default()
    }
}

/// The only record of a batch holding `body`.
#[cfg(test)]
fn single(batch: &WireBatch, body: &[u8]) -> Result<Record, RecordError> {
    let mut records = batch
        .with_body(body)?
        .records(&DecompressionLimits::default())?;
    let record = records.next().expect("one item");
    assert!(records.next().is_none(), "one record, or one error");
    record
}

/// The error from one record made of `parts` after a correct length.
#[cfg(test)]
fn structure_error(parts: &[&[u8]]) -> RecordError {
    single(&batch_of(1), &sized(&parts.concat())).unwrap_err()
}

fn assert_invalid(error: &RecordError, message: &str) {
    assert_eq!(error.to_string(), message);
    assert_eq!(error.error_code(), ErrorCode::InvalidRecord, "{message}");
}

/// Attributes, timestamp delta and offset delta, each zero.
const PREFIX: &[u8] = &[0, 0, 0];

#[test]
fn fields_are_slices_of_the_batch_buffer() -> Result<(), RecordError> {
    let record = WireRecord {
        key: Some(b"key".to_vec()),
        value: Some(b"value".to_vec()),
        headers: vec![(b"name".to_vec(), Some(b"data".to_vec()))],
        ..WireRecord::default()
    };
    let batch = batch_of(1).with_body(&record.encode())?;
    let range = batch.as_bytes().as_ptr_range();
    let parsed = batch
        .records(&DecompressionLimits::default())?
        .next()
        .expect("a record")?;
    let header = parsed.headers().iter().next().expect("a header");
    for (slice, expected) in [
        (parsed.key(), "key"),
        (parsed.value(), "value"),
        (Some(header.key_bytes()), "name"),
        (header.value(), "data"),
    ] {
        let slice = slice.expect("not null");
        assert_eq!(slice, expected.as_bytes());
        let inner = slice.as_ptr_range();
        assert!(range.start <= inner.start && inner.end <= range.end);
    }
    assert_eq!(parsed.size_in_bytes(), record.encode().len());
    Ok(())
}

#[test]
fn unused_record_attributes_are_kept() -> Result<(), RecordError> {
    for attributes in [0, 1, i8::MAX, -1, i8::MIN] {
        let record = WireRecord {
            attributes,
            ..WireRecord::default()
        };
        assert_eq!(
            single(&batch_of(1), &record.encode())?.attributes(),
            attributes
        );
    }
    Ok(())
}

#[test]
fn timestamps_add_the_delta_with_java_wrapping() -> Result<(), RecordError> {
    for (base, delta, expected) in [
        (1000, 5, 1005),
        (1000, -1001, -1),
        (i64::MAX, 1, i64::MIN),
        (i64::MIN, -1, i64::MAX),
        (i64::MAX, i64::MAX, -2),
    ] {
        let record = WireRecord {
            timestamp_delta: delta,
            ..WireRecord::default()
        };
        let batch = WireBatch {
            base_timestamp: base,
            max_timestamp: 7,
            ..batch_of(1)
        };
        assert_eq!(single(&batch, &record.encode())?.timestamp_ms(), expected);
        let log_append = WireBatch {
            attributes: 0x08,
            ..batch
        };
        assert_eq!(single(&log_append, &record.encode())?.timestamp_ms(), 7);
    }
    Ok(())
}

#[test]
fn offsets_and_sequences_add_the_delta() -> Result<(), RecordError> {
    let read = |base_offset, base_sequence, offset_delta| {
        let record = WireRecord {
            offset_delta,
            ..WireRecord::default()
        };
        let batch = WireBatch {
            base_offset,
            base_sequence,
            ..batch_of(1)
        };
        single(&batch, &record.encode())
    };
    let record = read(100, 10, 3)?;
    assert_eq!((record.offset()?.get(), record.offset_delta()), (103, 3));
    assert_eq!(record.sequence()?.map(Sequence::get), Some(13));

    // From i32::MAX the sequence wraps to 0, so one more is 1.
    assert_eq!(
        read(0, i32::MAX, 2)?.sequence()?.map(Sequence::get),
        Some(1)
    );
    assert_eq!(read(0, -1, 3)?.sequence()?, None);
    // Any negative base sequence means none for a record, unlike the batch's own field.
    assert_eq!(read(0, -5, 3)?.sequence()?, None);

    // Kafka parses these malformed records; only reading the value is an error here.
    assert!(matches!(
        read(0, -1, -1)?.offset(),
        Err(RecordError::OffsetOverflow(_))
    ));
    assert!(matches!(
        read(i64::MAX, -1, 1)?.offset(),
        Err(RecordError::OffsetOverflow(_))
    ));
    assert!(matches!(
        read(-1, -1, 1)?.offset(),
        Err(RecordError::BaseOffset(_))
    ));
    assert!(matches!(
        read(0, i32::MAX, -5)?.sequence(),
        Err(RecordError::Identifier(_))
    ));
    Ok(())
}

#[test]
fn any_negative_length_is_null_and_differs_from_empty() -> Result<(), RecordError> {
    for null in [-1, -5, i32::MIN] {
        let null = varint(null);
        let body = [
            PREFIX,
            &null,
            &null,
            &[2], // one header
            &[2, b'h'],
            &null,
        ]
        .concat();
        let record = single(&batch_of(1), &sized(&body))?;
        assert_eq!((record.key(), record.value()), (None, None));
        let headers: Vec<_> = record.headers().iter().collect();
        assert_eq!(headers.len(), 1);
        assert_eq!((headers[0].key().as_ref(), headers[0].value()), ("h", None));
    }
    let empty = WireRecord {
        key: Some(Vec::new()),
        value: Some(Vec::new()),
        headers: vec![(Vec::new(), Some(Vec::new()))],
        ..WireRecord::default()
    };
    let record = single(&batch_of(1), &empty.encode())?;
    assert_eq!(record.key(), Some(&Bytes::new()));
    assert_eq!(record.value(), Some(&Bytes::new()));
    let header = record.headers().iter().next().expect("a header");
    assert_eq!(header.value(), Some(&Bytes::new()));
    Ok(())
}

#[test]
fn headers_keep_their_order_and_decode_keys_as_java_does() -> Result<(), RecordError> {
    let record = WireRecord {
        headers: vec![
            (b"same".to_vec(), Some(b"1".to_vec())),
            // An encoded surrogate: one replacement character in Java, three in
            // `String::from_utf8_lossy`.
            (vec![b'a', 0xED, 0xA0, 0x80], None),
            (b"same".to_vec(), Some(b"2".to_vec())),
        ],
        ..WireRecord::default()
    };
    let parsed = single(&batch_of(1), &record.encode())?;
    assert_eq!(parsed.headers().len(), 3);
    assert!(!parsed.headers().is_empty());
    let headers: Vec<_> = parsed
        .headers()
        .into_iter()
        .map(|header| (header.key().into_owned(), header.value().cloned()))
        .collect();
    assert_eq!(
        headers,
        [
            ("same".to_owned(), Some(Bytes::from_static(b"1"))),
            ("a\u{FFFD}".to_owned(), None),
            ("same".to_owned(), Some(Bytes::from_static(b"2"))),
        ]
    );
    Ok(())
}

#[test]
fn a_bad_record_length_gives_kafkas_message() {
    let error = single(&batch_of(1), &varint(-3)).unwrap_err();
    assert_invalid(&error, "Invalid record size: -3 is negative.");

    let error = single(&batch_of(1), &[varint(10).as_ref(), &[0; 4]].concat()).unwrap_err();
    assert_invalid(
        &error,
        "Invalid record size: expected 10 bytes in record payload, but instead the buffer has only 4 remaining bytes.",
    );

    let record = WireRecord::default().body();
    let read = record.len();
    for declared in [read - 1, read + 1] {
        let mut wire = varint(i32::try_from(declared).unwrap()).to_vec();
        wire.extend(&record);
        // Enough bytes that the length fits the buffer either way.
        wire.extend([0; 2]);
        let error = single(&batch_of(1), &wire).unwrap_err();
        assert_invalid(
            &error,
            &format!(
                "Invalid record size: expected to read {declared} bytes in record payload, but instead read {read}"
            ),
        );
    }
}

/// The length's own varint: Kafka reports its end as `InvalidRecordException`, but
/// lets the `IllegalArgumentException` for a sixth byte escape.
#[test]
fn a_broken_length_varint_has_two_codes() {
    let error = single(&batch_of(1), &[0x80]).unwrap_err();
    assert_invalid(
        &error,
        "Incorrect declared batch size, premature EOF reached",
    );
    // Exactly the five bytes, so nothing is left after the failed read.
    let error = single(&batch_of(1), &[0xff; 5]).unwrap_err();
    assert!(matches!(error, RecordError::RecordLengthTooLong(_)));
    assert_eq!(error.error_code(), ErrorCode::UnknownServerError);
    assert!(error.source().is_some());
}

#[test]
fn a_field_past_the_batch_or_a_long_varint_is_an_invalid_structure() {
    let long = [0xff; 10];
    for (what, parts) in [
        ("no attributes", vec![]),
        ("timestamp delta", vec![&[0][..], &long]),
        ("offset delta", vec![&[0, 0], &long[..5]]),
        ("key length", vec![PREFIX, &long[..5]]),
        ("key", vec![PREFIX, &[20]]),
        ("value", vec![PREFIX, &[1], &[20]]),
        ("header count", vec![PREFIX, &[1, 1], &long[..5]]),
        ("header key", vec![PREFIX, &[1, 1, 2], &[20]]),
        ("header value", vec![PREFIX, &[1, 1, 2], &[0], &[20]]),
        ("second header", vec![PREFIX, &[1, 1, 4], &[0, 0]]),
    ] {
        let error = structure_error(&parts);
        assert!(
            matches!(error, RecordError::RecordStructure(_)),
            "{what}: {error:?}"
        );
        assert_invalid(&error, "Found invalid record structure");
        assert!(error.source().is_some(), "{what}");
    }
}

#[test]
fn a_bad_header_count_or_key_length_gives_kafkas_message() {
    let error = structure_error(&[PREFIX, &[1, 1], &varint(-2)]);
    assert_invalid(&error, "Found invalid number of record headers -2");

    let huge = varint(i32::MAX);
    let error = structure_error(&[PREFIX, &[1, 1], &huge, &[0; 3]]);
    assert_invalid(
        &error,
        "Found invalid number of record headers. 2147483647 is larger than the remaining size of the buffer",
    );

    let error = structure_error(&[PREFIX, &[1, 1, 2], &varint(-1), &[0]]);
    assert_invalid(&error, "Invalid negative header key size -1");
}

/// Kafka reads fields against the rest of the batch, then compares sizes. A key that
/// runs into the next record is therefore a size mismatch, not a bad structure.
#[test]
fn a_field_running_into_the_next_record_is_a_size_mismatch() -> Result<(), RecordError> {
    let overrunning = [PREFIX, &[8], b"k"].concat(); // a 4-byte key, 1 byte in the body
    // Its length, attributes and timestamp delta finish the key, and its offset delta and
    // key length then read as a null value and no headers.
    let next = WireRecord {
        offset_delta: -1,
        key: Some(Vec::new()),
        ..WireRecord::default()
    };
    let body = [sized(&overrunning), next.encode()].concat();
    let mut records = batch_of(2)
        .with_body(&body)?
        .records(&DecompressionLimits::default())?;
    assert!(matches!(
        records.next(),
        Some(Err(RecordError::RecordSizeMismatch { size: 5, read: 10 }))
    ));
    assert!(records.next().is_none(), "an error ends the iteration");
    Ok(())
}

#[test]
fn iteration_checks_the_declared_count() -> Result<(), RecordError> {
    let body = [
        WireRecord::default().encode(),
        WireRecord {
            offset_delta: 1,
            ..WireRecord::default()
        }
        .encode(),
    ]
    .concat();
    let read = |count| -> Result<Vec<_>, RecordError> {
        Ok(batch_of(count)
            .with_body(&body)?
            .records(&DecompressionLimits::default())?
            .collect())
    };
    let offsets: Result<Vec<_>, _> = read(2)?
        .into_iter()
        .map(|record| record.map(|record| record.offset_delta()))
        .collect();
    assert_eq!(offsets?, [0, 1]);

    // One declared, two present: the leftover error takes the last record's place.
    let one = read(1)?;
    assert_eq!(one.len(), 1);
    assert_invalid(
        one[0].as_ref().unwrap_err(),
        "Incorrect declared batch size, records still remaining in file",
    );

    let three = read(3)?;
    assert_eq!(three.len(), 3);
    assert!(three[0].is_ok() && three[1].is_ok());
    assert_eq!(three[2], Err(RecordError::PrematureEnd));

    assert_eq!(
        batch_of(-1)
            .with_body(&body)?
            .records(&DecompressionLimits::default())
            .unwrap_err(),
        RecordError::InvalidRecordCount {
            count: -1,
            magic: 2
        }
    );
    // Kafka tests for zero before anything else, so leftovers and the codec don't matter.
    assert_eq!(read(0)?, []);
    let empty_unknown_codec = WireBatch {
        attributes: 7,
        ..batch_of(0)
    };
    assert_eq!(
        empty_unknown_codec
            .with_body(&body)?
            .records(&DecompressionLimits::default())?
            .count(),
        0
    );
    Ok(())
}

#[test]
fn an_unknown_codec_has_no_records() -> Result<(), RecordError> {
    let batch = WireBatch {
        attributes: 5,
        ..batch_of(1)
    };
    assert_eq!(
        batch
            .with_body(&[0; 8])?
            .records(&DecompressionLimits::default())
            .unwrap_err(),
        RecordError::UnknownCompressionCodec { id: 5 }
    );
    Ok(())
}

#[test]
fn debug_output_never_shows_keys_values_or_headers() -> Result<(), RecordError> {
    let record = WireRecord {
        key: Some(b"secret-key".to_vec()),
        value: Some(b"secret-value".to_vec()),
        headers: vec![(b"secret-name".to_vec(), Some(b"secret-data".to_vec()))],
        ..WireRecord::default()
    };
    let batch = batch_of(1).with_body(&record.encode())?;
    let mut records = batch.records(&DecompressionLimits::default())?;
    let before = format!("{records:?}");
    let parsed = records.next().expect("a record")?;
    let headers = parsed.headers();
    let shown = [
        before,
        format!("{parsed:?}"),
        format!("{headers:?} {:?}", headers.iter()),
        format!("{:?}", headers.iter().next()),
    ]
    .join("\n");
    assert!(!shown.contains("secret"), "{shown}");
    assert!(
        shown.contains(&format!("key: Some({:?})", PayloadSummary(b"secret-key"))),
        "{shown}"
    );
    assert!(shown.contains("headers: 1"), "{shown}");
    // Bytes prints as an escaped string or a byte list; neither form may appear.
    let bytes = format!("{:?}", b"secret-value");
    assert!(!shown.contains(bytes.trim_matches(['[', ']'])), "{shown}");
    Ok(())
}

/// The view, not the frame, decides where the records end.
#[test]
fn a_header_view_with_trailing_bytes_reports_them() -> Result<(), RecordError> {
    let batch = batch_of(1).with_body(&WireRecord::default().encode())?;
    let mut bytes = batch.as_bytes().to_vec();
    bytes.push(0);
    let view = RecordBatch::view_header(Bytes::from(bytes))?;
    assert_eq!(
        view.records(&DecompressionLimits::default())?.next(),
        Some(Err(RecordError::RecordsRemaining))
    );
    Ok(())
}
