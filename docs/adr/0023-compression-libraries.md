# ADR-0023: Compression libraries

- **Status:** Accepted
- **Date:** 2026-12-22

## Context

A v2 batch's records may be compressed with gzip, snappy, lz4 or zstd. Kafka 4.4.0 uses the JDK's zlib, snappy-java 1.1.10.7, lz4-java 1.11.2 and zstd-jni 1.5.7-17 ([dependencies.gradle](https://github.com/apache/kafka/blob/4.4.0/gradle/dependencies.gradle)). Alluvium must read what every Kafka client writes and write what every Kafka client reads. It must also honor the per-codec levels of [KIP-390](https://cwiki.apache.org/confluence/display/KAFKA/KIP-390%3A+Support+Compression+Level): gzip 1 to 9, lz4 1 to 17, zstd -131072 to 22.

The bytes to decompress come from clients, so memory safety matters most here. The [priorities](../../.agents/skills/alluvium-engineering/SKILL.md) put security before speed unless a benchmark shows a need.

The numbers below are for 1 MiB of JSON order records on an Apple M3, one thread, best of 25 runs, crates at the versions listed. They compare libraries; they are not performance targets. REC-0152 measures the finished codecs.

| Library | Decompress MB/s | Compress MB/s (ratio) | `unsafe` lines in the crate |
|---|---|---|---|
| flate2 1.1.11 on miniz_oxide 0.9.1 | 402 | level 6: 50 (4.59) | flate2 36; miniz_oxide none, forbidden |
| flate2 1.1.11 on zlib-rs 0.6.10 | 635 | level 6: 88 (4.65) | zlib-rs 506 |
| lz4_flex 0.14.2, safe features | 2863 | 826 (2.70) | none compiled, forbidden |
| lz4_flex 0.14.2, unsafe | 4882 | 906 (2.70) | 73 |
| lz4 1.28.1 (C), fast / HC 9 / HC 12 | not measured | 856 (2.73) / 60 (3.23) / 17 (3.26) | C |
| snap 1.1.2 | 2139 | 843 (2.66) | 19 |
| zstd-safe 8.3.0 (C libzstd) | 1569 | level 3: 389 (4.56) | C |
| ruzstd 0.9.1 | 337 | fastest: 108 (3.73) | 39 |

## Decision

| Codec | Crate and features | Alluvium's own code |
|---|---|---|
| gzip | `flate2` with `rust_backend` (miniz_oxide), for raw deflate and the CRC-32 | The gzip header, trailer and concatenated members, as `GZIPInputStream` reads them |
| snappy | `snap`, for raw blocks | The xerial stream framing |
| lz4 | `lz4_flex` with `safe-encode`, `safe-decode` and `checked-decode`, for raw blocks; `twox-hash` with `xxhash32`, for the frame's checksums | Kafka's subset of the LZ4 frame |
| zstd | `zstd-safe` without default features, over libzstd | None: libzstd defines the frame |

- The framings are ours because Kafka's differ from the standard readers: which checksums are verified, what may follow the end, and which flags are refused.
- The locked `zstd-sys` bundles libzstd 1.5.7, the version Kafka 4.4.0 ships. Later versions arrive as ordinary dependency updates; the golden batches check them.
- `deny.toml` bans the C bindings this decision rejects, so that a dependency can't bring a second implementation in.

**Deviation: lz4 levels.** `compression.lz4.level` is accepted and validated over Kafka's whole range, but every level compresses with the fast compressor, which Kafka uses only at level 9, the default. Kafka's other levels use the high-compression (HC) compressor. The output is valid LZ4 that every client reads. What an operator can observe is a larger batch: on the data above, 17 to 21% larger than HC at levels 3 to 12 would be. This only arises when the broker itself recompresses to lz4 at a level other than 9.

## Consequences

- Only zstd's decompressor is C code. Its fuzz target matters most, and building Alluvium needs a C compiler.
- gzip is about 1.6 times slower than it could be. If REC-0152 shows that matters, `zlib-rs` is a feature change of `flate2`, with no change to our code.
- REC-0071 implements the lz4 deviation and documents it where the level is configured. A maintained, safe HC compressor, ours or a crate's, would end it.
- Six crates enter the main dependency graph for the safe codecs (`flate2`, `miniz_oxide`, its two Adler-32 crates, `crc32fast`, `snap`), plus `lz4_flex`, `twox-hash`, `zstd-safe` and `zstd-sys`.

## Alternatives considered

- **`zlib-rs` for gzip.** Faster, and a faithful port of zlib. Its 506 lines of `unsafe` would face the network, and gzip is the codec chosen least for throughput. Kept as the measured fallback.
- **A C binding for lz4.** It would give the HC levels. `lz4-sys` last had a release in September 2024 and embeds its own C code, and safe Rust already decompresses at 2.9 GB/s. A second C decompressor on the network path is a poor trade for smaller output at non-default levels.
- **`ruzstd` for zstd.** Pure Rust, but it decompresses 4.7 times slower and compresses only at its own "fastest" level, so KIP-390's zstd levels would mean nothing.
- **The `zstd` crate over `zstd-safe`.** It adds `Read` and `Write` wrappers we don't use: the window limit and the output bound are set through `zstd-safe` either way.
- **Each library's own framing** (`flate2::read::MultiGzDecoder`, `snap::read`, `lz4_flex::frame`). They implement the standard formats, not Kafka's: `snap::read` can't read xerial streams at all, `lz4_flex::frame` verifies the content checksum Kafka ignores, and `MultiGzDecoder` fails on the trailing bytes Java ignores.
