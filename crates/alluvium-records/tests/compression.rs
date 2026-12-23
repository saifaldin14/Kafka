//! The four codecs through `Decompressor`: every rule of each framing that Kafka's own
//! readers apply, on streams built here by hand from the libraries' raw blocks.

use alluvium_records::{
    BuildError, Compression, DecompressionError, DecompressionLimits, Decompressor, GzipError,
    Lz4Error, SnappyError, ZstdError,
};
use alluvium_types::CompressionType;
use bytes::Bytes;
use twox_hash::XxHash32;

/// Everything `compressed` decompresses to.
fn decompress(codec: CompressionType, compressed: &[u8]) -> Result<Vec<u8>, DecompressionError> {
    let input = Bytes::copy_from_slice(compressed);
    let mut decompressor = Decompressor::new(codec, input, &DecompressionLimits::default());
    let mut data = Vec::new();
    while let Some(chunk) = decompressor.next_chunk()? {
        assert_ne!(chunk, [], "chunks are never empty");
        data.extend_from_slice(chunk);
    }
    assert_eq!(decompressor.next_chunk(), Ok(None), "the end is final");
    Ok(data)
}

/// Data that fills several blocks of every codec, compressible in part.
fn sample() -> Vec<u8> {
    (0..200_000_u32)
        .map(|n| {
            if n % 1_000 < 500 {
                b'a'
            } else {
                n.wrapping_mul(2_654_435_761).to_le_bytes()[3]
            }
        })
        .collect()
}

#[cfg(test)]
mod gzip {
    use std::io::Write as _;

    use super::*;

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(6));
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn crc(data: &[u8]) -> u32 {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        crc.sum()
    }

    /// A member with these flags and the optional header fields they call for.
    fn member(flags: u8, fields: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, flags, 1, 2, 3, 4, 5, 6];
        out.extend_from_slice(fields);
        out.extend(deflate(data));
        out.extend(crc(data).to_le_bytes());
        out.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
        out
    }

    fn read(bytes: &[u8]) -> Result<Vec<u8>, DecompressionError> {
        decompress(CompressionType::Gzip, bytes)
    }

    fn error(bytes: &[u8]) -> GzipError {
        match read(bytes) {
            Err(DecompressionError::Gzip(error)) => error,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn every_optional_header_field_is_skipped() {
        let extra = [&[3, 0][..], b"xyz"].concat();
        let all = [&extra, &b"name\0"[..], b"comment\0"].concat();
        let mut checked = vec![0x1f, 0x8b, 8, 2 | 4 | 8 | 16, 1, 2, 3, 4, 5, 6];
        checked.extend_from_slice(&all);
        let [low, high, ..] = crc(&checked).to_le_bytes();
        let with_crc = [&all[..], &[low, high]].concat();
        for (flags, fields) in [
            (0, &[][..]),
            (1, &[]), // FTEXT says nothing about the layout.
            (4, &extra),
            (8, b"name\0"),
            (16, b"comment\0"),
            (4 | 8 | 16, &all),
            (2 | 4 | 8 | 16, &with_crc),
        ] {
            assert_eq!(read(&member(flags, fields, b"data")).unwrap(), b"data");
        }
        let wrong_crc = [&all[..], &[low, high ^ 1]].concat();
        let bytes = member(2 | 4 | 8 | 16, &wrong_crc, b"data");
        assert_eq!(error(&bytes), GzipError::HeaderChecksum);
    }

    #[test]
    fn a_wrong_trailer_is_an_error() {
        let good = member(0, &[], b"data");
        for from_end in 1..=8 {
            let mut bad = good.clone();
            let at = bad.len() - from_end;
            bad[at] ^= 1;
            assert_eq!(
                error(&bad),
                GzipError::Trailer,
                "byte {from_end} from the end"
            );
        }
    }

    #[test]
    fn members_are_joined_and_what_follows_them_ignored() {
        let two = [member(0, &[], b"one,"), member(8, b"n\0", b"two")].concat();
        assert_eq!(read(&two).unwrap(), b"one,two");
        // An empty member adds nothing and doesn't end the stream.
        let around_empty = [
            member(0, &[], b"a"),
            member(0, &[], b""),
            member(0, &[], b"b"),
        ];
        assert_eq!(read(&around_empty.concat()).unwrap(), b"ab");

        let second = member(0, &[], b"second");
        for (what, tail) in [
            ("one byte", &[0x1f][..]),
            ("zeros", &[0; 40]),
            ("text", b"not gzip at all"),
            ("the magic alone", &[0x1f, 0x8b]),
            ("a header cut short", &second[..9]),
            ("another method", &[0x1f, 0x8b, 7, 0, 0, 0, 0, 0, 0, 0, 0]),
        ] {
            let bytes = [&member(0, &[], b"first")[..], tail].concat();
            assert_eq!(read(&bytes).unwrap(), b"first", "{what}");
        }
        // Once its header is complete, a second member counts.
        let cut = [&member(0, &[], b"first")[..], &second[..12]].concat();
        assert_eq!(error(&cut), GzipError::Truncated);
    }

    #[test]
    fn a_broken_first_member_is_an_error() {
        let good = member(0, &[], &sample());
        for (what, bytes, expected) in [
            ("no input", &[][..], GzipError::Truncated),
            (
                "a wrong magic",
                b"\x1f\x8cxxxxxxxxxxxx",
                GzipError::BadMagic,
            ),
            (
                "a wrong method",
                b"\x1f\x8b\x07xxxxxxxxxxx",
                GzipError::UnsupportedMethod,
            ),
            ("a header cut short", &good[..9], GzipError::Truncated),
            ("no data", &good[..10], GzipError::Truncated),
            ("data cut short", &good[..5_000], GzipError::Truncated),
            (
                "a trailer cut short",
                &good[..good.len() - 1],
                GzipError::Truncated,
            ),
            (
                "a reserved block type",
                b"\x1f\x8b\x08\0\0\0\0\0\0\0\x07\0\0\0\0\0\0\0\0",
                GzipError::InvalidData,
            ),
        ] {
            assert_eq!(error(bytes), expected, "{what}");
        }
    }
}

#[cfg(test)]
mod snappy {
    use super::*;

    const HEADER: [u8; 16] = [
        0x82, b'S', b'N', b'A', b'P', b'P', b'Y', 0, 0, 0, 0, 1, 0, 0, 0, 1,
    ];

    fn raw(data: &[u8]) -> Vec<u8> {
        snap::raw::Encoder::new().compress_vec(data).unwrap()
    }

    fn block(data: &[u8]) -> Vec<u8> {
        let block = raw(data);
        let length = i32::try_from(block.len()).unwrap();
        [&length.to_be_bytes()[..], &block].concat()
    }

    fn stream(parts: &[&[u8]]) -> Vec<u8> {
        [&HEADER[..], &parts.concat()].concat()
    }

    fn read(bytes: &[u8]) -> Result<Vec<u8>, DecompressionError> {
        decompress(CompressionType::Snappy, bytes)
    }

    fn error(bytes: &[u8]) -> SnappyError {
        match read(bytes) {
            Err(DecompressionError::Snappy(error)) => error,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn blocks_are_joined_up_to_a_partial_length() {
        let blocks = stream(&[&block(b"one,"), &block(b""), &block(b"two")]);
        assert_eq!(read(&blocks).unwrap(), b"one,two");
        for tail in [&[0][..], &[0, 0], &[0, 0, 0]] {
            assert_eq!(read(&[&blocks, tail].concat()).unwrap(), b"one,two");
        }
        assert_eq!(read(&HEADER).unwrap(), b"");
    }

    /// snappy-java compares only the first header's magic, and a repeated header's magic
    /// and version.
    #[test]
    fn versions_count_only_in_repeated_headers() {
        let mut version_0 = HEADER;
        version_0[11] = 0;
        let first = [&version_0[..], &block(b"data")].concat();
        assert_eq!(read(&first).unwrap(), b"data");

        let joined = stream(&[&block(b"one,"), &HEADER, &block(b"two")]);
        assert_eq!(read(&joined).unwrap(), b"one,two");
        let joined = stream(&[&block(b"one,"), &version_0, &block(b"two")]);
        assert_eq!(
            error(&joined),
            SnappyError::IncompatibleVersion { version: 0 }
        );
        let cut = stream(&[&block(b"one,"), &HEADER[..15]]);
        assert_eq!(error(&cut), SnappyError::TruncatedHeader);
        // The right first four bytes but not the rest: the end of the stream.
        let mut other_magic = HEADER;
        other_magic[5] = b'X';
        let joined = stream(&[&block(b"one,"), &other_magic, &block(b"two")]);
        assert_eq!(read(&joined).unwrap(), b"one,");
    }

    #[test]
    fn without_the_header_the_input_is_one_raw_block() {
        for data in [&b"x"[..], b"short", &sample()] {
            assert_eq!(read(&raw(data)).unwrap(), data);
        }
        // Too short for a header, so raw, even though it starts like one: the magic's
        // first two bytes then read as a size.
        let expected = SnappyError::ImpossibleSize {
            compressed: 15,
            declared: 0x82 & 0x7f | usize::from(b'S') << 7,
        };
        assert_eq!(error(&HEADER[..15]), expected);
        assert_eq!(error(&[]), SnappyError::Empty);
    }

    #[test]
    fn a_broken_block_is_an_error() {
        let minus_two = (-2_i32).to_be_bytes();
        // A length of 2^32 - 1, then one literal byte.
        let four_gib = [0xff, 0xff, 0xff, 0xff, 0x0f, 0x00, b'x'];
        for (what, blocks, expected) in [
            (
                "a negative length",
                &minus_two[..],
                SnappyError::NegativeBlockSize { size: -2 },
            ),
            (
                "a length past the end",
                &[0, 0, 0, 5, 1, 2, 3, 4],
                SnappyError::Truncated,
            ),
            ("an empty block", &[0; 4], SnappyError::InvalidData),
            (
                "4 GiB declared by 7 bytes",
                &[&[0, 0, 0, 7][..], &four_gib].concat(),
                SnappyError::ImpossibleSize {
                    compressed: 7,
                    declared: 0xffff_ffff,
                },
            ),
            (
                "less data than declared",
                &[0, 0, 0, 3, 5, 0, b'x'],
                SnappyError::InvalidData,
            ),
        ] {
            assert_eq!(error(&stream(&[blocks])), expected, "{what}");
        }
    }

    /// The densest snappy there is: 64-byte copies of one byte.
    #[test]
    fn the_expansion_limit_admits_the_densest_block() {
        let zeros = vec![0; 1 << 20];
        let block = raw(&zeros);
        assert!(zeros.len() / block.len() >= 21, "{}", block.len());
        assert_eq!(read(&block).unwrap(), zeros);
    }
}

#[cfg(test)]
mod lz4 {
    use super::*;

    const MAGIC: [u8; 4] = [0x04, 0x22, 0x4d, 0x18];
    const END: [u8; 4] = [0; 4];

    /// The magic, the descriptor and its right checksum.
    fn header(descriptor: &[u8]) -> Vec<u8> {
        let checksum = XxHash32::oneshot(0, descriptor).to_le_bytes()[1];
        [&MAGIC, descriptor, &[checksum]].concat()
    }

    fn compressed(data: &[u8]) -> Vec<u8> {
        let block = lz4_flex::block::compress(data);
        let size = u32::try_from(block.len()).unwrap();
        [&size.to_le_bytes()[..], &block].concat()
    }

    fn stored(data: &[u8]) -> Vec<u8> {
        let size = u32::try_from(data.len()).unwrap() | 0x8000_0000;
        [&size.to_le_bytes()[..], data].concat()
    }

    /// The block with its checksum after it, of the bytes after its size.
    fn checksummed(block: Vec<u8>) -> Vec<u8> {
        let checksum = XxHash32::oneshot(0, &block[4..]).to_le_bytes();
        [block, checksum.to_vec()].concat()
    }

    fn read(parts: &[&[u8]]) -> Result<Vec<u8>, DecompressionError> {
        decompress(CompressionType::Lz4, &parts.concat())
    }

    fn error(parts: &[&[u8]]) -> Lz4Error {
        match read(parts) {
            Err(DecompressionError::Lz4(error)) => error,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn every_optional_part_of_the_frame_is_read() {
        let plain = header(&[0x60, 0x40]);
        let blocks = [compressed(b"one,one,one,one,"), stored(b"two")].concat();
        let data = b"one,one,one,one,two";
        assert_eq!(read(&[&plain, &blocks, &END]).unwrap(), data);

        // A content size, here a false one, is skipped.
        let sized = header(&[&[0x68, 0x40][..], &u64::MAX.to_le_bytes()].concat());
        assert_eq!(read(&[&sized, &blocks, &END]).unwrap(), data);

        let with_checksums = header(&[0x70, 0x40]);
        let blocks = [
            checksummed(compressed(b"one,one,one,one,")),
            checksummed(stored(b"two")),
        ]
        .concat();
        assert_eq!(read(&[&with_checksums, &blocks, &END]).unwrap(), data);
        for at in [blocks.len() - 1, blocks.len() - 5] {
            let mut bad = blocks.clone();
            bad[at] ^= 1;
            assert_eq!(
                error(&[&with_checksums, &bad, &END]),
                Lz4Error::BlockChecksum
            );
        }
    }

    #[test]
    fn the_content_checksum_and_what_follows_it_are_ignored() {
        let plain = header(&[0x60, 0x40]);
        let garbage = b"trailing garbage";
        assert_eq!(read(&[&plain, &stored(b"x"), &END, garbage]).unwrap(), b"x");
        let with_checksum = header(&[0x64, 0x40]);
        let wrong = [1, 2, 3, 4];
        let parts: [&[u8]; 5] = [&with_checksum, &stored(b"x"), &END, &wrong, garbage];
        assert_eq!(read(&parts).unwrap(), b"x");
        // Unverified, but it has to be there.
        assert_eq!(
            error(&[&with_checksum, &stored(b"x"), &END, &wrong[..3]]),
            Lz4Error::Truncated
        );
    }

    #[test]
    fn each_header_violation_has_kafkas_message() {
        let mut wrong_magic = header(&[0x60, 0x40]);
        wrong_magic[0] = 5;
        let mut wrong_checksum = header(&[0x60, 0x40]);
        wrong_checksum[6] ^= 1;
        for (bytes, message) in [
            (wrong_magic, "Stream unsupported (invalid magic bytes)"),
            (wrong_checksum, "Stream frame descriptor corrupted"),
            (header(&[0x61, 0x40]), "Reserved bits must be 0"),
            (header(&[0x62, 0x40]), "Reserved bits must be 0"),
            (
                header(&[0x40, 0x40]),
                "Dependent block stream is unsupported",
            ),
            (header(&[0x20, 0x40]), "Version 0 is unsupported"),
            (header(&[0xa0, 0x40]), "Version 2 is unsupported"),
            (header(&[0x60, 0x41]), "Reserved2 field must be 0"),
            (
                header(&[0x60, 0x30]),
                "Block size value must be between 4 and 7",
            ),
            (header(&[0x60, 0xc0]), "Reserved3 field must be 0"),
            (header(&[0x68, 0x40]), "Stream ended prematurely"),
        ] {
            assert_eq!(error(&[&bytes, &END]).to_string(), message);
        }
    }

    #[test]
    fn a_broken_block_is_an_error() {
        let plain = header(&[0x60, 0x40]);
        assert_eq!(error(&[&plain[..5]]), Lz4Error::Truncated);
        assert_eq!(error(&[&plain]), Lz4Error::Truncated);
        assert_eq!(error(&[&plain, &stored(b"x")]), Lz4Error::Truncated);
        assert_eq!(error(&[&plain, &stored(b"abc")[..6]]), Lz4Error::Truncated);
        // One byte over the 64 KiB this header allows, before the block is there.
        assert_eq!(
            error(&[&plain, &65_537_u32.to_le_bytes()]).to_string(),
            "Block size 65537 exceeded max: 65536"
        );
        // A match before the start of the block.
        assert_eq!(
            error(&[&plain, &[3, 0, 0, 0, 0x00, 9, 0], &END]),
            Lz4Error::InvalidBlock
        );
        // Valid lz4, but for more data than the header allows.
        assert_eq!(
            error(&[&plain, &compressed(&vec![0; 65_537]), &END]),
            Lz4Error::InvalidBlock
        );
        // Each larger size the header can name admits a block of that size.
        for (code, size) in [(5, 256 << 10), (6, 1 << 20), (7, 4 << 20)] {
            let data = vec![7; size];
            let large = header(&[0x60, code << 4]);
            assert_eq!(read(&[&large, &compressed(&data), &END]).unwrap(), data);
        }
    }

    #[test]
    fn kafkas_frame_is_written() {
        let batch = alluvium_records::test_util::with_records(
            alluvium_types::Offset::ZERO,
            CompressionType::Lz4,
            &[alluvium_records::NewRecord::default()],
        );
        let frame = &batch.as_bytes()[61..];
        // Kafka 4.4.0's Lz4BlockOutputStream writes these seven bytes first, always.
        assert_eq!(frame[..7], [0x04, 0x22, 0x4d, 0x18, 0x60, 0x40, 0x82]);
        // Seven bytes don't compress, so the record is stored as it is.
        assert_eq!(frame[7..11], [7, 0, 0, 0x80]);
        assert_eq!(frame[18..], END);
    }
}

#[cfg(test)]
mod zstd {
    use super::*;

    const SKIPPABLE: [u8; 11] = [0x5a, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3];

    fn frame(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0; zstd_safe::compress_bound(data.len())];
        let size = zstd_safe::compress(&mut out[..], data, 3).unwrap();
        out.truncate(size);
        out
    }

    fn read(bytes: &[u8]) -> Result<Vec<u8>, DecompressionError> {
        decompress(CompressionType::Zstd, bytes)
    }

    fn error(bytes: &[u8]) -> ZstdError {
        match read(bytes) {
            Err(DecompressionError::Zstd(error)) => error,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn frames_are_joined_and_skippable_ones_skipped() {
        let sample = sample();
        let parts = [
            &SKIPPABLE[..],
            &frame(b"one,"),
            &frame(b""),
            &SKIPPABLE,
            &frame(&sample),
            &SKIPPABLE,
        ];
        assert_eq!(
            read(&parts.concat()).unwrap(),
            [b"one,", &sample[..]].concat()
        );
        assert_eq!(read(&[]).unwrap(), b"", "no input is no data");
    }

    #[test]
    fn a_cut_or_followed_frame_is_an_error() {
        let good = frame(&sample());
        for length in [1, 4, 6, good.len() / 2, good.len() - 1] {
            assert_eq!(error(&good[..length]), ZstdError::Truncated, "{length}");
        }
        assert!(matches!(
            error(&[&good[..], b"garbage"].concat()),
            ZstdError::Library { .. }
        ));
    }

    /// A frame header with no content size asks for its window in one byte: the exponent
    /// over 10, in the high five bits.
    #[test]
    fn a_window_over_128_mib_is_refused() {
        let with_window_log = |log: u8| {
            // One raw, last block of a single byte.
            vec![
                0x28,
                0xb5,
                0x2f,
                0xfd,
                0,
                (log - 10) << 3,
                0b1001,
                0,
                0,
                b'x',
            ]
        };
        assert_eq!(read(&with_window_log(27)).unwrap(), b"x");
        for log in [28, 31] {
            let error = error(&with_window_log(log));
            assert!(
                error.to_string().contains("too much memory"),
                "{log}: {error}"
            );
        }
    }

    #[test]
    fn the_content_size_is_left_out_as_zstd_jni_leaves_it_out() {
        for level in [-131_072, -1, 3, 22] {
            let batch = alluvium_records::test_util::with_records(
                alluvium_types::Offset::ZERO,
                Compression::zstd(level).unwrap(),
                &[alluvium_records::NewRecord::default()],
            );
            let frame = &batch.as_bytes()[61..];
            assert_eq!(zstd_safe::get_frame_content_size(frame).ok(), Some(None));
            assert_eq!(read(frame).unwrap().len(), 7);
        }
    }
}

#[test]
fn levels_outside_a_codecs_range_are_refused() {
    for level in [i32::MIN, -2, 0, 10] {
        assert_eq!(
            Compression::gzip(level).unwrap_err(),
            BuildError::InvalidLevel {
                codec: CompressionType::Gzip,
                level
            }
        );
    }
    for level in [-131_073, 23] {
        let error = Compression::zstd(level).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("zstd doesn't support given compression level: {level}")
        );
    }
    for level in [-1, 1, 9] {
        assert!(Compression::gzip(level).is_ok(), "{level}");
    }
    assert_eq!(
        Compression::gzip(-1).unwrap(),
        CompressionType::Gzip.into(),
        "the default"
    );
    assert_eq!(Compression::zstd(3).unwrap(), CompressionType::Zstd.into());
}

/// The cap on the total: exactly the limit passes, and one byte less doesn't, whether the
/// format declares its size or it only shows as data arrives.
#[test]
fn the_batch_limit_is_exact_for_every_codec() {
    let data = sample();
    let size = u64::try_from(data.len()).unwrap();
    for codec in [
        CompressionType::None,
        CompressionType::Gzip,
        CompressionType::Snappy,
        CompressionType::Lz4,
        CompressionType::Zstd,
    ] {
        let record = alluvium_records::NewRecord {
            value: Some(&data),
            ..alluvium_records::NewRecord::default()
        };
        let batch = alluvium_records::test_util::with_records(
            alluvium_types::Offset::ZERO,
            codec,
            &[record],
        );
        let compressed = batch.as_bytes().slice(61..);
        let total = size + 11; // The record's other fields, with two 3-byte lengths.
        let run = |max| {
            let limits = DecompressionLimits {
                max_batch_bytes: Some(max),
                ..DecompressionLimits::default()
            };
            let mut decompressor = Decompressor::new(codec, compressed.clone(), &limits);
            let mut read = 0;
            loop {
                match decompressor.next_chunk() {
                    Ok(Some(chunk)) => read += chunk.len(),
                    Ok(None) => return Ok(read),
                    Err(error) => {
                        assert_eq!(decompressor.next_chunk(), Ok(None), "the end is final");
                        return Err(error);
                    }
                }
            }
        };
        assert_eq!(run(total).map(|read| read as u64), Ok(total), "{codec}");
        assert_eq!(
            run(total - 1),
            Err(DecompressionError::BatchTooLarge { max: total - 1 }),
            "{codec}"
        );
    }
}

/// A zstd frame may say how much it holds, and is then refused before any work.
#[test]
fn a_declared_size_over_the_limit_is_refused_at_once() {
    let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0b1100_0000, 0];
    frame.extend((1_u64 << 40).to_le_bytes());
    let limits = DecompressionLimits {
        max_batch_bytes: Some(1 << 30),
        ..DecompressionLimits::default()
    };
    let mut decompressor = Decompressor::new(CompressionType::Zstd, Bytes::from(frame), &limits);
    assert_eq!(
        decompressor.next_chunk(),
        Err(DecompressionError::BatchTooLarge { max: 1 << 30 })
    );
    assert!(format!("{decompressor:?}").contains("codec: Zstd, produced: 0"));
}
