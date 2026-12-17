import { useCallback, useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { HubApiClient, HubApiError, subscribeToTokenChanges } from "../api/client";
import { canonicalVendorId } from "../api/vendors";
import type { HubAuthority } from "../types/api";

export interface VendorCatalogAuthScope {
  authEpoch?: number | null;
  tier?: HubAuthority["tier"];
  principal?: string | null;
}

type CatalogState<T> = {
  client: HubApiClient;
  token: string | null;
  key: string;
  authKey: string;
  data: T | null;
  error: string | null;
  missing: boolean;
};

function useCatalogRequest<T>(
  apiClient: HubApiClient | undefined,
  requestedKey: string | null,
  fetch: (client: HubApiClient, key: string, signal: AbortSignal) => Promise<T>,
  authScope?: VendorCatalogAuthScope,
) {
  const client = useMemo(() => apiClient ?? new HubApiClient(), [apiClient]);
  const readToken = useCallback(() => client.getToken?.() ?? null, [client]);
  const token = useSyncExternalStore(subscribeToTokenChanges, readToken, readToken);
  const key = authScope?.authEpoch === null ? null : requestedKey;
  const authKey = JSON.stringify([authScope?.authEpoch, authScope?.tier, authScope?.principal]);
  const [state, setState] = useState<CatalogState<T> | null>(null);

  useEffect(() => {
    setState(null);
    if (key === null) return;
    const abort = new AbortController();
    const subject = { client, key, token, authKey };
    Promise.resolve()
      .then(() => fetch(client, key, abort.signal))
      .then(
        (data) => {
          if (!abort.signal.aborted && readToken() === token) {
            setState({ ...subject, data, error: null, missing: false });
          }
        },
        (error: unknown) => {
          if (!abort.signal.aborted && readToken() === token) {
            setState({
              ...subject,
              data: null,
              error: error instanceof Error ? error.message : "Unable to load the vendor catalog",
              missing: error instanceof HubApiError && error.status === 404,
            });
          }
        },
      );
    return () => abort.abort();
  }, [authKey, client, fetch, key, readToken, token]);

  const current = state?.key === key && state.client === client && state.token === token &&
    state.authKey === authKey ? state : null;
  return {
    data: current?.data ?? null,
    loading: key !== null && current === null,
    error: current?.error ?? null,
    missing: current?.missing ?? false,
  };
}

const readVendors = (client: HubApiClient, _key: string, signal: AbortSignal) =>
  client.getVendors(signal);

const readVendorCatalog = (client: HubApiClient, vendor: string, signal: AbortSignal) =>
  client.getVendorCatalog(vendor, signal);

export function useVendors(isOpen: boolean, apiClient?: HubApiClient, authScope?: VendorCatalogAuthScope) {
  return useCatalogRequest(apiClient, isOpen ? "vendors" : null, readVendors, authScope);
}

export function useVendorCatalog(
  vendor: string | null,
  apiClient?: HubApiClient,
  authScope?: VendorCatalogAuthScope,
) {
  const { data, ...request } = useCatalogRequest(
    apiClient,
    vendor ? canonicalVendorId(vendor) || null : null,
    readVendorCatalog,
    authScope,
  );
  return { catalog: data, ...request };
}
