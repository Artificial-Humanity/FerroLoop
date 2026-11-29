import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { HubApiClient, HubApiError } from "../api/client";
import type { VendorCatalogResponse, VendorSummary } from "../types/api";

/**
 * Vendor list and vendor catalog hooks (#635). Nothing polls: a hook fetches when it mounts or
 * its vendor changes, and only when the module cache has no fresh answer.
 *
 * Cache policy (module level, keyed by Hub base URL and canonical vendor id, so reopening a
 * dialog does not fetch again at once):
 * - The vendor list is fresh for `VENDOR_LIST_TTL_MS`. It changes only when the Hub restarts.
 * - A catalog is fresh for `VENDOR_CATALOG_TTL_MS`, or until a provenance expires
 *   (`observed_at_ms + max_age_ms`), whichever comes first.
 * - A catalog that is `stale` or carries an `error` is fresh only for
 *   `STALE_VENDOR_CATALOG_TTL_MS`: the Hub refreshes it in the background, so the next open
 *   fetches again. The same short time is the floor for a provenance expiry, so a browser clock
 *   that is ahead of the Hub clock does not cause a fetch on every render.
 * - Concurrent plain loads of one key share one request. A forced load (`refresh()`,
 *   `reload()`) always starts its own request, and plain loads never join it: a Peer's refresh
 *   can end in 403, and a hook that only wanted the catalog must not inherit that error. A
 *   forced answer still goes into the cache. Errors are not cached.
 * - When answers arrive out of order, the answer of the request that started last is kept.
 */

export const VENDOR_LIST_TTL_MS = 5 * 60_000;
export const VENDOR_CATALOG_TTL_MS = 60_000;
export const STALE_VENDOR_CATALOG_TTL_MS = 5_000;

interface Slot<T> {
  entry: { data: T; expiresAt: number; seq: number } | null;
  /** The plain request in flight, which other plain loads join. */
  inflight: Promise<T> | null;
  /** Forced requests in flight. Nothing joins them; they are tracked only for completeness. */
  forced: Set<Promise<T>>;
}

let requestSeq = 0;
const vendorLists = new Map<string, Slot<VendorSummary[]>>();
const catalogs = new Map<string, Slot<VendorCatalogResponse>>();

/** Forget every cached vendor answer (tests, or after the Hub or the session changes). */
export function clearVendorCaches(): void {
  vendorLists.clear();
  catalogs.clear();
}

function slotFor<T>(map: Map<string, Slot<T>>, key: string): Slot<T> {
  let slot = map.get(key);
  if (!slot) {
    slot = { entry: null, inflight: null, forced: new Set() };
    map.set(key, slot);
  }
  return slot;
}

function freshData<T>(slot: Slot<T> | undefined): T | null {
  return slot?.entry && slot.entry.expiresAt > Date.now() ? slot.entry.data : null;
}

/**
 * Resolve a fresh answer: the cached one, the plain request in flight, or a new request.
 * `force` always starts a new request. Plain loads join only plain requests, never a forced one.
 */
function load<T>(
  slot: Slot<T>,
  fetcher: () => Promise<T>,
  expiresAt: (data: T, fetchedAt: number) => number,
  force: boolean,
): Promise<T> {
  if (!force) {
    const fresh = freshData(slot);
    if (fresh !== null) return Promise.resolve(fresh);
    if (slot.inflight) return slot.inflight;
  }
  const seq = ++requestSeq;
  const request = fetcher().then((data) => {
    if (!slot.entry || slot.entry.seq < seq) {
      slot.entry = { data, expiresAt: expiresAt(data, Date.now()), seq };
    }
    return slot.entry.data;
  });
  if (force) slot.forced.add(request);
  else slot.inflight = request;
  const clear = () => {
    if (slot.inflight === request) slot.inflight = null;
    slot.forced.delete(request);
  };
  request.then(clear, clear);
  return request;
}

function catalogExpiresAt(catalog: VendorCatalogResponse, fetchedAt: number): number {
  const floor = fetchedAt + STALE_VENDOR_CATALOG_TTL_MS;
  if (catalog.stale || catalog.error) return floor;
  let at = fetchedAt + VENDOR_CATALOG_TTL_MS;
  for (const p of [catalog.models_source, catalog.permission_source]) {
    if (p.observed_at_ms !== null && p.max_age_ms !== null) {
      at = Math.min(at, Math.max(floor, p.observed_at_ms + p.max_age_ms));
    }
  }
  return at;
}

function listKey(client: HubApiClient): string {
  return client.getBaseUrl();
}

/** The Hub keys vendors by trimmed, ASCII-lowercase id. */
function catalogKey(client: HubApiClient, vendorId: string): string {
  return `${client.getBaseUrl()}\n${vendorId.trim().toLowerCase()}`;
}

function describe(err: unknown, fallback: string): { error: string; errorStatus: number | null } {
  return {
    error: err instanceof Error && err.message ? err.message : fallback,
    errorStatus: err instanceof HubApiError ? err.status : null,
  };
}

interface LoadState<T> {
  key: string | null;
  data: T | null;
  loading: boolean;
  error: string | null;
  errorStatus: number | null;
}

/** The vendors the Hub serves catalogs for, in the Hub's order. */
export function useVendors(apiClient?: HubApiClient) {
  const client = useMemo(() => apiClient ?? new HubApiClient(), [apiClient]);
  const key = listKey(client);
  const [state, setState] = useState<LoadState<VendorSummary[]>>(() => {
    const data = freshData(vendorLists.get(key));
    return { key, data, loading: data === null, error: null, errorStatus: null };
  });
  const session = useRef(0);

  const run = useCallback(
    (force: boolean) => {
      const current = ++session.current;
      const slot = slotFor(vendorLists, key);
      const cached = freshData(slot);
      if (!force && cached !== null) {
        setState({ key, data: cached, loading: false, error: null, errorStatus: null });
        return Promise.resolve();
      }
      setState((prev) => ({
        key,
        data: prev.key === key ? prev.data : null,
        loading: true,
        error: null,
        errorStatus: null,
      }));
      return load(slot, () => client.getVendors(), (_, at) => at + VENDOR_LIST_TTL_MS, force).then(
        (data) => {
          if (session.current === current) {
            setState({ key, data, loading: false, error: null, errorStatus: null });
          }
        },
        (err: unknown) => {
          if (session.current === current) {
            setState((prev) => ({
              ...prev,
              loading: false,
              ...describe(err, "Unable to load vendors"),
            }));
          }
        },
      );
    },
    [client, key],
  );

  useEffect(() => {
    void run(false);
    return () => {
      ++session.current;
    };
  }, [run]);

  const reload = useCallback(() => run(true), [run]);
  const current = state.key === key;
  return {
    vendors: current ? (state.data ?? []) : [],
    loading: current ? state.loading : true,
    error: current ? state.error : null,
    errorStatus: current ? state.errorStatus : null,
    /** Fetch the list again, bypassing the cache. */
    reload,
  };
}

/**
 * One vendor's catalog. `vendorId` null means no vendor is chosen: the hook is idle.
 *
 * `catalog` stays on screen while a reload or a refresh runs, and when a refresh fails.
 * `refresh()` asks the Hub to call the adapter now (`?refresh=1`). That is Owner-only on the
 * Hub, so a Peer's refresh ends in `error` with `errorStatus` 403; the catalog it had stays.
 */
export function useVendorCatalog(vendorId: string | null, apiClient?: HubApiClient) {
  const client = useMemo(() => apiClient ?? new HubApiClient(), [apiClient]);
  const id = vendorId?.trim() || null;
  const key = id ? catalogKey(client, id) : null;
  const [state, setState] = useState<LoadState<VendorCatalogResponse>>(() => {
    const slot = key ? catalogs.get(key) : undefined;
    const fresh = freshData(slot);
    return {
      key,
      data: fresh ?? slot?.entry?.data ?? null,
      loading: key !== null && fresh === null,
      error: null,
      errorStatus: null,
    };
  });
  const [refreshing, setRefreshing] = useState(false);
  const session = useRef(0);

  useEffect(() => {
    const current = ++session.current;
    setRefreshing(false);
    if (!id || !key) {
      setState({ key: null, data: null, loading: false, error: null, errorStatus: null });
      return;
    }
    const slot = slotFor(catalogs, key);
    const cached = freshData(slot);
    // An expired answer stays visible while the new one loads.
    setState({
      key,
      data: cached ?? slot.entry?.data ?? null,
      loading: cached === null,
      error: null,
      errorStatus: null,
    });
    if (cached === null) {
      load(slot, () => client.getVendorCatalog(id), catalogExpiresAt, false).then(
        (data) => {
          if (session.current === current) {
            setState({ key, data, loading: false, error: null, errorStatus: null });
          }
        },
        (err: unknown) => {
          if (session.current === current) {
            setState((prev) => ({
              ...prev,
              loading: false,
              ...describe(err, "Unable to load the vendor catalog"),
            }));
          }
        },
      );
    }
    return () => {
      ++session.current;
    };
  }, [client, id, key]);

  // The refresh this hook is running, tagged with the session it belongs to.
  const running = useRef<{ session: number; promise: Promise<void> } | null>(null);

  /** A call while a refresh of the same vendor runs returns that refresh's promise. */
  const refresh = useCallback((): Promise<void> => {
    if (!id || !key) return Promise.resolve();
    const current = session.current;
    if (running.current && running.current.session === current) return running.current.promise;
    setRefreshing(true);
    setState((prev) => ({ ...prev, error: null, errorStatus: null }));
    const promise = load(
      slotFor(catalogs, key),
      () => client.getVendorCatalog(id, { refresh: true }),
      catalogExpiresAt,
      true,
    )
      .then(
        (data) => {
          if (session.current === current) {
            setState({ key, data, loading: false, error: null, errorStatus: null });
          }
        },
        (err: unknown) => {
          if (session.current === current) {
            setState((prev) => ({ ...prev, ...describe(err, "Unable to refresh the vendor catalog") }));
          }
        },
      )
      .finally(() => {
        if (running.current?.promise === promise) running.current = null;
        if (session.current === current) setRefreshing(false);
      });
    running.current = { session: current, promise };
    return promise;
  }, [client, id, key]);

  const current = state.key === key;
  return {
    catalog: current ? state.data : null,
    loading: current ? state.loading : key !== null,
    refreshing,
    error: current ? state.error : null,
    errorStatus: current ? state.errorStatus : null,
    refresh,
  };
}
