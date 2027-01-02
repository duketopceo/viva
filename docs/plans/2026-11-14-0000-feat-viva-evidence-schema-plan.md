---
title: "VIVA — Evidence + Assessment Schema Slice"
type: feat
date: 2026-11-14
artifact_contract: ce-unified-plan/v1
artifact_readiness: implementation-ready
product_contract_source: docs/plans/2026-11-12-0000-feat-viva-v1-plan.md
execution: code
origin_plan: docs/plans/2026-11-12-0000-feat-viva-v1-plan.md
---

# VIVA — Evidence + Assessment Schema Slice

## Goal Capsule

- **Objective:** Persist three-category evidence and first-class assessment records so every claim is `static | observed | inferred` with source anchors (and observed rows require a real execution record).
- **Means:** Schema + typed APIs in `viva-db` that enforce category boundaries; explain continues to *label* categories in-memory (persistence of explain output deferred).
- **Authority:** `docs/BRIEF.md` → origin plan U3 → this slice → `AGENTS.md` / luke-agents.
- **Stop conditions:** schema rejects category-less evidence and observed-without-valid-execution_ref; observed evidence whose commit differs from its execution record is rejected; assessment round-trips all fields; existing indexer + explain tests stay green; `cargo test --workspace` + clippy `-D warnings`.
- **Execution profile:** `ce-work` consumes units in order; test-first on schema constraints.
- **Who finishes:** implementing agent.

---

## Product Contract

Maps to origin **U3** / **R4–R6**, **R14–R16**, **KTD3**, **KTD4**, **KTD6**. Indexer output remains the only source of minting **static** rows from symbols; tutor (later) mints **inferred** only; exercises mint **observed** only.

### Requirements (slice-local)

| Slice ID | Maps to origin | Obligation |
|---|---|---|
| ES1 | R4, KTD3 | Evidence rows carry category enum + file:line + commit; inferred rows also require non-null `model` and `prompt_version`. |
| ES2 | R4, KTD4 | Observed evidence requires `execution_ref` FK to an execution-record row that stores inputs, environment, `command` and `commit_sha`, plus `working_tree_fingerprint` when the tree is dirty; insert without it, with a missing ref, or with a `commit_sha` different from the execution record's fails. |
| ES3 | R14–R16, KTD6 | Assessment rows append-only with question, response, rubric, refs, commit (plus `working_tree_fingerprint` when the tree is dirty), hints, verification. |
| ES4 | RS-dash | Existing HTML explain still labels categories; does not invent graph anchors. |

### Scope Boundaries

**In:** `viva-db` migrations/types/APIs; execution-record table; tests; ROADMAP U3 evidence when done.

**Deferred:** explain/audit persistence of evidence rows (follow-up); tutor dialogue (U8); exercise sandbox (U9); FTS5 (U4 remainder); Rune UI (U6).

---

## Implementation Units

| Unit | Title | Depends |
|---|---|---|
| ES-U1 | Evidence + assessment + execution-record tables + CHECK/FK | — |
| ES-U2 | Store APIs + round-trip / rejection tests | ES-U1 |

### ES-U1. Evidence + assessment tables

- **Goal:** Schema enforces category and observed execution_ref integrity, including a matching revision.
- **Files:** `crates/viva-db/src/lib.rs` (or `schema/`).
- **Approach:** Tables as origin U3; `category` constrained to `static|observed|inferred`; CHECK that `observed` implies non-null `execution_ref`; `execution_ref` is a foreign key to an execution-record table that stores the run's inputs, environment, `command` and `commit_sha` (all non-null) and `working_tree_fingerprint` (non-null when the tree is dirty); assessment rows also store `working_tree_fingerprint` when dirty; observed evidence must have the same `commit_sha` as its execution record, enforced by a composite foreign key on (`execution_ref`, `commit_sha`) or a store-API check, and takes its fingerprint from that record; CHECK that `inferred` implies non-null `model` and `prompt_version`.
- **Verification:** `cargo test -p viva-db`.

### ES-U2. Store APIs + tests

- **Goal:** Insert/list APIs; rejection tests for ES1–ES3.
- **Test scenarios:** no category → fail; observed without execution_ref → fail; observed pointing at a missing execution record → fail; inferred without `model` → fail; inferred without `prompt_version` → fail; execution record round-trip preserves inputs, environment, `command` and `commit_sha`; observed evidence whose `commit_sha` differs from its execution record → fail; dirty-tree execution and assessment records round-trip `working_tree_fingerprint`; assessment round-trip; static row from indexer-shaped payload.
- **Verification:** `cargo test -p viva-db`.

---

## Verification Contract

| Gate | Command |
|---|---|
| Test | `cargo test --workspace` |
| Lint | `cargo clippy --workspace -- -D warnings` |
| Schema | `cargo test -p viva-db` |

## Definition of Done

- ES-U1–U2 complete; ROADMAP U3 checked with PR evidence.
- Categories never blurred; observed without a resolvable execution record at the same commit impossible at schema/API layer.
- Explain persistence remains deferred (not required for this slice).
