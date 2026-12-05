# ADR-0022: Records reuses protocol codecs

- **Status:** Proposed
- **Date:** 2026-12-05

## Context

Kafka's [ControlRecordType.parseTypeId](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/ControlRecordType.java) checks the key version, then reads the key with `ControlRecordTypeSchema`. [ControlRecordUtils](https://github.com/apache/kafka/blob/4.4.0/clients/src/main/java/org/apache/kafka/common/record/internal/ControlRecordUtils.java) reads control values such as `LeaderChangeMessage` with the generated message and a `ByteBufferAccessor`.

Alluvium already [generates those data codecs](../protocol/codegen.md) against the protocol reader and writer. Records needs them and the wire primitives, but [ADR-0016](0016-layer-0-crates-may-depend-on-alluvium-types.md) rules out an edge between the two layer 0 codecs.

## Decision

On acceptance, supersede ADR-0016: retain its permission for layer 0 crates to use `alluvium-types` and its requirement that `alluvium-types` have no workspace dependencies. Permit **one additional direction**, `alluvium-records` to `alluvium-protocol`, for wire primitives and generated codecs. Record semantics (including which control-key versions to accept) belong in records, not in a generated schema.

Protocol must not depend on records. Its [records field](../../crates/alluvium-protocol/src/records.rs) carries opaque bytes or a deferred length and token; encoding a response does not require parsing a batch. Both codecs remain sans-I/O.

## Consequences

There is one implementation of each wire primitive and control schema. A consumer building records also builds the protocol crate, including API messages it may not use. No new third-party dependency or runtime is required for the edge itself.

On acceptance, add the single records-to-protocol entry to [the layer check](../../xtask/src/check_layers.rs), and cite this decision for the existing protocol-to-types entry. An allowed edge need not exist while an endpoint is absent. Once both endpoints are in the workspace, the checker requires an actual dependency. Records must therefore have a real use for protocol when its first code lands; no empty crate or dummy dependency. Add records-to-types when records first needs the domain types directly. No reverse edge is allowed.

## Alternatives considered

- **Keep both codecs independent and extract a wire crate.** Moving varints alone would not be enough: generated control types use the reader, writer, errors and message trait. Their code generation and tests would acquire another target. Revisit if a consumer demonstrates a build or dependency cost worth that split.
- **Keep the current ownership unchanged.** Reimplementing control payloads in records creates a second source of wire semantics. Making higher layers decode them instead prevents the records crate from interpreting a batch on its own.
