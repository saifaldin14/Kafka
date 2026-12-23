//! `BatchBuilder`: each header field, each rule with its error, and batches that parse
//! back.

use alluvium_records::test_util::{
    with_idempotent_records, with_records, with_transactional_records,
};
use alluvium_records::{
    BatchBuilder, BatchFrame, BatchFrames, BatchOptions, BatchProducer, BatchTimestamps,
    BuildError, NewHeader, NewRecord, RecordBatch,
};
use alluvium_types::{
    CompressionType, LeaderEpoch, Offset, ProducerEpoch, ProducerId, Sequence, TimestampType,
    WallTime,
};

#[cfg(test)]
fn offset(value: i64) -> Offset {
    Offset::try_from(value).unwrap()
}

#[cfg(test)]
fn producer(base_sequence: Option<i32>) -> BatchProducer {
    BatchProducer {
        id: ProducerId::try_from(9).unwrap(),
        epoch: ProducerEpoch::try_from(2).unwrap(),
        base_sequence: base_sequence.map(|sequence| Sequence::try_from(sequence).unwrap()),
    }
}

/// The batch as a reader of the wire sees it: framed, and with a valid CRC.
#[cfg(test)]
fn built(builder: BatchBuilder) -> RecordBatch {
    let batch = builder.build().unwrap().expect("records were appended");
    let mut frames = BatchFrames::new(batch.as_bytes().clone(), u32::MAX);
    let read_back = frames
        .next()
        .expect("a complete frame")
        .and_then(BatchFrame::into_v2)
        .unwrap();
    assert!(frames.next().is_none() && frames.partial_tail().is_none());
    assert_eq!(read_back.ensure_valid(), Ok(()));
    read_back
}

#[cfg(test)]
fn at(timestamp_ms: i64) -> NewRecord<'static> {
    NewRecord {
        timestamp_ms,
        ..NewRecord::default()
    }
}

#[test]
fn every_option_reaches_its_header_field() {
    let mut builder = BatchBuilder::new(BatchOptions {
        producer: Some(producer(Some(40))),
        is_transactional: true,
        partition_leader_epoch: Some(LeaderEpoch::try_from(6).unwrap()),
        ..BatchOptions::new(offset(100))
    })
    .unwrap();
    // Out of order timestamps: the first is the base, the largest the max.
    for (at_offset, timestamp_ms) in [(101, 50), (104, 70), (105, 20)] {
        builder
            .append_with_offset(offset(at_offset), &at(timestamp_ms))
            .unwrap();
    }
    let batch = built(builder);
    assert_eq!(
        batch.to_string(),
        format!(
            "RecordBatch(magic=2, offsets=[100, 105], count=3, producerId=9, producerEpoch=2, \
             sequence=[40, 45], partitionLeaderEpoch=6, isTransactional=true, \
             isControlBatch=false, compression=none, timestampType=CreateTime, crc={})",
            batch.checksum()
        )
    );
    assert_eq!(
        (batch.base_timestamp_ms(), batch.max_timestamp_ms()),
        (50, 70)
    );
    assert_eq!(batch.delete_horizon_ms(), None);
    let records: Vec<_> = batch
        .records()
        .unwrap()
        .map(|record| record.unwrap())
        .map(|record| (record.offset().unwrap().get(), record.timestamp_ms()))
        .collect();
    assert_eq!(records, [(101, 50), (104, 70), (105, 20)]);
}

#[test]
fn the_default_options_leave_every_optional_field_absent() {
    let mut builder = BatchBuilder::new(BatchOptions::new(Offset::ZERO)).unwrap();
    builder.append(&at(-1)).unwrap();
    let batch = built(builder);
    assert_eq!(batch.attributes(), 0);
    assert_eq!(batch.partition_leader_epoch(), Ok(None));
    assert_eq!(batch.producer_id(), Ok(None));
    assert_eq!(batch.producer_epoch(), Ok(None));
    assert_eq!(batch.base_sequence(), Ok(None));
    assert_eq!(batch.base_timestamp(), Ok(None));
    assert_eq!(batch.max_timestamp(), Ok(None));
}

#[test]
fn log_append_time_replaces_the_max_timestamp_only() {
    let mut builder = BatchBuilder::new(BatchOptions {
        timestamps: BatchTimestamps::LogAppendTime(WallTime::try_from(900).unwrap()),
        ..BatchOptions::new(Offset::ZERO)
    })
    .unwrap();
    builder.append(&at(5)).unwrap();
    builder.append(&at(1_000)).unwrap();
    let batch = built(builder);
    assert_eq!(batch.timestamp_type(), TimestampType::LogAppendTime);
    assert_eq!(
        (batch.base_timestamp_ms(), batch.max_timestamp_ms()),
        (5, 900)
    );
    assert!(
        batch
            .records()
            .unwrap()
            .all(|record| record.unwrap().timestamp_ms() == 900)
    );
}

/// The delete horizon takes the base timestamp's place, and the deltas count from it.
#[test]
fn a_delete_horizon_becomes_the_base_timestamp() {
    let mut builder = BatchBuilder::new(BatchOptions {
        delete_horizon: Some(WallTime::try_from(10_000).unwrap()),
        ..BatchOptions::new(Offset::ZERO)
    })
    .unwrap();
    builder.append(&at(400)).unwrap();
    let batch = built(builder);
    assert_eq!(batch.delete_horizon_ms(), Some(10_000));
    assert_eq!(batch.max_timestamp_ms(), 400);
    let record = batch.records().unwrap().next().unwrap().unwrap();
    assert_eq!(record.timestamp_ms(), 400);
}

#[test]
fn nothing_appended_builds_nothing() {
    let builder = BatchBuilder::new(BatchOptions::new(offset(3))).unwrap();
    assert!(builder.build().unwrap().is_none());
}

#[test]
fn a_transaction_needs_a_producer_and_a_producer_a_sequence() {
    let error = |options| BatchBuilder::new(options).unwrap_err();
    let options = BatchOptions::new(Offset::ZERO);
    let transactional = BatchOptions {
        is_transactional: true,
        ..options.clone()
    };
    assert_eq!(
        error(transactional).to_string(),
        "Cannot write transactional messages without a valid producer ID"
    );
    let unsequenced = BatchOptions {
        producer: Some(producer(None)),
        ..options
    };
    assert_eq!(
        error(unsequenced.clone()).to_string(),
        "Invalid negative sequence number used"
    );
    // Transaction markers carry a producer but no sequence.
    let control = BatchOptions {
        is_control_batch: true,
        ..unsequenced
    };
    let mut builder = BatchBuilder::new(control).unwrap();
    assert_eq!(
        builder.append(&at(0)).unwrap_err().to_string(),
        "Control records can only be appended to control batches"
    );
}

#[test]
fn a_refused_record_gives_kafkas_message_and_changes_nothing() {
    let mut builder = BatchBuilder::new(BatchOptions::new(offset(10))).unwrap();
    let refuse = |builder: &mut BatchBuilder, at_offset, timestamp_ms, message: &str| {
        let error = builder
            .append_with_offset(offset(at_offset), &at(timestamp_ms))
            .unwrap_err();
        assert_eq!(error.to_string(), message);
    };
    let too_far = 10 + i64::from(i32::MAX) + 1;
    refuse(
        &mut builder,
        9,
        0,
        "offset 9 is below the batch's base offset 10",
    );
    refuse(&mut builder, 10, -2, "Invalid negative timestamp -2");
    refuse(
        &mut builder,
        too_far,
        0,
        "Maximum offset delta exceeded, base offset: 10, last offset: 2147483658",
    );
    builder.append(&at(7)).unwrap();
    for repeated in [10, 9] {
        let message = format!(
            "Illegal offset {repeated} following previous offset 10 (Offsets must increase monotonically)."
        );
        refuse(&mut builder, repeated, 0, &message);
    }
    // The largest delta that fits.
    builder
        .append_with_offset(offset(too_far - 1), &at(3))
        .unwrap();
    let error = builder.append(&at(0)).unwrap_err();
    assert!(matches!(error, BuildError::OffsetDeltaTooLarge { .. }));

    let batch = built(builder);
    assert_eq!(batch.record_count(), Ok(2));
    assert_eq!(batch.last_offset_delta(), i32::MAX);
    assert_eq!(
        (batch.base_timestamp_ms(), batch.max_timestamp_ms()),
        (7, 7)
    );
}

#[test]
fn no_offset_follows_the_largest() {
    let mut builder = BatchBuilder::new(BatchOptions::new(offset(i64::MAX))).unwrap();
    builder.append(&at(0)).unwrap();
    assert!(matches!(
        builder.append(&at(0)),
        Err(BuildError::NoNextOffset(_))
    ));
    assert_eq!(built(builder).last_offset(), Ok(offset(i64::MAX)));
}

#[test]
fn a_record_is_encoded_as_the_format_page_shows() {
    let mut builder = BatchBuilder::new(BatchOptions::new(offset(100))).unwrap();
    builder.append(&at(1_700_000_000_000)).unwrap();
    let headers = [
        NewHeader {
            key: "source",
            value: Some(b"web"),
        },
        NewHeader {
            key: "trace",
            value: None,
        },
    ];
    let record = NewRecord {
        timestamp_ms: 1_700_000_000_250,
        key: Some(b"order"),
        value: Some(b"42"),
        headers: &headers,
    };
    builder.append_with_offset(offset(104), &record).unwrap();
    let batch = built(builder);
    // docs/formats/record-batch-v2.md#example-record
    let example = [
        &[0x40, 0x00, 0xf4, 0x03, 0x08, 0x0a][..],
        b"order\x0442\x04\x0csource\x06web\x0atrace\x01",
    ]
    .concat();
    assert!(batch.as_bytes().ends_with(&example));

    let shown = format!("{record:?} {:?}", headers[0]);
    assert!(
        !shown.contains("order") && !shown.contains("source"),
        "{shown}"
    );
}

#[test]
fn a_codec_without_a_compressor_is_refused_when_built() {
    for codec in [
        CompressionType::Gzip,
        CompressionType::Snappy,
        CompressionType::Lz4,
        CompressionType::Zstd,
    ] {
        let mut builder = BatchBuilder::new(BatchOptions {
            compression: codec,
            ..BatchOptions::new(Offset::ZERO)
        })
        .unwrap();
        builder.append(&at(0)).unwrap();
        assert_eq!(
            builder.build().unwrap_err(),
            BuildError::UnsupportedCodec { codec }
        );
    }
}

/// Kafka's guess for a compressed batch: 5% more than its records' uncompressed size.
#[test]
fn a_compressed_batch_is_full_by_kafkas_estimate() {
    // One record: 9 bytes around a 1991-byte value, 2 of them its length.
    let value = [0; 1_991];
    let record = NewRecord {
        value: Some(&value),
        ..NewRecord::default()
    };
    let full_at = |compression, write_limit| {
        let mut builder = BatchBuilder::new(BatchOptions {
            compression,
            write_limit,
            ..BatchOptions::new(Offset::ZERO)
        })
        .unwrap();
        builder.append(&record).unwrap();
        builder.is_full()
    };
    let size = with_records(Offset::ZERO, CompressionType::None, &[record])
        .as_bytes()
        .len();
    assert_eq!(size, 61 + 2_000);
    for (compression, estimate) in [
        (CompressionType::None, size),
        (CompressionType::Zstd, 61 + 2_100),
    ] {
        assert!(full_at(compression, estimate), "{compression}");
        assert!(!full_at(compression, estimate + 1), "{compression}");
    }
}

#[test]
fn test_constructors_differ_only_in_producer_and_transaction() {
    let records = [at(1), at(2)];
    let none = CompressionType::None;
    let producer = producer(Some(5));
    for (batch, sequence, transactional) in [
        (with_records(offset(7), none, &records), None, false),
        (
            with_idempotent_records(offset(7), none, producer, &records),
            producer.base_sequence,
            false,
        ),
        (
            with_transactional_records(offset(7), none, producer, &records),
            producer.base_sequence,
            true,
        ),
    ] {
        assert_eq!(batch.last_offset(), Ok(offset(8)));
        assert_eq!(batch.base_sequence(), Ok(sequence));
        assert_eq!(batch.has_producer_id(), sequence.is_some());
        assert_eq!(batch.is_transactional(), transactional);
    }
}
