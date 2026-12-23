//! Records in compressed batches: they read as the same records uncompressed do, each
//! rule of Kafka's stream iterators holds with its message, and the two iterators differ
//! only where Kafka's do.

#[cfg(test)]
mod wire;

use std::error::Error as _;

use alluvium_protocol::ErrorCode;
use alluvium_records::test_util::with_records;
use alluvium_records::{
    BatchBuilder, BatchOptions, Compression, DecompressionError, DecompressionLimits, NewRecord,
    RecordBatch, RecordError,
};
use alluvium_types::{CompressionType, Offset};
use proptest::collection::vec;
use proptest::prelude::*;

use wire::{WireBatch, WireRecord, sized, varint};

const CODECS: [CompressionType; 4] = [
    CompressionType::Gzip,
    CompressionType::Snappy,
    CompressionType::Lz4,
    CompressionType::Zstd,
];

/// A batch declaring `count` records whose data is `records`, compressed as it is, whether
/// or not it holds records.
#[cfg(test)]
fn compressed(codec: CompressionType, count: i32, records: &[u8]) -> RecordBatch {
    let data = match codec {
        CompressionType::None => records.to_vec(),
        CompressionType::Gzip => {
            use std::io::Write as _;
            let level = flate2::Compression::new(6);
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), level);
            encoder.write_all(records).unwrap();
            encoder.finish().unwrap()
        }
        CompressionType::Snappy => snap::raw::Encoder::new().compress_vec(records).unwrap(),
        CompressionType::Lz4 => {
            // Stored blocks: what matters here is what comes out.
            let mut frame = vec![0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82];
            for block in records.chunks(1 << 16) {
                let size = u32::try_from(block.len()).unwrap() | 0x8000_0000;
                frame.extend(size.to_le_bytes());
                frame.extend(block);
            }
            frame.extend([0; 4]);
            frame
        }
        CompressionType::Zstd => {
            let mut out = vec![0; zstd_safe::compress_bound(records.len())];
            let size = zstd_safe::compress(&mut out[..], records, 3).unwrap();
            out.truncate(size);
            out
        }
    };
    let header = WireBatch {
        attributes: i16::from(codec.id()),
        base_sequence: -1,
        count,
        ..WireBatch::default()
    };
    header.with_body(&data).unwrap()
}

/// Every item's offset delta, size and whether it has a key, or its error.
type Seen = Vec<Result<(i32, usize, bool), RecordError>>;

#[cfg(test)]
fn full(batch: &RecordBatch, limits: &DecompressionLimits) -> Seen {
    let records = batch.records(limits).unwrap();
    records
        .map(|r| r.map(|r| (r.offset_delta(), r.size_in_bytes(), r.key().is_some())))
        .collect()
}

#[cfg(test)]
fn partial(batch: &RecordBatch, limits: &DecompressionLimits) -> Seen {
    let records = batch.partial_records(limits).unwrap();
    records
        .map(|r| r.map(|r| (r.offset_delta(), r.size_in_bytes(), r.has_key())))
        .collect()
}

/// The last item of each iterator over `records` in a batch declaring `count`.
#[cfg(test)]
fn last_errors(count: i32, records: &[u8]) -> (String, String) {
    let limits = DecompressionLimits::default();
    let mut seen = Vec::new();
    for codec in CODECS {
        let batch = compressed(codec, count, records);
        let message = |seen: Seen| {
            let error = seen.last().unwrap().as_ref().unwrap_err();
            assert_eq!(error.error_code(), ErrorCode::InvalidRecord, "{error}");
            error.to_string()
        };
        seen.push((
            message(full(&batch, &limits)),
            message(partial(&batch, &limits)),
        ));
    }
    seen.dedup();
    assert_eq!(seen.len(), 1, "the codec makes no difference: {seen:?}");
    seen.remove(0)
}

#[test]
fn each_broken_record_has_kafkas_message() {
    let record = WireRecord {
        key: Some(b"key".to_vec()),
        value: Some(b"value".to_vec()),
        ..WireRecord::default()
    };
    let encoded = record.encode();
    let both = |message: &str| (message.to_owned(), message.to_owned());
    let premature = "Incorrect declared batch size, premature EOF reached";
    let structure = "Found invalid record structure";

    assert_eq!(last_errors(2, &encoded), both(premature));
    // Unlike in an uncompressed batch, a length of more than 5 bytes is the same error.
    assert_eq!(last_errors(1, &[0xff; 9]), both(premature));
    assert_eq!(
        last_errors(1, &[&encoded[..], &[0]].concat()),
        both("Incorrect declared batch size, records still remaining in file")
    );
    assert_eq!(
        last_errors(1, &varint(-7)),
        both("Invalid record size: -7 is negative.")
    );
    // The data ends inside the value: the full iterator misses the record, and the
    // partial one the field.
    assert_eq!(
        last_errors(1, &encoded[..encoded.len() - 3]),
        (
            "Invalid record size: expected 14 bytes in record payload, but the record payload reached EOF.".to_owned(),
            "Reached end of input stream before skipping all bytes. Remaining bytes:2".to_owned(),
        )
    );
    // It ends before the fields do.
    for length in 1..4 {
        assert_eq!(last_errors(1, &encoded[..length]).1, structure);
    }
    let headers = |bytes: &[u8]| sized(&[&[0, 0, 0, 1, 1][..], bytes].concat());
    assert_eq!(
        last_errors(1, &headers(&varint(-2))),
        both("Found invalid number of record headers -2")
    );
    assert_eq!(
        last_errors(1, &headers(&[2, 1, 0])),
        both("Invalid negative header key size -1")
    );
    // Only the full iterator has a body to compare the count with.
    assert_eq!(
        last_errors(1, &headers(&[20])),
        (
            "Found invalid number of record headers. 10 is larger than the remaining size of the buffer".to_owned(),
            structure.to_owned()
        )
    );
}

/// Kafka validates an append with the partial iterator, which doesn't compare a record's
/// length with its fields. So a broker accepts this batch, though no consumer can read it.
#[test]
fn the_partial_iterator_accepts_a_wrong_length_as_kafkas_does() {
    let limits = DecompressionLimits::default();
    let body = WireRecord::default().body();
    let too_long = i32::try_from(body.len()).unwrap() - 1;
    let encoded = [&varint(too_long)[..], &body].concat();
    for codec in CODECS {
        let batch = compressed(codec, 1, &encoded);
        assert!(matches!(
            full(&batch, &limits).as_slice(),
            [Err(RecordError::RecordStructure(_))]
        ));
        assert!(
            partial(&batch, &limits).iter().all(Result::is_ok),
            "{codec}"
        );
    }
    // An uncompressed batch has one iterator in Kafka, so both refuse it.
    let batch = compressed(CompressionType::None, 1, &encoded);
    assert_eq!(full(&batch, &limits), partial(&batch, &limits));
}

#[test]
fn the_record_limit_is_checked_against_the_declared_length() {
    let record = WireRecord {
        value: Some(vec![1; 1_000]),
        ..WireRecord::default()
    };
    let size = record.body().len();
    let exact = DecompressionLimits {
        max_record_bytes: u32::try_from(size).unwrap(),
        ..DecompressionLimits::default()
    };
    let below = DecompressionLimits {
        max_record_bytes: exact.max_record_bytes - 1,
        ..exact
    };
    for codec in CODECS {
        let batch = compressed(codec, 1, &record.encode());
        assert!(full(&batch, &exact)[0].is_ok() && partial(&batch, &exact)[0].is_ok());
        for seen in [full(&batch, &below), partial(&batch, &below)] {
            let [Err(error)] = seen.as_slice() else {
                panic!("{seen:?}")
            };
            assert_eq!(
                error.to_string(),
                format!(
                    "Invalid record size: {size} exceeds the configured maximum record size of {}.",
                    size - 1
                )
            );
            assert_eq!(error.error_code(), ErrorCode::InvalidRecord);
        }
    }
    // Kafka doesn't apply it to an uncompressed batch, which it has in memory already.
    let batch = compressed(CompressionType::None, 1, &record.encode());
    assert!(full(&batch, &below)[0].is_ok() && partial(&batch, &below)[0].is_ok());
}

#[test]
fn data_that_does_not_decompress_is_an_unknown_server_error() {
    let batch = compressed(CompressionType::None, 1, b"not compressed at all");
    for codec in CODECS {
        let mut bytes = batch.as_bytes().to_vec();
        bytes[22] = codec.id().cast_unsigned();
        bytes[7] = 42;
        let batch = RecordBatch::view_header(bytes.into()).unwrap();
        for seen in [
            full(&batch, &DecompressionLimits::default()),
            partial(&batch, &DecompressionLimits::default()),
        ] {
            let [Err(error)] = seen.as_slice() else {
                panic!("{codec}: {seen:?}")
            };
            assert_eq!(
                error.to_string(),
                "failed to decompress the records of the batch at base offset 42"
            );
            assert_eq!(error.error_code(), ErrorCode::UnknownServerError);
            assert!(
                error
                    .source()
                    .unwrap()
                    .to_string()
                    .contains(&codec.to_string())
            );
        }
    }
}

/// The trailer is only reached by looking for bytes after the last record.
#[test]
fn a_wrong_checksum_after_the_last_record_is_found() {
    let batch = compressed(CompressionType::Gzip, 1, &WireRecord::default().encode());
    let mut bytes = batch.as_bytes().to_vec();
    let crc = bytes.len() - 8;
    bytes[crc] ^= 1;
    let batch = RecordBatch::view_header(bytes.into()).unwrap();
    assert!(matches!(
        full(&batch, &DecompressionLimits::default()).as_slice(),
        [Err(RecordError::Decompression {
            error: DecompressionError::Gzip(_),
            ..
        })]
    ));
}

#[test]
fn a_batch_over_its_limit_is_an_invalid_record() {
    let limits = DecompressionLimits {
        max_batch_bytes: Some(100),
        ..DecompressionLimits::default()
    };
    let value = [0; 60];
    let record = NewRecord {
        value: Some(&value),
        ..NewRecord::default()
    };
    for codec in CODECS {
        let batch = with_records(Offset::ZERO, codec, &[record, record]);
        let seen = full(&batch, &limits);
        let error = seen.last().unwrap().as_ref().unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::InvalidRecord);
        assert_eq!(
            error.source().unwrap().to_string(),
            "the data decompresses to more than the limit of 100 bytes"
        );
    }
}

#[test]
fn an_empty_compressed_batch_is_not_decompressed() {
    let batch = compressed(CompressionType::None, 0, b"not compressed at all");
    let mut bytes = batch.as_bytes().to_vec();
    bytes[22] = CompressionType::Zstd.id().cast_unsigned();
    let batch = RecordBatch::view_header(bytes.into()).unwrap();
    assert_eq!(full(&batch, &DecompressionLimits::default()), []);
}

#[cfg(test)]
fn compression() -> impl Strategy<Value = Compression> {
    let defaults = proptest::sample::select(CODECS.map(Compression::from).to_vec());
    prop_oneof![
        3 => defaults,
        1 => prop_oneof![Just(-1), 1..=9_i32].prop_map(|level| Compression::gzip(level).unwrap()),
        1 => prop_oneof![Just(-131_072), -7..=22_i32]
            .prop_map(|level| Compression::zstd(level).unwrap()),
    ]
}

proptest! {
    /// Compressing changes nothing about the records, and both iterators agree on them.
    #[test]
    fn compressed_records_read_as_uncompressed_ones(
        compression in compression(),
        values in vec(
            prop_oneof![
                4 => vec(any::<u8>(), 0..100),
                2 => vec(0..3_u8, 0..5_000),
                1 => vec(any::<u8>(), 60_000..140_000),
            ],
            1..8,
        ),
    ) {
        let build = |compression: Compression| {
            let options = BatchOptions { compression, ..BatchOptions::new(Offset::ZERO) };
            let mut builder = BatchBuilder::new(options).unwrap();
            for (value, timestamp_ms) in values.iter().zip(1..) {
                let key = (value.len() % 2 == 0).then_some(&b"key"[..]);
                let record = NewRecord { timestamp_ms, key, value: Some(value), headers: &[] };
                builder.append(&record).unwrap();
            }
            builder.build().unwrap().unwrap()
        };
        let limits = DecompressionLimits::default();
        let batch = build(compression);
        prop_assert_eq!(batch.ensure_valid(), Ok(()));
        prop_assert_eq!(batch.compression_type(), Ok(compression.codec()));
        let plain = build(CompressionType::None.into());
        let read = |batch: &RecordBatch| -> Vec<_> { batch.records(&limits).unwrap().collect() };
        prop_assert!(read(&batch) == read(&plain));
        prop_assert_eq!(full(&batch, &limits), partial(&batch, &limits));
    }
}
