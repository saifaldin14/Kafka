# Record batch v2

This page describes the bytes of a Kafka record batch with magic 2, the only record format Alluvium reads ([ADR-0007](../adr/0007-record-batches-stored-in-wire-format.md), [KIP-724](https://cwiki.apache.org/confluence/display/KAFKA/KIP-724%3A+Drop+support+for+message+formats+v0+and+v1)). The same bytes are the `records` field of Produce and Fetch and the contents of a log segment. Kafka's authority is the class comment of [DefaultRecordBatch](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java) at 4.4.0. Alluvium's decoder is [`alluvium-records`](../crates/alluvium-records.md).

All integers are big-endian two's complement. Every field is signed except the CRC. The [format page test](../../crates/alluvium-records/tests/format_page.rs) checks this page against the decoder: every field's offset, width and type, each attribute bit, each absent value, the example's hex dump and values, the example record's bytes and values, and each error's condition, name and code.

## Layout

The fixed header is 61 bytes. The records follow from byte 61; in a compressed batch, the compressed record data does.

| Offset | Width | Field | Type | Meaning |
|---|---|---|---|---|
| 0 | 8 | base offset | int64 | Offset of the first record. |
| 8 | 4 | length | int32 | Number of bytes after this field, to the end of the batch. |
| 12 | 4 | partition leader epoch | int32 | Leader epoch assigned by the broker that appended the batch. |
| 16 | 1 | magic | int8 | Format version, 2. |
| 17 | 4 | CRC | uint32 | CRC-32C (Castagnoli) of bytes 21 to the end of the batch. |
| 21 | 2 | attributes | int16 | Flags; see [Attributes](#attributes). |
| 23 | 4 | last offset delta | int32 | Offset of the last record minus the base offset. |
| 27 | 8 | base timestamp | int64 | Milliseconds since the Unix epoch that each record's timestamp delta is added to; usually the first record's timestamp. With attribute bit 6, it is the delete horizon, and the deltas are still added to it. |
| 35 | 8 | max timestamp | int64 | Largest record timestamp; with LogAppendTime, the broker's append time. |
| 43 | 8 | producer ID | int64 | The idempotent or transactional producer that wrote the batch. |
| 51 | 2 | producer epoch | int16 | That producer's epoch. |
| 53 | 4 | base sequence | int32 | Sequence number of the first record. |
| 57 | 4 | record count | int32 | Number of records in the batch. Compaction removes records but keeps the base offset and last offset delta, so the count can be less than last offset delta + 1. |

### Prefix and length

The base offset and length are the 12-byte log prefix (Kafka's `LOG_OVERHEAD`), common to every record format. The length counts only the bytes after it, so a batch occupies `12 + length` bytes. The smallest v2 batch, a 61-byte header with no records, has length 49.

The magic byte is byte 16 in every format, but bytes 12–15 before it are the CRC in v0 and v1 and the partition leader epoch in v2. So a reader checks the length, then the magic, and only then reads the rest of the header. Alluvium's framer does the same; see [Errors](#errors).

The CRC covers everything after itself and skips the base offset, length, partition leader epoch and magic, so a broker can assign offsets and a leader epoch without recomputing it. `RecordBatch::ensure_valid` checks it. Setting the max timestamp or timestamp type does need a new CRC, which `RecordBatchMut` writes.

## Attributes

Every defined bit is in the low byte, byte 22 of the batch.

| Bits | Meaning |
|---|---|
| 0–2 | Compression codec: 0 none, 1 gzip, 2 snappy, 3 lz4, 4 zstd. Ids 5–7 name no codec, which is an error. |
| 3 | Timestamp type: 0 is CreateTime (the producer's clock); 1 is LogAppendTime (the broker's clock), and every record's timestamp is the max timestamp. |
| 4 | Transactional: the batch belongs to a transaction. |
| 5 | Control: the records are control records, such as transaction markers. |
| 6 | Delete horizon: the base timestamp holds the time after which compaction may remove this batch's tombstones and transaction markers. |
| 7–15 | Unused. Reading a flag ignores them; the raw attributes value keeps them as written. |

## Absent values

Kafka writes -1, all bytes `FF`, when a field has no value:

| Field | Kafka constant | Written when |
|---|---|---|
| partition leader epoch | `NO_PARTITION_LEADER_EPOCH` | No leader epoch was assigned. |
| base timestamp, max timestamp | `NO_TIMESTAMP` | The batch has no timestamp, such as the base timestamp of a batch emptied by compaction. |
| producer ID | `NO_PRODUCER_ID` | The producer is neither idempotent nor transactional. |
| producer epoch | `NO_PRODUCER_EPOCH` | As for the producer ID. |
| base sequence | `NO_SEQUENCE` | As for the producer ID. |

Any other negative value in these fields is malformed, and the typed reads return an [error](#errors). For the two timestamps, `alluvium-records` also has raw reads that return the field as written, because Kafka accepts some of those values; the [crate guide](../crates/alluvium-records.md#errors) explains which read to use.

## Example

These are the first 61 bytes of a batch of five gzip-compressed records from a transactional producer, appended with LogAppendTime. The batch is constructed for this page. Its compressed records, bytes 61–147, are omitted, so its CRC is a placeholder that can't be checked here.

```text
00000000: 00 00 00 00 00 00 00 64 00 00 00 88 00 00 00 03
00000010: 02 de ad be ef 00 19 00 00 00 04 00 00 01 8b cf
00000020: e5 68 00 00 00 01 8b cf e5 68 fa 00 00 00 00 00
00000030: 00 00 07 00 01 00 00 00 0a 00 00 00 05
```

Read each field at its offset from the [layout](#layout):

| Offset | Bytes | Field | Value |
|---|---|---|---|
| 0 | `00 00 00 00 00 00 00 64` | base offset | `100` |
| 8 | `00 00 00 88` | length | `136` |
| 12 | `00 00 00 03` | partition leader epoch | `3` |
| 16 | `02` | magic | `2` |
| 17 | `de ad be ef` | CRC | `0xDEADBEEF` |
| 21 | `00 19` | attributes | `0x0019` |
| 23 | `00 00 00 04` | last offset delta | `4` |
| 27 | `00 00 01 8b cf e5 68 00` | base timestamp | `1700000000000` |
| 35 | `00 00 01 8b cf e5 68 fa` | max timestamp | `1700000000250` |
| 43 | `00 00 00 00 00 00 00 07` | producer ID | `7` |
| 51 | `00 01` | producer epoch | `1` |
| 53 | `00 00 00 0a` | base sequence | `10` |
| 57 | `00 00 00 05` | record count | `5` |

Then work out the values the header implies:

| Derived value | Rule | Value |
|---|---|---|
| batch size | 12 + length | `148` |
| last offset | base offset + last offset delta | `104` |
| next offset | last offset + 1 | `105` |
| last sequence | base sequence + last offset delta, wrapping from 2147483647 to 0; absent (-1) without a base sequence | `14` |
| low attribute byte | byte 22 in binary, bit 7 first | `0001 1001` |
| compression | attribute bits 0–2 | `gzip` |
| timestamp type | attribute bit 3 | `LogAppendTime` |
| transactional | attribute bit 4 | `true` |
| control batch | attribute bit 5 | `false` |
| delete horizon | the base timestamp if attribute bit 6 is set, otherwise none | `none` |
| base time | base timestamp, with its UTC time | `1700000000000 (2023-11-14T22:13:20.000Z)` |
| record timestamp | with LogAppendTime, the max timestamp for every record | `1700000000250` |

`RecordBatch`'s `Display` prints the same header in Kafka's `toString` order:

```text
RecordBatch(magic=2, offsets=[100, 104], count=5, producerId=7, producerEpoch=1, sequence=[10, 14], partitionLeaderEpoch=3, isTransactional=true, isControlBatch=false, compression=gzip, timestampType=LogAppendTime, crc=3735928559)
```

## Records

After the header come the records, back to back. In a compressed batch they are compressed together as one stream, in the codec's [framing](#compressed-records), and this layout is what the stream decompresses to. Kafka's authority is the class comment of [DefaultRecord](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java).

| Field | Encoding | Meaning |
|---|---|---|
| length | varint | Number of bytes in the record after this field. |
| attributes | int8 | Unused; Kafka writes 0. |
| timestamp delta | varlong | Milliseconds to add to the base timestamp. Ignored with LogAppendTime. |
| offset delta | varint | Number to add to the base offset, and to the base sequence if there is one. |
| key length | varint | Bytes in the key. Negative means the key is null; Kafka writes -1. |
| key | bytes | Absent if null. |
| value length | varint | As for the key. A null value is a tombstone in a compacted topic. |
| value | bytes | Absent if null. |
| header count | varint | Number of headers. |
| headers | see below | That many headers. |

Each header is:

| Header field | Encoding | Meaning |
|---|---|---|
| header key length | varint | Bytes in the key. A header key can't be null, so this is never negative. |
| header key | bytes | UTF-8 text. |
| header value length | varint | Bytes in the value. Negative means the value is null; Kafka writes -1. |
| header value | bytes | Absent if null. |

A varint is a zigzag-encoded int32 in at most 5 bytes, and a varlong a zigzag-encoded int64 in at most 10. Zigzag maps 0, -1, 1, -2 to 0, 1, 2, 3, so small numbers of either sign stay short. The result is written 7 bits per byte, least significant group first, and bit 7 of each byte says whether another follows. To decode `f4 03`: drop the top bits to get `74 03`, which is 3 × 128 + 116 = 500; zigzag 500 is even, so the value is 500 / 2 = 250.

### Compressed records

| Codec | Framing of the bytes after the header |
|---|---|
| gzip | One or more [RFC 1952](https://www.rfc-editor.org/rfc/rfc1952) members. Kafka writes one. |
| snappy | snappy-java's: the magic `82 53 4e 41 50 50 59 00`, then the version and the lowest compatible version, both int32 1; then for each block of up to 32 KiB of data, its compressed length as an int32 and that much raw snappy. Without the magic, the whole is one raw snappy block. |
| lz4 | One [LZ4 frame](https://github.com/lz4/lz4/blob/dev/doc/lz4_Frame_format.md) of independent blocks. Kafka writes version 1, no checksums and no content size, and blocks of up to 64 KiB. Unlike the rest of the batch, the frame is little-endian. |
| zstd | One or more [zstd frames](https://www.rfc-editor.org/rfc/rfc8878), with a window of at most 128 MiB. Kafka writes one, without its content size. |

A compressed batch doesn't say how large its records are. [ADR-0024](../adr/0024-decompressed-size-limits.md) explains how they are bounded.

### Example record

This is the fifth record of a CreateTime batch with the base offset, base timestamp and base sequence of the [example header](#example). It has two headers, the second with a null value.

```text
40 00 f4 03 08 0a 6f 72 64 65 72 04 34 32 04 0c 73 6f 75 72 63 65 06 77 65 62 0a 74 72 61 63 65 01
```

| Position | Record bytes | Field | Value |
|---|---|---|---|
| 0 | `40` | length | `32` |
| 1 | `00` | attributes | `0` |
| 2 | `f4 03` | timestamp delta | `250` |
| 4 | `08` | offset delta | `4` |
| 5 | `0a` | key length | `5` |
| 6 | `6f 72 64 65 72` | key | `order` |
| 11 | `04` | value length | `2` |
| 12 | `34 32` | value | `42` |
| 14 | `04` | header count | `2` |
| 15 | `0c` | header key length | `6` |
| 16 | `73 6f 75 72 63 65` | header key | `source` |
| 22 | `06` | header value length | `3` |
| 23 | `77 65 62` | header value | `web` |
| 26 | `0a` | header key length | `5` |
| 27 | `74 72 61 63 65` | header key | `trace` |
| 32 | `01` | header value length | `-1` |

With the header's values, the record's own are:

| Record value | How | Result |
|---|---|---|
| offset | base offset + offset delta | `104` |
| timestamp | base timestamp + timestamp delta | `1700000000250` |
| sequence | base sequence + offset delta, wrapping from 2147483647 to 0 | `14` |
| size | the length field's own bytes + length | `33` |

## Errors

Framing checks run first, then the v2 boundary or the header view, then the field reads in any order, then the records front to back. Each code is the one Kafka reports for the same check, or for its nearest one where Kafka has none. The [crate guide](../crates/alluvium-records.md#errors) explains the mappings that need it and where Alluvium is stricter than Kafka.

| Condition | Error | Kafka code |
|---|---|---|
| Length below 14, the smallest legacy record | `RecordSizeTooSmall` | `CORRUPT_MESSAGE` |
| Length above the configured maximum | `RecordSizeTooLarge` | `CORRUPT_MESSAGE` |
| Magic outside 0–2 | `InvalidMagic` | `CORRUPT_MESSAGE` |
| Complete batch with magic 0 or 1 | `UnsupportedMagic` | `INVALID_RECORD` |
| Complete v2 batch shorter than 61 bytes | `BatchTooSmall` | `CORRUPT_MESSAGE` |
| Fewer than 61 bytes given to the header view | `ShortHeader` | `CORRUPT_MESSAGE` |
| Stored CRC differs from the CRC of bytes 21 to the end | `CorruptRecord` | `CORRUPT_MESSAGE` |
| Codec id 5–7 | `UnknownCompressionCodec` | `UNKNOWN_SERVER_ERROR` |
| Negative base offset | `BaseOffset` | `INVALID_RECORD` |
| Last or next offset outside 0 to 2^63 − 1 | `OffsetOverflow` | `INVALID_RECORD` |
| Negative record count | `InvalidRecordCount` | `INVALID_RECORD` |
| Leader epoch, producer ID, producer epoch or sequence below -1, or a negative last sequence | `Identifier` | `INVALID_RECORD` |
| Timestamp below -1 | `Timestamp` | `INVALID_TIMESTAMP` |
| Batch ends inside or before a record's length | `PrematureEnd` | `INVALID_RECORD` |
| Bytes left after the last declared record | `RecordsRemaining` | `INVALID_RECORD` |
| Record length varint longer than 5 bytes | `RecordLengthTooLong` | `UNKNOWN_SERVER_ERROR` |
| Negative record length | `NegativeRecordSize` | `INVALID_RECORD` |
| Record length above the bytes left in the batch | `RecordTruncated` | `INVALID_RECORD` |
| Record fields take more or fewer bytes than its length | `RecordSizeMismatch` | `INVALID_RECORD` |
| Record field runs past the batch, or its varint is too long | `RecordStructure` | `INVALID_RECORD` |
| Negative header count | `NegativeHeaderCount` | `INVALID_RECORD` |
| Header count above the bytes left in the batch | `HeaderCountTooLarge` | `INVALID_RECORD` |
| Negative header key length | `NegativeHeaderKeySize` | `INVALID_RECORD` |
| Compressed: the data doesn't decompress | `Decompression` | `UNKNOWN_SERVER_ERROR` |
| Compressed: record length above the configured maximum | `RecordTooLarge` | `INVALID_RECORD` |
| Compressed: the data ends inside a record | `RecordPayloadEnded` | `INVALID_RECORD` |
| Compressed: the data ends inside a field being passed over | `SkipPastEnd` | `INVALID_RECORD` |
