//! `Decompressor` on arbitrary bytes as gzip: no panic, output and memory within their
//! limits, and data compressed with gzip decompresses to itself.
#![no_main]

use alluvium_types::CompressionType;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    alluvium_fuzz::records::decompress(CompressionType::Gzip, input);
});
