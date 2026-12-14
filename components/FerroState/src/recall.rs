//! Ranked recall over a [`StateStore`], with the limits every surface shares.

use fl_core::state::{StateConcern, StateEntry, StateScope, StateSearchHit, search_state_entries};
use fl_core::store::{StateStore, StoreError};

/// Hits returned when the caller gives no limit.
pub const DEFAULT_SEARCH_LIMIT: usize = 10;
/// Most hits any caller may ask for.
pub const MAX_SEARCH_LIMIT: usize = 100;

/// The limit to use for a caller-supplied value: the default when absent, never
/// above [`MAX_SEARCH_LIMIT`].
pub fn effective_search_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_SEARCH_LIMIT).min(MAX_SEARCH_LIMIT)
}

/// Rank `entries` against `query` and keep the top `limit`. The second value is
/// the number of entries that matched before the cut.
pub fn collect_search_hits(
    entries: &[StateEntry],
    query: &str,
    scope: Option<&StateScope>,
    concern: Option<StateConcern>,
    limit: usize,
) -> (Vec<StateSearchHit>, usize) {
    let all = search_state_entries(entries, query, scope, concern, usize::MAX);
    let total = all.len();
    (all.into_iter().take(limit).collect(), total)
}

/// Search every entry in `store`. `limit` goes through [`effective_search_limit`].
pub fn search_store<S: StateStore>(
    store: &S,
    query: &str,
    scope: Option<&StateScope>,
    concern: Option<StateConcern>,
    limit: Option<usize>,
) -> Result<(Vec<StateSearchHit>, usize), StoreError> {
    let entries = store.list_state(None, None)?;
    Ok(collect_search_hits(
        &entries,
        query,
        scope,
        concern,
        effective_search_limit(limit),
    ))
}
