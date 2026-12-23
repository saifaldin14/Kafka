//! `Decompressor` on arbitrary bytes as snappy: no panic, output and memory within their
//! limits, and data compressed with snappy decompresses to itself. Input without the framing's
//! header is read as raw snappy, so both forms are reached.
#![no_main]

use alluvium_types::CompressionType;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    alluvium_fuzz::records::decompress(CompressionType::Snappy, input);
});
