//! The README's library example: write one memory, then recall it.

use fl_state::recall::search_store;
use fl_state::state::{
    MemoryBasis, MemoryCategory, MemoryEntry, MemoryLifecycle, SensitivityPatch, StatePayload,
    StateScope, UpsertStateArgs,
};
use fl_state::{At, RedbStore, StateStore};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = RedbStore::open(&dir.path().join("state.redb"))?;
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
    for hit in &hits {
        println!(
            "{} {} score={} tokens={}",
            hit.entry.scope.as_wire(),
            hit.entry.slug,
            hit.score_millis,
            hit.estimated_tokens
        );
    }
    println!("{} of {total} matched", hits.len());
    Ok(())
}
