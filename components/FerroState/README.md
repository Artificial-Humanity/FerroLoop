# FerroState (`fl-state`)

<p align="center">
  <img src="docs/assets/ferrostate-hero.jpg" alt="FerroState agent memory illustration" width="100%" />
</p>

**Durable memory for coding agents: scoped memory, handoff snapshots, automatic git session checkpoints, weighted BM25 recall with sensitivity redaction, and a structural code index with a token-gain ledger.**

FerroState is an independent sub-product of the [FerroLoop](https://github.com/FerroLoop/Agent-Orchestration-Platform) suite. It replaces hand-kept Markdown files (`MEMORY.md`, `STATE.md`) with entries in a local database that an agent can search under a token budget and that sync between machines.

## What lives where

| Layer | Crate | Holds |
| --- | --- | --- |
| Domain model and algorithms | `fl-core` (FerroLoop) | `state`, `ferrostate`, `code_index`; the `StateStore` trait |
| Durable backend | `fl-store` (FerroLoop) | `RedbStore`, an embedded ACID store (`redb`) |
| Standalone entry point | `fl-state` (`components/FerroState`) | one import path for all of the above, plus `recall` and `redact` |

`fl-core` and `fl-store` are local path dependencies on `crates/core` and `crates/store` in the platform checkout. The `StateStore` trait is defined in `fl-core` in terms of its state types, so those types stay there; `fl-state` re-exports them rather than copying them.

The `fl state` command family and the `fl state mcp` stdio server are not part of this crate. They ship in the FerroLoop CLI, because the MCP server also serves FerroWire and workflow tools and shares the CLI's configuration. See [fl state mcp](#the-fl-state-mcp-server).

## Capabilities

### Scoped memory

Every entry has a scope, a concern and a slug.

- **Scopes** form a hierarchy: `workspace` → `group:<slug>` → `project:<slug>` → `agent:<name>` → `workflow:<slug>`. Entries with the same slug in different scopes are separate entries.
- **Concerns** are three: `memory` (a durable fact), `handoff` (a snapshot of where work stands) and `runtime` (a JSON value with a merge mode).
- A **memory** has a category (`warning`, `rule`, `decision`, `note`), a basis (`ruling`, `measured`, `inference`), a lifecycle (`active`, `retired`, `superseded`), a pinned flag, a one-line summary (up to 240 characters) and a body (up to 256 KiB).
- Every write adds a **revision**. Revisions form a DAG with parent links. Writing the same key again keeps one entry and extends its history. Two machines that write the same key converge by fast-forward, or record a conflict that an operator resolves. A runtime entry can merge by `last_writer` or by `append` (JSON arrays).

### Handoff snapshots

A handoff entry records `summary`, `shipped`, `in_flight`, `blockers`, `next_steps` and free-form `notes` (up to 64 KiB). It is the structured replacement for a `STATE.md` file: the next session reads one entry instead of a page of prose.

### Automatic git session checkpoints

`ferrostate::create_state_checkpoint` probes a repository with git and stores the result as a handoff entry: branch, `HEAD` sha, the latest commit subject, and one `XY path` line per dirty file (the list is capped at 200 entries; the full dirty count is kept). A session that ends mid-task leaves a resumable record without anyone writing it. A directory that is not a repository is refused and nothing is stored.

### Weighted BM25 search with sensitivity redaction

- `state::search_state_entries` ranks entries with field-weighted BM25. Weights: slug 3, summary 2, body 1 (`k1 = 1.2`, `b = 0.75`). Pinned memories score ×1.5; memories that are not active score ×0.25. Ties break by newest update, then by slug. Search is lexical and offline: no embeddings and no external service.
- Each hit carries the matched terms, a snippet and an estimated token cost (`ceil(chars / 4)`), so a caller can fit recall into a budget.
- `recall::search_store` searches a whole store, applies the shared limits (default 10, at most 100) and returns the match count before the cut.
- An entry can be marked `sensitive`. The flag is sticky: clearing it never erases history, and `ever_sensitive` stays set so the whole revision stream stays off non-private remotes.
- `redact::redact_sensitive_entry` and `redact::redact_sensitive_hit` replace the content of a sensitive entry, and a hit's snippet, with `[REDACTED]` for readers who are not the owner. Identity (id, scope, slug, revision, timestamps) is kept. Local callers (the CLI and the MCP server) are trusted and see full entries; the FerroLoop Hub applies the same redaction to non-owners.

### Workspace import

`ferrostate::scan_workspace_import` and `apply_workspace_import` bring existing `.agents/memory/` files and `Notes/*/STATE.md` handoffs into the store. A failed entry is reported and skipped; it never aborts the run. Re-importing the same files does not undo an operator's retire or supersede decision.

### Structural code index with a token-gain ledger

- `code_index::scan_code_index` builds an in-memory index of declarations (names, kinds, line ranges, signatures) for `rs`, `ts`, `tsx`, `js`, `py`, `toml` and `md` files. It skips `.git`, `target`, `node_modules`, `dist` and `.next`, files over 1 MiB, non-UTF-8 files and symlinked roots.
- `search_code_index` answers three queries: `Def` (find a definition), `Search` (ranked text search) and `Outline` (the declarations of a file). A hit returns a snippet, not the file.
- Each query reports how many tokens it saved compared with reading the whole file. `record_token_gain_index` and `record_token_gain_query` keep a running ledger as an ordinary state entry (`ferrostate-token-gain`), so the proof of savings syncs like any other memory. `load_token_gain` reads it.

## Use as a library

With a platform checkout next to your project directory, add this dependency to your `Cargo.toml`.

```toml
[dependencies]
fl-state = { path = "../Agent-Orchestration-Platform/components/FerroState" }
```

```rust
use fl_state::state::{
    MemoryBasis, MemoryCategory, MemoryEntry, MemoryLifecycle, SensitivityPatch,
    StatePayload, StateScope, UpsertStateArgs,
};
use fl_state::{At, RedbStore, StateStore, recall::search_store};

let store = RedbStore::open(std::path::Path::new("state.redb"))?;
store.upsert_state(UpsertStateArgs {
    scope: StateScope::Project("alpha".into()),
    slug: "build-cache".into(),
    sensitivity: SensitivityPatch::Inherit,
    payload: StatePayload::Memory(MemoryEntry {
        category: MemoryCategory::Rule,
        basis: MemoryBasis::Measured,
        lifecycle: MemoryLifecycle::Active,
        superseded_by: None,
        pinned: true,
        summary: "Clear the build cache after a toolchain bump".into(),
        body: "A stale cache hid a linker error for two days.".into(),
    }),
    at: At::from_unix_millis(1_700_000_000_000),
    by: "worker".into(),
})?;

let (hits, total) = search_store(&store, "build cache", None, None, Some(5))?;
```

The same program is in [examples/quickstart.rs](examples/quickstart.rs): `cargo run --example quickstart` from `components/FerroState`.

| Module | Holds |
| --- | --- |
| `state` | scopes, entries, revisions, merge rules, `search_state_entries` |
| `ferrostate` | checkpoints and the workspace importer |
| `code_index` | the code index, code search and the token-gain ledger |
| `recall` | store-wide search with the shared limits |
| `redact` | redaction of sensitive entries and hits |

## The `fl state mcp` server

The FerroLoop CLI serves state over MCP (newline-delimited JSON-RPC on stdio) with `fl state mcp`. It opens the store for each tool call, so the store's file lock is never held while it waits for input. The state tools are:

| Tool | Does |
| --- | --- |
| `state_get`, `state_list` | read entries |
| `state_render` | render a Markdown summary (sensitive entries excluded unless asked) |
| `state_set_memory`, `state_set_handoff`, `state_set_runtime` | write the three concerns |
| `fl_memory_search` | BM25 recall |
| `fl_state_checkpoint` | git session checkpoint |
| `fl_code_def`, `fl_code_search`, `fl_code_outline`, `fl_batch_search` | code index queries |

The same server also exposes agent registry, messaging and workflow tools from other FerroLoop sub-products.

## Design records

- [State database design](docs/specs/2026-10-22-state-database-design.md): scopes, the three concerns, the revision DAG, sync over a git ref, sensitivity.
- [FerroState design](docs/specs/2026-10-28-ferrostate-design.md): BM25 recall, the workspace importer, checkpoints, the code index and the token-gain ledger, and the redaction rules.

They were written inside FerroLoop and keep its paths and crate names.

## Verification

Run these commands from `components/FerroState` in the platform checkout.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --workspace -- -D warnings
cargo test --workspace
```

## License

Apache-2.0. See [LICENSE](LICENSE).
