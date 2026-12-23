//! `Decompressor` on arbitrary bytes as zstd: no panic, output and memory within their
//! limits, and data compressed with zstd decompresses to itself.
#![no_main]

use alluvium_types::CompressionType;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    alluvium_fuzz::records::decompress(CompressionType::Zstd, input);
});
