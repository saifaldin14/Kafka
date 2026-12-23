# `alluvium-records`: deep dive

## Responsibility and layer

The [layer 0](../architecture.md#4-code-map) crate reads record batch bytes already in memory. Its [header view](../../crates/alluvium-records/src/batch.rs) owns a `Bytes` handle, not a parsed copy, and its [record iterator](../../crates/alluvium-records/src/record_iter.rs) yields keys, values and headers as slices of the same buffer. It uses domain newtypes and protocol error codes under [ADR-0022](../adr/0022-records-reuses-protocol-codecs.md). Protocol still treats record bytes as opaque.

## Kafka counterpart

[DefaultRecordBatch](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecordBatch.java) defines the offsets and big-endian reads. [Records](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/Records.java) defines the 12-byte prefix excluded from the length field. [ByteBufferLogInputStream](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/ByteBufferLogInputStream.java) checks length then magic before yielding a slice. [ADR-0007](../adr/0007-record-batches-stored-in-wire-format.md) sets the v2-only storage boundary. [DefaultRecord](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/DefaultRecord.java) defines the records inside a batch. The [record batch v2 format page](../formats/record-batch-v2.md) gives the byte layout, attribute bits, absent values and an annotated example.

## State machines

A header field is an absolute read. The [batch framer](../../crates/alluvium-records/src/framing.rs) advances only over a complete batch. If a nonempty prefix cannot yet be completed, it stops and `partial_tail()` exposes that exact slice. A corrupt prefix yields one error instead of a tail; no input is scanned for a possible next header.

`RecordBatch::records()` counts down the declared records. Each step parses one [record](../../crates/alluvium-records/src/record.rs) and stops the iteration at the first error. If bytes are left after the last declared record, that record is replaced by `RecordsRemaining`, as in Kafka, so only a fully consumed iterator proves the batch well formed. A batch that declares no records yields none, without a look at its codec or at what follows the header.

`RecordBatch::partial_records()` is the same iteration with the same checks and errors, but keeps only each record's offset, timestamp, size and whether it has a key. Validation uses it: it takes no handle on any key, value or header.

[`BatchBuilder`](../../crates/alluvium-records/src/builder.rs) builds one batch. It takes the header fields up front as `BatchOptions`, encodes each appended record into one buffer behind room for the header, and in `build()` compresses the records if a codec is set, writes the header and then the CRC. An append that fails leaves the builder as it was. A builder nothing was appended to builds nothing.

`write_limit` is advice, as in Kafka: `append` never enforces it. A caller that batches, such as Raft's accumulator, asks `has_room_for` before each append and `is_full` after it. The first record always fits. The size compared is exact without compression, and Kafka's estimate of 105% of the uncompressed records with it, because the records are compressed only in `build()`.

[`RecordBatchMut`](../../crates/alluvium-records/src/rewrite.rs) rewrites a batch's header in place, as a leader does when it appends one. `into_mut` takes over the buffer if it holds the only handle on it, and copies the whole batch otherwise, so a rewrite never shows through another handle. A batch sliced from a request frame is therefore copied once.

| Rewrite | Bytes written | CRC |
|---|---|---|
| `set_last_offset` | base offset | not covered, unchanged |
| `set_partition_leader_epoch` | partition leader epoch | not covered, unchanged |
| `set_max_timestamp`, new type or time | attributes, max timestamp, CRC | recomputed; attribute bits 7–15 are cleared, as Kafka clears them |
| `set_max_timestamp`, same type and time | none | unchanged, even if it was wrong |

## Invariants

`RecordBatch::view_header` checks the fixed 61-byte header fits. Every field's end is checked against that bound at compile time. The view keeps the original allocation alive, including when the caller supplied a slice; callers must account for the retained allocation, not just the header. `Display` and `Debug` read only header fields, never record bytes.

Iterating uncompressed records allocates nothing per record: headers are checked while the record is parsed, kept as one slice, and decoded only by `RecordHeaders::iter`. The [allocation test](../../crates/alluvium-records/tests/record_allocation.rs) fails on any heap use. `Debug` of a record prints keys and values as `PayloadSummary` and headers as a count.

## Events, metrics and flight recorder

None. The crate has no driver, I/O or state transitions to record.

## Errors

[`RecordError`](../../crates/alluvium-records/src/error.rs) owns the Kafka code mapping. A short header is corrupt. Typed accessors preserve the original domain error for an invalid offset or identifier; only nullable fields interpret `-1` as absent.

For a complete frame, `BatchFrame::into_v2` rejects v0/v1 as `UnsupportedMagic` with the signed base offset from the common prefix, without reading v2-only fields. This is the [ADR-0007](../adr/0007-record-batches-stored-in-wire-format.md)/KIP-724 boundary. Kafka's [ProduceRequest.validateRecords](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/requests/ProduceRequest.java) throws `InvalidRecordException` for non-v2 magic, hence `INVALID_RECORD` here. A magic byte outside 0–2 instead fails framing as `CORRUPT_MESSAGE`; an incomplete frame with legal legacy magic is still just a partial tail.

`compression_type()` reads attribute bits 0–2 only; `attributes()` returns all 16 bits as written, so reserved bits 7–15 are never lost by reading. Bits 3–6 are `timestamp_type()`, `is_transactional()`, `is_control_batch()` and `delete_horizon_ms()`, each reading its own bit regardless of the others; the delete horizon is the raw base-timestamp field, present only with bit 6. Ids 5–7 are `UnknownCompressionCodec`, mapped to `UNKNOWN_SERVER_ERROR`. That is deliberate parity, not a fallback: Kafka's `CompressionType.forId` throws `IllegalArgumentException`, which is not an `ApiException`, so both Produce paths (`validateRecords` before v7, the log append from v7) report it through `Errors.forException` as `UNKNOWN_SERVER_ERROR`. REC-0158 confirms this against a live broker.

`last_offset()` and `next_offset()` add the signed last-offset delta (and one) to the base offset with checked arithmetic. Kafka adds them as Java `long`s, which wrap. Here a result outside `[0, i64::MAX]` is `OffsetOverflow`, so no wrapped offset reaches a caller. It maps to `INVALID_RECORD`, which is what Kafka's nearest check, the offset-range rule in [LogValidator.validateBatch](https://github.com/apache/kafka/blob/4.4.0/storage/src/main/java/org/apache/kafka/storage/internals/log/LogValidator.java), throws. `record_count()` rejects a negative count with Kafka's `Found invalid record count … in magic v… batch` (`INVALID_RECORD`), the check Kafka's `RecordIterator` makes. It doesn't iterate, so a valid count says nothing about how many records are present.

`has_producer_id()` is true exactly when the raw producer id is ≥ 0, as Kafka's is, even where `producer_id()` would reject a malformed negative id. `last_sequence()` applies `increment_sequence`, a port of Kafka's `incrementSequence` over Java `int` arithmetic, to the base sequence and the last offset delta; it is `None` without a base sequence. For valid inputs it wraps from `i32::MAX` to 0 like `Sequence::wrapping_add`. A negative delta, which only malformed input has, can make Kafka's formula negative (never -1); Kafka returns that raw, and here it is an `Identifier` error.

`base_timestamp()` and `max_timestamp()` read Kafka's `NO_TIMESTAMP` (-1) as `None` and other values as a `WallTime`. A different negative value is a `Timestamp` error (`INVALID_TIMESTAMP`, the code Kafka's `LogValidator` uses when it rejects a timestamp). Kafka never rejects the header field itself: it validates each record's timestamp (base plus delta), and with the default `log.message.timestamp.before.max.ms` (`Long.MAX_VALUE`) it admits most negative ones; only those below `now - Long.MAX_VALUE` wrap out of its window. Any check that must accept what Kafka accepts reads `base_timestamp_ms()`/`max_timestamp_ms()`, which return the raw field. The partition leader epoch's `NO_PARTITION_LEADER_EPOCH` (-1) is likewise `None`.

`ensure_valid()` checks the declared size, then the CRC over byte 21 to the end of the view, and reports a mismatch as `CorruptRecord` with the base offset and both values (`CORRUPT_MESSAGE`). It is the only check that reads the whole batch, and it says nothing about the records inside. [`crc32c`](../../crates/alluvium-records/src/checksum.rs) uses the CPU's CRC instructions where it has them.

Record errors carry Kafka's messages and are `INVALID_RECORD`, with one exception. A record length varint of more than five bytes (`RecordLengthTooLong`) is `UNKNOWN_SERVER_ERROR`: Kafka's `ByteUtils.readVarint` throws `IllegalArgumentException` there, outside `DefaultRecord.readFrom`'s catch. The same varint in any field after the length is inside the catch, so it is `RecordStructure`.

A record's fields are read against the rest of the batch, not only its own length, because Kafka reads them that way. A key that runs into the next record is therefore a `RecordSizeMismatch`, and a key that runs past the batch a `RecordStructure`. A negative record length is reported at once as `NegativeRecordSize`. Kafka has that check only for compressed batches; for uncompressed ones it reads on and fails with another `InvalidRecordException`.

`Record::offset()` and `Record::sequence()` fail only for values malformed input produces, such as a negative offset delta on base offset 0. Kafka parses those records, so parsing doesn't fail here either; `offset_delta()` returns the delta as written. `timestamp_ms()` is raw and wraps like Java's `long`.

Mistakes in building a batch are [`BuildError`](../../crates/alluvium-records/src/error.rs)s, not `RecordError`s: they are the caller's, never the input's. They carry the messages of the `IllegalArgumentException`s Kafka's `MemoryRecordsBuilder` throws. Two of Kafka's checks have no error here because the types already make them: a producer's epoch can't be negative, and a header's name can't be null. An offset below the base offset is `OffsetBelowBase`; Kafka would write it as a negative delta.

## Tests

`cargo test --locked -p alluvium-records` runs the [hand-built header and boundary tests](../../crates/alluvium-records/tests/header.rs) and the [header property tests](../../crates/alluvium-records/tests/properties.rs). The property tests encode arbitrary headers from the shared boundary strategies (`alluvium_types::strategies`), so every sentinel and extreme is common. They read each field back through framing, cover all 65 536 attribute values exhaustively, and check the documented error for each corrupt length or magic. A failing case persists beside its test file as `tests/<file>.proptest-regressions`; commit it with the fix. The [format page test](../../crates/alluvium-records/tests/format_page.rs) reads the format page's tables, hex dump and summary line and checks each against the decoder, including one real failure per listed error. The [record tests](../../crates/alluvium-records/tests/records.rs) check each length and count rule against Kafka's message, using a [test-only encoder](../../crates/alluvium-records/tests/wire/mod.rs) that can write invalid values. The [builder tests](../../crates/alluvium-records/tests/builder.rs) check each option and each rule, and the [builder property tests](../../crates/alluvium-records/tests/builder_properties.rs) that whatever was appended parses back. Other crates' tests make batches with [`test_util`](../../crates/alluvium-records/src/test_util.rs) (`with_records`, `with_idempotent_records`, `with_transactional_records`), behind the `test-util` feature. The [integrity tests](../../crates/alluvium-records/tests/integrity.rs) flip each kind of covered and uncovered byte, and check which bytes each rewrite touches. The CRC itself is compared with a table-driven reference in its module's tests, at every alignment. The [record property tests](../../crates/alluvium-records/tests/record_properties.rs) parse arbitrary records back, and check that the full and partial iterators return the same records and errors on damaged batches too. The [records fuzz target](../../fuzz/fuzz_targets/records_batch.rs) checks all header fields against a sequential cursor. Replay an input with `cargo xtask fuzz records_batch <input>`.

## Debugging

Log or dump a batch with its `Display`, one line in Kafka's `RecordBatch.toString` order with the record count and producer id and epoch added: `RecordBatch(magic=2, offsets=[100, 104], count=5, producerId=7, producerEpoch=1, sequence=[10, 14], partitionLeaderEpoch=3, isTransactional=true, isControlBatch=false, compression=gzip, timestampType=LogAppendTime, crc=3735928559)`. It prints raw header values even where a typed accessor would fail, with offsets and sequences computed by Kafka's wrapping arithmetic and an unknown codec as `unknown(<id>)`. So it describes a malformed batch instead of hiding it. `Debug` adds ` size=<bytes>`. The [summary tests](../../crates/alluvium-records/tests/summary.rs) pin the format.

To decode a header by hand from a hex dump, follow the [format page](../formats/record-batch-v2.md#example). Start by comparing the signed length field with the **available** bytes: the total frame size is 12 plus the length field. A complete v2 frame declaring 48 has 60 bytes and fails `into_v2` with `BatchTooSmall` (`CORRUPT_MESSAGE`). If it declares 49 but only 60 bytes arrived, the framer returns those bytes as a partial tail instead. All 61 bytes pass the size check, regardless of whether the CRC or records are valid.

Check what slice the caller supplied and whether its first byte is the batch base offset. The layout view neither locates the header nor validates magic, length, CRC or records. If `ensure_valid` reports a mismatch, compare the frame's size with the bytes it was written with first: a view that is too long or too short has the wrong CRC too. A successful field read is not evidence of a valid batch.

For several batches, use `BatchFrames::new(bytes, max_record_size)` and iterate by reference to retain access to `partial_tail()` after exhaustion. The maximum applies to the declared record size, not to the size plus the log prefix. With 12 bytes present a bad size already fails; with 17 present a bad magic already fails, even if the remaining body hasn't arrived. The [framing tests](../../crates/alluvium-records/tests/framing.rs) pin that order and the exact recovered slices.
