# ADR-0024: Limits on decompressed size

- **Status:** Accepted
- **Date:** 2026-12-22

## Context

A small compressed batch can expand enormously. gzip reaches about 1000 to 1, and zstd tens of thousands to 1, so a 1 MiB produce request can stand for gigabytes.

Kafka 4.4.0 never holds a decompressed batch in memory. It reads the batch as a stream through small buffers, one record at a time. `max.decompressed.message.bytes` ([TopicConfig](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/config/TopicConfig.java)) caps each record's body, checked against the record's declared length before the body is allocated ([DefaultRecord.readFrom](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java)). Its default is 2147483639, the largest array a JVM allocates: no practical limit. Nothing in Kafka bounds what a batch decompresses to in total.

That leaves two costs:

1. **Memory.** At the default, one record may declare almost 2 GiB, and Kafka allocates that before it has read a byte of it.
2. **CPU.** A batch of many small records passes any per-record cap, however large the total.

[security.md](../standards/security.md#untrusted-input) rule 5 said that the decompressed size is capped by `message.max.bytes` and the batch's declared size. Neither works. `message.max.bytes` limits the compressed batch, and ordinary data expands past it: a limit there would refuse batches Kafka accepts. A v2 batch declares no decompressed size.

## Decision

1. **Stream.** Decompression goes through a reader with a fixed-size output buffer per codec, sized as Kafka's. A batch is never decompressed whole.
2. **Cap each record as Kafka does,** with Kafka's key, default and error. The declared length is checked against the cap before anything is allocated.
3. **Allocate as bytes arrive.** A record's buffer grows with the bytes the codec has actually produced, never straight to its declared length. A false length costs nothing, at any cap. The outcome is Kafka's in every case.
4. **Offer a cap on the batch's total,** off by default, as `alluvium.max.decompressed.batch.bytes`. Past it, decompression stops with an error. It bounds the CPU one batch can cost. Kafka has no counterpart, so it is opt-in ([ADR-0010](0010-alluvium-is-its-own-platform.md)).

`alluvium-records` takes both caps as plain values in `DecompressionLimits`. It reads no configuration.

## Consequences

- At Kafka's defaults Alluvium accepts exactly what Kafka accepts, including a batch that decompresses to one 1 GiB record. The memory for it is spent only if the data is really there. Operators who take data from untrusted producers should lower `max.decompressed.message.bytes` and set the batch cap. The documentation of both keys says so.
- security.md rule 5 now describes this.
- CFG-0508 defines the key, and the validator (REC-F12) passes it on.
- Each codec has a decompression-bomb test, and the fuzz targets run with low caps.

## Alternatives considered

- **Kafka's per-record cap alone.** It leaves the CPU cost of a batch unbounded with no way to bound it.
- **A total cap by default,** for example 100 times the compressed size. Any default refuses some batch that Kafka accepts, such as highly repetitive logs under zstd.
- **A lower default for the per-record cap.** The same objection: it is a client-visible deviation. An operator can lower it in one line.
- **A cap on the compression ratio.** It is harder to choose than a size: legitimate ratios vary by orders of magnitude between codecs and data.
