//! Decompression bombs: small inputs that stand for huge outputs cost little memory. The
//! heap is process-wide, so each test relies on nextest giving it a process of its own.
//!
//! libzstd allocates with C's `malloc`, which isn't counted here. Its window is bounded by
//! the frame header check that `compression.rs` tests.

use alluvium_protocol::Writer;
use alluvium_records::{
    DecompressionError, DecompressionLimits, Decompressor, RecordBatch, RecordError, SnappyError,
};
use alluvium_types::CompressionType;
use bytes::Bytes;
use peak_alloc::PeakAlloc;

#[global_allocator]
static HEAP: PeakAlloc = PeakAlloc;

const MIB: usize = 1 << 20;
const GIB: usize = 1 << 30;

/// What `run` returns, and the most heap it used at once.
fn measured<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let before = HEAP.current_usage();
    HEAP.reset_peak_usage();
    let result = run();
    (result, HEAP.peak_usage().saturating_sub(before))
}

/// Decompresses everything and returns how much there was.
fn drain(
    codec: CompressionType,
    compressed: Bytes,
    limits: &DecompressionLimits,
) -> Result<usize, DecompressionError> {
    let mut decompressor = Decompressor::new(codec, compressed, limits);
    let mut total = 0;
    while let Some(chunk) = decompressor.next_chunk()? {
        total += chunk.len();
    }
    Ok(total)
}

/// gzip of `prefix` and then `zeros` zero bytes, a multiple of 1 MiB. One mebibyte is
/// deflated once, in blocks that refer to nothing before them, and repeated.
#[cfg(test)]
fn gzip_of_zeros(prefix: &[u8], zeros: usize) -> Vec<u8> {
    let deflate = |data: &[u8]| {
        let level = flate2::Compression::new(9);
        let mut out = Vec::with_capacity(8 * 1024);
        flate2::Compress::new(level, false)
            .compress_vec(data, &mut out, flate2::FlushCompress::Full)
            .unwrap();
        out
    };
    let mut crc = flate2::Crc::new();
    crc.update(prefix);
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    out.extend(deflate(prefix));
    let mebibyte = vec![0; MIB];
    let block = deflate(&mebibyte);
    let mut block_crc = flate2::Crc::new();
    block_crc.update(&mebibyte);
    for _ in 0..zeros / MIB {
        out.extend(&block);
        crc.combine(&block_crc);
    }
    out.extend([3, 0]); // An empty last block.
    out.extend(crc.sum().to_le_bytes());
    out.extend(crc.amount().to_le_bytes());
    out
}

/// A header view declaring one record compressed with `codec`, with `data` after it.
#[cfg(test)]
fn batch(codec: CompressionType, data: &[u8]) -> RecordBatch {
    let mut bytes = vec![0; 61];
    bytes[22] = codec.id().cast_unsigned();
    bytes[60] = 1;
    bytes.extend_from_slice(data);
    RecordBatch::view_header(Bytes::from(bytes)).unwrap()
}

fn varint(value: i32) -> Bytes {
    let mut writer = Writer::new();
    writer.write_varint(value);
    writer.into_bytes()
}

/// 256 MiB of zeros in about 256 KiB of gzip, near its best ratio.
#[test]
fn a_gzip_bomb_is_read_in_constant_memory() {
    let bomb = Bytes::from(gzip_of_zeros(&[], 256 * MIB));
    assert!(bomb.len() < 512 * 1024, "{}", bomb.len());
    let limits = DecompressionLimits::default();
    let (total, peak) = measured(|| drain(CompressionType::Gzip, bomb, &limits));
    assert_eq!(total, Ok(256 * MIB));
    assert!(peak < 128 * 1024, "{peak} bytes of heap");
}

#[test]
fn a_gzip_bomb_in_one_record_is_refused_by_either_limit() {
    let size = 1 << 30;
    let bomb = gzip_of_zeros(&varint(size), GIB);
    let batch = batch(CompressionType::Gzip, &bomb);
    let record_limit = DecompressionLimits {
        max_record_bytes: 1 << 20,
        max_batch_bytes: None,
    };
    let (item, peak) = measured(|| batch.records(&record_limit).unwrap().next());
    assert_eq!(
        item,
        Some(Err(RecordError::RecordTooLarge { size, max: 1 << 20 }))
    );
    assert!(peak < MIB, "{peak} bytes of heap");

    let batch_limit = DecompressionLimits {
        max_batch_bytes: Some(256 << 10),
        ..DecompressionLimits::default()
    };
    let (item, peak) = measured(|| batch.records(&batch_limit).unwrap().next());
    assert!(matches!(
        item,
        Some(Err(RecordError::Decompression {
            error: DecompressionError::BatchTooLarge { .. },
            ..
        }))
    ));
    assert!(peak < MIB, "{peak} bytes of heap");
}

/// With no limits, Kafka's default, a record that only claims to be huge costs nothing.
/// Kafka allocates the claim.
#[test]
fn a_false_record_length_is_never_allocated() {
    let claim = varint(2_147_483_639);
    let mut lz4 = vec![0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82];
    lz4.extend((u32::try_from(claim.len()).unwrap() | 0x8000_0000).to_le_bytes());
    lz4.extend(&claim);
    lz4.extend([0; 4]);
    let snappy = snap::raw::Encoder::new().compress_vec(&claim).unwrap();
    for (codec, data) in [
        (CompressionType::Gzip, gzip_of_zeros(&claim, 0)),
        (CompressionType::Lz4, lz4),
        (CompressionType::Snappy, snappy),
    ] {
        let batch = batch(codec, &data);
        let limits = DecompressionLimits::default();
        let (item, peak) = measured(|| batch.records(&limits).unwrap().next());
        assert_eq!(
            item,
            Some(Err(RecordError::RecordPayloadEnded {
                size: 2_147_483_639
            })),
            "{codec}"
        );
        assert!(peak < MIB, "{codec}: {peak} bytes of heap");
    }
}

#[test]
fn a_snappy_block_declaring_4_gib_is_never_allocated() {
    // Raw, and as a block of a framed stream.
    let block = [0xff, 0xff, 0xff, 0xff, 0x0f, 0x00, b'x'];
    let header = [
        0x82, b'S', b'N', b'A', b'P', b'P', b'Y', 0, 0, 0, 0, 1, 0, 0, 0, 1,
    ];
    let framed = [&header[..], &[0, 0, 0, 7], &block].concat();
    for bytes in [block.to_vec(), framed] {
        let bytes = Bytes::from(bytes);
        let limits = DecompressionLimits::default();
        let (result, peak) = measured(|| drain(CompressionType::Snappy, bytes, &limits));
        assert!(matches!(
            result,
            Err(DecompressionError::Snappy(
                SnappyError::ImpossibleSize { .. }
            ))
        ));
        assert!(peak < 1024, "{peak} bytes of heap");
    }
}

/// An honest snappy block over the batch limit is refused by its declared size.
#[test]
fn a_snappy_block_over_the_batch_limit_is_never_allocated() {
    let block = snap::raw::Encoder::new()
        .compress_vec(&vec![0; 16 * MIB])
        .unwrap();
    let limits = DecompressionLimits {
        max_batch_bytes: Some(1 << 20),
        ..DecompressionLimits::default()
    };
    let bytes = Bytes::from(block);
    let (result, peak) = measured(|| drain(CompressionType::Snappy, bytes, &limits));
    assert_eq!(
        result,
        Err(DecompressionError::BatchTooLarge { max: 1 << 20 })
    );
    assert!(peak < 1024, "{peak} bytes of heap");
}

/// The frame declares 2^63 bytes of content and 4 MiB blocks. One block buffer is used
/// for all of its blocks, however many there are.
#[test]
fn an_lz4_bomb_uses_one_block_buffer() {
    let mut descriptor = vec![0x68, 0x70];
    descriptor.extend((1_u64 << 63).to_le_bytes());
    let checksum = twox_hash::XxHash32::oneshot(0, &descriptor).to_le_bytes()[1];
    let mut frame = vec![0x04, 0x22, 0x4d, 0x18];
    frame.extend(&descriptor);
    frame.push(checksum);
    let block = lz4_flex::block::compress(&vec![0; 4 * MIB]);
    for _ in 0..64 {
        frame.extend(u32::try_from(block.len()).unwrap().to_le_bytes());
        frame.extend(&block);
    }
    frame.extend([0; 4]);
    let bytes = Bytes::from(frame);
    let limits = DecompressionLimits::default();
    let (total, peak) = measured(|| drain(CompressionType::Lz4, bytes, &limits));
    assert_eq!(total, Ok(256 * MIB));
    assert!(peak <= 4 * MIB + 1024, "{peak} bytes of heap");
}

/// A block's buffer is sized by what its bytes could hold, not by the header's 4 MiB.
#[test]
fn a_small_lz4_block_gets_a_small_buffer() {
    let checksum = twox_hash::XxHash32::oneshot(0, &[0x60, 0x70]).to_le_bytes()[1];
    let mut frame = vec![0x04, 0x22, 0x4d, 0x18, 0x60, 0x70, checksum];
    let block = lz4_flex::block::compress(b"abcabcabcabcabcabcabcabc");
    frame.extend(u32::try_from(block.len()).unwrap().to_le_bytes());
    frame.extend(&block);
    frame.extend([0; 4]);
    let bytes = Bytes::from(frame);
    let limits = DecompressionLimits::default();
    let (total, peak) = measured(|| drain(CompressionType::Lz4, bytes, &limits));
    assert_eq!(total, Ok(24));
    assert!(peak < 8 * 1024, "{peak} bytes of heap");
}

/// zstd's repeated-byte blocks stand for 128 KiB in 4 bytes. Our side holds one chunk.
#[test]
fn a_zstd_bomb_is_read_in_constant_memory() {
    // A 128 KiB window, then blocks of one repeated byte, the last one marked.
    let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0, (17 - 10) << 3];
    let blocks = 8 * 1024;
    for index in 1..=blocks {
        let is_last = u32::from(index == blocks);
        let header = (128 * 1024) << 3 | 1 << 1 | is_last;
        frame.extend(&header.to_le_bytes()[..3]);
        frame.push(0);
    }
    assert!(frame.len() < 40_000);
    let bytes = Bytes::from(frame);
    let limits = DecompressionLimits::default();
    let (total, peak) = measured(|| drain(CompressionType::Zstd, bytes.clone(), &limits));
    assert_eq!(total, Ok(GIB));
    assert!(peak < 32 * 1024, "{peak} bytes of heap");

    let limits = DecompressionLimits {
        max_batch_bytes: Some(1 << 20),
        ..limits
    };
    assert_eq!(
        drain(CompressionType::Zstd, bytes, &limits),
        Err(DecompressionError::BatchTooLarge { max: 1 << 20 })
    );
}
