//! Iterates compressed batches with every codec. The first byte picks the codec and what
//! the rest is: the batch's compressed data as it is, or records to compress, whose
//! iteration must then match that of the same records uncompressed.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    alluvium_fuzz::records::compressed_batch(input);
});
