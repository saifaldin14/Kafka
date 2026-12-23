// Portions of this file are ported from Apache Kafka 4.4.0 and modified by Alluvium;
// each is marked `// Ported from:`. Apache Kafka is Copyright The Apache Software
// Foundation and licensed under the Apache License 2.0 (LICENSES/Apache-2.0.txt).
// See NOTICE.

//! CRC-32C (Castagnoli), the checksum of a v2 batch, by the CPU's CRC instructions where
//! it has them (SSE 4.2, `ARMv8`) and by tables where it doesn't. The choice is made at run
//! time, so one binary serves both.

use crate::batch::{ATTRIBUTES, CRC, put_field};

/// The CRC-32C of `bytes`.
// Parity: clients/src/main/java/org/apache/kafka/common/utils/internals/Crc32C.java@4.4.0 Crc32C.compute
pub fn crc32c(bytes: &[u8]) -> u32 {
    crc32c_append(0, bytes)
}

/// The CRC-32C of some bytes whose own is `crc`, followed by `bytes`: for a batch that
/// arrives in pieces. The CRC of no bytes is 0.
pub fn crc32c_append(crc: u32, bytes: &[u8]) -> u32 {
    crc32c::crc32c_append(crc, bytes)
}

/// Sets a batch's CRC field to the CRC of what follows it, so that the batch is valid:
/// the last step of building or rewriting one. `batch` holds the fixed header.
// Parity: clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java@4.4.0 DefaultRecordBatch.writeHeader
pub(crate) fn write_checksum(batch: &mut [u8]) {
    let crc = crc32c(batch.get(ATTRIBUTES..).unwrap_or_default());
    put_field::<CRC, 4>(batch, crc.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use proptest::collection::vec;
    use proptest::prelude::{any, prop_assert_eq, proptest};

    use super::{crc32c, crc32c_append};

    /// The reflected Castagnoli polynomial.
    const POLYNOMIAL: u32 = 0x82F6_3B78;

    /// One byte's worth of the bit-by-bit division, for each byte value.
    fn table() -> Vec<u32> {
        (0..256)
            .map(|byte| {
                (0..8).fold(byte, |crc: u32, _| {
                    if crc & 1 == 1 {
                        crc >> 1 ^ POLYNOMIAL
                    } else {
                        crc >> 1
                    }
                })
            })
            .collect()
    }

    /// CRC-32C from its definition, sharing nothing with the crate under test.
    fn reference(bytes: &[u8]) -> u32 {
        let table = table();
        !bytes.iter().fold(u32::MAX, |crc, byte| {
            let index = usize::try_from(crc & 0xff).expect("a byte") ^ usize::from(*byte);
            crc >> 8 ^ table[index]
        })
    }

    #[test]
    fn known_vectors() {
        // RFC 3720, appendix B.4. The RFC prints the bytes as sent, lowest first.
        let ascending: Vec<u8> = (0..32).collect();
        let descending: Vec<u8> = (0..32).rev().collect();
        let mut read_command = [0_u8; 48];
        read_command[..2].copy_from_slice(&[0x01, 0xc0]);
        read_command[16] = 0x14;
        read_command[22] = 0x04;
        read_command[27] = 0x14;
        read_command[31] = 0x18;
        read_command[32] = 0x28;
        read_command[40] = 0x02;
        for (bytes, expected) in [
            (&[0_u8; 32][..], 0x8a91_36aa),
            (&[0xff; 32], 0x62a8_ab43),
            (&ascending, 0x46dd_794e),
            (&descending, 0x113f_db5c),
            (&read_command, 0xd996_3a56),
        ] {
            assert_eq!(crc32c(bytes), expected, "{expected:#x}");
            assert_eq!(reference(bytes), expected, "{expected:#x}");
        }
        assert_eq!(crc32c(&[]), 0);
    }

    // Ported from: clients/src/test/java/org/apache/kafka/common/utils/internals/Crc32CTest.java@4.4.0
    // Crc32CTest.testValue.
    #[test]
    fn kafkas_vector() {
        assert_eq!(crc32c(b"Some String"), 608_512_271);
    }

    proptest! {
        /// Starts at every alignment and lengths past the size where the hardware path
        /// switches to three interleaved streams. CI runs this on `x86_64` and `aarch64`.
        #[test]
        fn the_accelerated_path_matches_the_definition(
            bytes in vec(any::<u8>(), 0..=65_536 + 16),
            start in 0..16_usize,
        ) {
            let bytes = bytes.get(start..).unwrap_or_default();
            prop_assert_eq!(crc32c(bytes), reference(bytes));
        }

        #[test]
        fn appending_pieces_equals_one_pass(pieces in vec(vec(any::<u8>(), 0..200), 0..8)) {
            let incremental = pieces.iter().fold(0, |crc, piece| crc32c_append(crc, piece));
            prop_assert_eq!(incremental, crc32c(&pieces.concat()));
        }
    }
}
