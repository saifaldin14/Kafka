//! Iterating a batch allocates nothing (REC-0026). The heap is process-wide, so this is
//! the file's only test: nextest gives it a process, and nothing else allocates in it.

#[cfg(test)]
mod wire;

use alluvium_records::DecompressionLimits;
use peak_alloc::PeakAlloc;
use wire::{WireBatch, WireRecord};

#[global_allocator]
static HEAP: PeakAlloc = PeakAlloc;

/// Any allocation, even one freed at once, would raise the peak above the usage before
/// it, so a peak that never moves means there was none.
#[test]
fn iterating_uncompressed_records_never_allocates() {
    let records = 1_000;
    let body: Vec<u8> = (0..records)
        .flat_map(|offset_delta| {
            WireRecord {
                offset_delta,
                key: Some(b"key".to_vec()),
                value: Some(vec![7; 100]),
                headers: vec![(b"name".to_vec(), Some(b"data".to_vec()))],
                ..WireRecord::default()
            }
            .encode()
        })
        .collect();
    let batch = WireBatch {
        count: records,
        ..WireBatch::default()
    }
    .with_body(&body)
    .expect("a batch");

    // The first handle shared from a buffer allocates its reference count, once per
    // buffer. A frame from the network is already shared, so share this one too.
    let _frame = batch.as_bytes().clone();
    let before = HEAP.current_usage();
    HEAP.reset_peak_usage();
    let mut bytes = 0;
    for record in batch
        .records(&DecompressionLimits::default())
        .expect("uncompressed")
    {
        let record = record.expect("a record");
        bytes += record.key().map_or(0, bytes::Bytes::len);
        bytes += record.value().map_or(0, bytes::Bytes::len);
        for header in record.headers() {
            bytes += header.key().len() + header.value().map_or(0, bytes::Bytes::len);
        }
    }
    let peak = HEAP.peak_usage();

    assert_eq!(bytes, 1_000 * (3 + 100 + 4 + 4), "every field was read");
    assert_eq!(peak.saturating_sub(before), 0, "bytes allocated");
}
