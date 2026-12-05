# Crate deep dives

One document per crate, for contributors: how the crate works inside, where its state machines, invariants and tests are, and how to debug it. The [code map](../architecture.md#4-code-map) is the authority on each crate's layer and responsibility; a deep dive expands on it and never contradicts it.

A crate's deep dive is written from the [template](template.md) when the crate's first code lands, and updated in the same change as the code it describes. `cargo xtask docs new-crate-doc <crate>` writes a stub from the template, marked by its first line. The `crate-docs` CI step (`cargo xtask docs check-crates`) fails when a workspace crate has no deep dive and lists the stubs still to fill in.

Crates, in code-map order:

| Crate | Deep dive |
|---|---|
| `alluvium-types` | [alluvium-types.md](alluvium-types.md) |
| `alluvium-protocol` | [Stub](alluvium-protocol.md), to fill in DOCS-0124 |
| `alluvium-capture` | [alluvium-capture.md](alluvium-capture.md) |
| `alluvium-records` | [alluvium-records.md](alluvium-records.md) |
| `alluvium-storage` | Not written yet |
| `alluvium-raft` | Not written yet |
| `alluvium-metadata` | Not written yet |
| `alluvium-security` | Not written yet |
| `alluvium-controller` | Not written yet |
| `alluvium-replication` | Not written yet |
| `alluvium-group-coordinator` | Not written yet |
| `alluvium-txn-coordinator` | Not written yet |
| `alluvium-share-coordinator` | Not written yet |
| `alluvium-config` | Not written yet |
| `alluvium-observability` | Not written yet |
| `alluvium-network` | Not written yet |
| `alluvium-server` | Not written yet |
| `alluvium` | Not written yet |
| `alluvium-testkit` | Not written yet |
| `xtask` | [xtask.md](xtask.md) |
| `lint-canary` | [lint-canary.md](lint-canary.md) |
