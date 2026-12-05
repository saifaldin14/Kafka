# ADR-0022: Same-layer dependencies of the record and protocol codecs

- **Status:** Accepted
- **Date:** 2026-12-05

## Context

Kafka's [ControlRecordType.parseTypeId](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/ControlRecordType.java) checks the key version, then reads the key with `ControlRecordTypeSchema`. [ControlRecordUtils](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/ControlRecordUtils.java) reads control values such as `LeaderChangeMessage` with the generated message and a `ByteBufferAccessor`.

Alluvium already [generates those data codecs](../protocol/codegen.md) against the protocol reader and writer. Records needs them and the wire primitives, but [ADR-0016](0016-layer-0-crates-may-depend-on-alluvium-types.md) rules out an edge between the two layer 0 codecs.

## Decision

This supersedes ADR-0016. A layer 0 crate may depend on `alluvium-types`, and `alluvium-types` depends on no workspace crate. The only additional same-layer direction permitted is `alluvium-records` to `alluvium-protocol`. Records uses protocol's wire primitives, generated codecs and Kafka `ErrorCode` registry. Record semantics (including which control-key versions to accept) belong in records, not in a generated schema.

Protocol must not depend on records. Its [records field](../../crates/alluvium-protocol/src/records.rs) carries opaque bytes or a deferred length and token; encoding a response does not require parsing a batch. Both codecs remain sans-I/O.

## Consequences

There is one implementation of each wire primitive and control schema. A consumer building records also builds the protocol crate, including API messages it may not use. No new third-party dependency or runtime is required for the edge itself.

The [layer check](../../xtask/src/check_layers.rs) lists records-to-protocol and protocol-to-types under this decision. An entry need not be used while an endpoint is absent. Once both crates exist, it must correspond to a dependency. The very first header decoder has a real consumer: its contextual record errors map to protocol's `ErrorCode`, including `CorruptMessage` for a corrupt batch. Do not duplicate that registry or use a protocol reader merely to satisfy the checker. Record decoding owns its limits; readers for variable-size fields must use those limits rather than assume the defaults for requests.

Add each direct edge to domain types when first needed. An unlisted same-layer edge, including the reverse direction, is an error.

## Alternatives considered

- **Keep both codecs independent and extract a wire crate.** Moving varints alone would not be enough: generated control types use the reader, writer, errors and message trait. Their code generation and tests would acquire another target. Revisit if a consumer demonstrates a build or dependency cost worth that split.
- **Keep the current ownership unchanged.** Reimplementing control payloads in records creates a second source of wire semantics. Making higher layers decode them instead prevents the records crate from interpreting a batch on its own.
