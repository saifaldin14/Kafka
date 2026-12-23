//! The checks the record fuzz targets share: decompression within its limits, and
//! iteration over compressed batches.

use alluvium_records::test_util::with_records;
use alluvium_records::{
    DecompressionError, DecompressionLimits, Decompressor, NewRecord, RecordBatch, RecordError,
};
use alluvium_types::{CompressionType, Offset};
use bytes::Bytes;

use crate::HEAP;

/// Low caps, so that a bomb ends soon.
const LIMITS: DecompressionLimits = DecompressionLimits {
    max_record_bytes: 256 * 1024,
    max_batch_bytes: Some(1024 * 1024),
};

/// The most heap a decompressor may hold: the largest lz4 block, 4 MiB, and small change.
/// libzstd's window isn't counted, because C allocates it.
const DECOMPRESSOR_HEAP: usize = 4 * 1024 * 1024 + 64 * 1024;

/// What `run` returns, failing if it holds more than `allowed` bytes of heap at once.
fn within_heap<T>(allowed: usize, run: impl FnOnce() -> T) -> T {
    let before = HEAP.current_usage();
    HEAP.reset_peak_usage();
    let result = run();
    let used = HEAP.peak_usage().saturating_sub(before);
    assert!(used <= allowed, "{used} bytes of heap; {allowed} allowed");
    result
}

/// `input` as data compressed with `codec`, then as data to compress with it.
pub fn decompress(codec: CompressionType, input: &[u8]) {
    let compressed = Bytes::copy_from_slice(input);
    within_heap(DECOMPRESSOR_HEAP, || {
        let mut decompressor = Decompressor::new(codec, compressed, &LIMITS);
        let mut total = 0_u64;
        loop {
            match decompressor.next_chunk() {
                Ok(Some(chunk)) => {
                    assert!(!chunk.is_empty());
                    total += chunk.len() as u64;
                    assert!(Some(total) <= LIMITS.max_batch_bytes);
                }
                Ok(None) => break,
                Err(_) => {
                    assert_eq!(decompressor.next_chunk(), Ok(None));
                    break;
                }
            }
        }
    });

    let record = NewRecord {
        value: Some(input),
        ..NewRecord::default()
    };
    let batch = with_records(Offset::ZERO, codec, &[record]);
    assert_eq!(batch.ensure_valid(), Ok(()));
    let mut records = batch.records(&LIMITS).expect("a known codec and count");
    let read = records.next().expect("one record").expect("a valid record");
    assert_eq!(read.value().map(Bytes::as_ref), Some(input));
    assert!(records.next().is_none());
}

/// A header view declaring `count` records compressed with `codec`, with `data` after it.
fn batch(codec: CompressionType, count: u8, data: &[u8]) -> RecordBatch {
    let mut bytes = vec![0; 61];
    bytes[22] = codec.id().cast_unsigned();
    bytes[60] = count;
    bytes.extend_from_slice(data);
    RecordBatch::view_header(Bytes::from(bytes)).expect("a full header")
}

/// Every record or the error, as text: the same records print the same.
fn iterate(batch: &RecordBatch) -> Vec<Result<String, RecordError>> {
    let records = batch.records(&LIMITS).expect("a known codec and count");
    records
        .map(|record| record.map(|record| format!("{record:?}")))
        .collect()
}

/// A compressed batch from arbitrary bytes: a codec and mode, a record count, and data.
pub fn compressed_batch(input: &[u8]) {
    let [selector, count, data @ ..] = input else {
        return;
    };
    let codec = [
        CompressionType::Gzip,
        CompressionType::Snappy,
        CompressionType::Lz4,
        CompressionType::Zstd,
    ][usize::from(selector & 3)];
    if selector & 4 == 0 {
        let batch = batch(codec, *count, data);
        // One record at a time, each in a buffer that may double as it grows.
        let allowed = DECOMPRESSOR_HEAP + 2 * LIMITS.max_record_bytes as usize;
        within_heap(allowed, || {
            for record in batch.records(&LIMITS).expect("a known codec and count") {
                drop(record);
            }
            for record in batch.partial_records(&LIMITS).expect("the same") {
                drop(record);
            }
        });
        return;
    }

    // `data` is the records themselves, valid or not, so no builder can compress it.
    let plain = batch(CompressionType::None, *count, data);
    let compressed = batch(codec, *count, &compress(codec, data));
    let (plain, compressed) = (iterate(&plain), iterate(&compressed));
    let good = |items: &[Result<String, RecordError>]| {
        items
            .iter()
            .map_while(|item| item.as_ref().ok().cloned())
            .collect::<Vec<_>>()
    };
    // The errors differ, as Kafka's do, but not where they are. The limits apply only to
    // the compressed batch.
    let limited = compressed.iter().any(|item| {
        matches!(
            item,
            Err(RecordError::RecordTooLarge { .. }
                | RecordError::Decompression {
                    error: DecompressionError::BatchTooLarge { .. },
                    ..
                })
        )
    });
    if !limited {
        assert_eq!(good(&plain).len(), good(&compressed).len());
        assert_eq!(plain.len(), compressed.len());
        assert_eq!(good(&plain), good(&compressed));
    }
}

/// `data` in a framing of `codec` that Kafka reads.
fn compress(codec: CompressionType, data: &[u8]) -> Vec<u8> {
    match codec {
        CompressionType::None => data.to_vec(),
        CompressionType::Gzip => {
            // Stored deflate blocks between a gzip header and trailer.
            let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
            for block in data.chunks(0xffff) {
                let length = u16::try_from(block.len()).expect("a chunk");
                out.push(0);
                out.extend(length.to_le_bytes());
                out.extend((!length).to_le_bytes());
                out.extend(block);
            }
            out.extend([1, 0, 0, 0xff, 0xff]);
            let mut crc = flate2::Crc::new();
            crc.update(data);
            out.extend(crc.sum().to_le_bytes());
            out.extend(crc.amount().to_le_bytes());
            out
        }
        CompressionType::Snappy => snap::raw::Encoder::new()
            .compress_vec(data)
            .expect("a small input"),
        CompressionType::Lz4 => {
            let mut out = vec![0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82];
            for block in data.chunks(65_536) {
                let compressed = lz4_flex::block::compress(block);
                out.extend(
                    u32::try_from(compressed.len())
                        .expect("a block")
                        .to_le_bytes(),
                );
                out.extend(compressed);
            }
            out.extend([0; 4]);
            out
        }
        CompressionType::Zstd => {
            let mut out = vec![0; zstd_safe::compress_bound(data.len())];
            let size = zstd_safe::compress(&mut out[..], data, 1).expect("a large buffer");
            out.truncate(size);
            out
        }
    }
}
