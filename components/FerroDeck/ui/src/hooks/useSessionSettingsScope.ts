import { useCallback, useLayoutEffect, useMemo, useRef, useSyncExternalStore } from "react";
import { subscribeToTokenChanges, type HubApiClient } from "../api/client";
import type { HubAuthority } from "../types/api";

type ReadAuthEpoch = () => number | null;
const skipTokenSubscription = () => () => {};

export interface SessionSettingsSelection {
  sessionId: string | null;
  adapter: string | null;
  model: string | null;
  thinkingLevel: string | null;
  executionMode?: string | null;
}

/** Bind a settings read or write to the authenticated selection that started it. */
export function useSessionSettingsScope(
  sessionId: string | null | undefined,
  agentName: string | null | undefined,
  client?: HubApiClient,
  authority?: HubAuthority | null,
  getAuthEpoch?: ReadAuthEpoch,
  watchCredentials = true,
) {
  const readToken = () => client?.getToken?.();
  const token = useSyncExternalStore(
    watchCredentials ? subscribeToTokenChanges : skipTokenSubscription, readToken, readToken,
  );
  const tier = authority?.tier;
  const principal = authority?.tier === "owner" ? authority.login : authority?.agent;
  const authEpoch = getAuthEpoch?.();
  const target = sessionId ? `id:${sessionId}` : `persona:${agentName ?? ""}`;
  const scope = useMemo(() => ({ client, token, tier, principal, authEpoch, target }),
    [client, token, tier, principal, authEpoch, target]);
  const latest = useRef({ scope, getAuthEpoch, generation: 0 });
  const generation = latest.current.generation + Number(latest.current.scope !== scope);
  latest.current = { scope, getAuthEpoch, generation };
  const mounted = useRef(false);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  const isCurrent = useCallback(() =>
    mounted.current && latest.current.scope === scope && scope.authEpoch !== null &&
    scope.authEpoch === latest.current.getAuthEpoch?.() &&
    scope.token === scope.client?.getToken?.(), [scope]);
  return { scope, generation, isCurrent };
}
