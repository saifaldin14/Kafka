//! Property tests for the builder (REC-0044): what was appended parses back, whatever the
//! header options, and the write limit holds.
//!
//! Proptest persists each failing case beside this file, in
//! `tests/builder_properties.proptest-regressions`; commit that file with the fix.

use alluvium_records::{
    BatchBuilder, BatchOptions, BatchProducer, BatchTimestamps, DecompressionLimits, NewHeader,
    NewRecord, Record,
};
use alluvium_types::strategies::{
    bytes_up_to, leader_epoch, non_negative_i64, producer_epoch, producer_id, sequence,
    string_up_to, wall_time,
};
use alluvium_types::{Offset, Sequence, TimestampType};
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;

/// A record that owns its bytes, and the gap between its offset and the last one's.
#[derive(Debug, Clone)]
struct Owned {
    gap: i64,
    timestamp_ms: i64,
    key: Option<Vec<u8>>,
    value: Option<Vec<u8>>,
    headers: Vec<(String, Option<Vec<u8>>)>,
}

impl Owned {
    fn headers(&self) -> Vec<NewHeader<'_>> {
        self.headers
            .iter()
            .map(|(key, value)| NewHeader {
                key,
                value: value.as_deref(),
            })
            .collect()
    }

    fn record<'a>(&'a self, headers: &'a [NewHeader<'a>]) -> NewRecord<'a> {
        NewRecord {
            timestamp_ms: self.timestamp_ms,
            key: self.key.as_deref(),
            value: self.value.as_deref(),
            headers,
        }
    }
}

fn record() -> impl Strategy<Value = Owned> {
    (
        prop_oneof![9 => 1..4_i64, 1 => 1..1_000_000_i64],
        prop_oneof![Just(-1), non_negative_i64()],
        option::of(bytes_up_to(9_000)),
        option::of(bytes_up_to(200)),
        vec((string_up_to(20), option::of(bytes_up_to(70))), 0..4),
    )
        .prop_map(|(gap, timestamp_ms, key, value, headers)| Owned {
            gap,
            timestamp_ms,
            key,
            value,
            headers,
        })
}

#[cfg(test)]
fn options() -> impl Strategy<Value = BatchOptions> {
    let producer =
        (producer_id(), producer_epoch(), sequence()).prop_map(|(id, epoch, base)| BatchProducer {
            id,
            epoch,
            base_sequence: Some(base),
        });
    (
        // Room above the base for every gap.
        0..=i64::MAX - 100_000_000,
        option::of(wall_time()),
        option::of(producer),
        any::<bool>(),
        option::of(leader_epoch()),
        option::of(wall_time()),
    )
        .prop_map(
            |(base, append_time, producer, transactional, epoch, delete_horizon)| BatchOptions {
                timestamps: append_time
                    .map_or(BatchTimestamps::CreateTime, BatchTimestamps::LogAppendTime),
                is_transactional: transactional && producer.is_some(),
                producer,
                partition_leader_epoch: epoch,
                delete_horizon,
                ..BatchOptions::new(Offset::try_from(base).expect("not negative"))
            },
        )
}

proptest! {
    #[test]
    fn appended_records_parse_back(options in options(), records in vec(record(), 1..6)) {
        let mut builder = BatchBuilder::new(options.clone()).unwrap();
        let mut offset = options.base_offset.get() - 1;
        let mut offsets = Vec::new();
        for record in &records {
            offset += record.gap;
            offsets.push(offset);
            let headers = record.headers();
            let at = Offset::try_from(offset).unwrap();
            builder.append_with_offset(at, &record.record(&headers)).unwrap();
        }
        let batch = builder.build().unwrap().unwrap();

        prop_assert_eq!(batch.ensure_valid(), Ok(()));
        prop_assert_eq!(batch.base_offset(), Ok(options.base_offset));
        prop_assert_eq!(batch.last_offset().unwrap().get(), offset);
        prop_assert_eq!(batch.partition_leader_epoch(), Ok(options.partition_leader_epoch));
        prop_assert_eq!(batch.producer_id(), Ok(options.producer.map(|p| p.id)));
        prop_assert_eq!(batch.producer_epoch(), Ok(options.producer.map(|p| p.epoch)));
        prop_assert_eq!(batch.base_sequence(), Ok(options.producer.and_then(|p| p.base_sequence)));
        prop_assert_eq!(batch.is_transactional(), options.is_transactional);
        prop_assert_eq!(
            batch.delete_horizon_ms(),
            options.delete_horizon.map(alluvium_types::WallTime::as_millis)
        );
        let append_time = match options.timestamps {
            BatchTimestamps::CreateTime => None,
            BatchTimestamps::LogAppendTime(time) => Some(time.as_millis()),
        };
        prop_assert_eq!(batch.timestamp_type() == TimestampType::LogAppendTime, append_time.is_some());
        let largest = records.iter().map(|record| record.timestamp_ms).max();
        prop_assert_eq!(Some(batch.max_timestamp_ms()), append_time.or(largest));

        let parsed: Vec<Record> = batch.records(&DecompressionLimits::default()).unwrap().collect::<Result<_, _>>().unwrap();
        prop_assert_eq!(parsed.len(), records.len());
        for ((parsed, written), offset) in parsed.iter().zip(&records).zip(offsets) {
            prop_assert_eq!(parsed.offset().unwrap().get(), offset);
            prop_assert_eq!(parsed.attributes(), 0);
            prop_assert_eq!(parsed.timestamp_ms(), append_time.unwrap_or(written.timestamp_ms));
            let base_sequence = options.producer.and_then(|p| p.base_sequence);
            let ahead = u32::try_from(parsed.offset_delta()).unwrap();
            prop_assert_eq!(
                parsed.sequence().unwrap(),
                base_sequence.map(|base: Sequence| base.wrapping_add(ahead))
            );
            prop_assert_eq!(parsed.key().map(|key| key.to_vec()), written.key.clone());
            prop_assert_eq!(parsed.value().map(|value| value.to_vec()), written.value.clone());
            let headers: Vec<_> = parsed
                .headers()
                .iter()
                .map(|header| (header.key().into_owned(), header.value().map(|v| v.to_vec())))
                .collect();
            prop_assert_eq!(&headers, &written.headers);
        }
    }

    /// Appending while there is room never passes the limit, except for a first record
    /// too large for it, and a record is refused only when it wouldn't have fitted.
    #[test]
    fn the_write_limit_holds(records in vec(record(), 1..20), write_limit in 0..4_000_usize) {
        let limited = BatchOptions { write_limit, ..BatchOptions::new(Offset::ZERO) };
        // The size of a batch of these records, and whether the builder called it full.
        let build = |records: &[Owned]| {
            let mut builder = BatchBuilder::new(limited.clone()).unwrap();
            for record in records {
                builder.append(&record.record(&record.headers())).unwrap();
            }
            let full = builder.is_full();
            (builder.build().unwrap().unwrap().as_bytes().len(), full)
        };
        let mut builder = BatchBuilder::new(limited.clone()).unwrap();
        prop_assert!(!builder.is_full(), "an empty batch always takes a record");
        let mut appended = 0;
        for record in &records {
            let headers = record.headers();
            let record = record.record(&headers);
            if !builder.has_room_for(&record) {
                break;
            }
            builder.append(&record).unwrap();
            appended += 1;
        }
        prop_assert!(appended >= 1);
        let (size, full) = build(&records[..appended]);
        prop_assert!(size <= write_limit || appended == 1);
        prop_assert_eq!(full, size >= write_limit);
        if appended < records.len() {
            prop_assert!(build(&records[..=appended]).0 > write_limit);
        }
    }
}
