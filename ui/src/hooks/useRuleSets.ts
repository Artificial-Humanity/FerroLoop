import { useEffect, useMemo, useState } from "react";
import { HubApiClient } from "../api/client";
import type { RuleSetsResponse } from "../types/api";

export interface RuleSetsState {
  /** The Hub's rule sets, or `null` while loading or after an error. */
  ruleSets: RuleSetsResponse | null;
  /** Why the rule sets could not be read, or `null`. */
  error: string | null;
}

/**
 * The rule presets from `GET /api/v1/permissions/rule-sets` (#667), read each time `enabled`
 * turns on. Callers must not build a permission policy while `ruleSets` is `null`.
 */
export function useRuleSets(enabled: boolean, apiClient?: HubApiClient): RuleSetsState {
  const client = useMemo(() => apiClient ?? new HubApiClient(), [apiClient]);
  const [state, setState] = useState<RuleSetsState>({ ruleSets: null, error: null });

  useEffect(() => {
    if (!enabled) return;
    let current = true;
    setState({ ruleSets: null, error: null });
    // A client that throws at once (a test double without the method) is a failed read too.
    Promise.resolve()
      .then(() => client.getRuleSets())
      .then(
        (ruleSets) => {
          if (!current) return;
          setState(
            ruleSets.rule_sets.length > 0
              ? { ruleSets, error: null }
              : { ruleSets: null, error: "the Hub offers no rule sets" },
          );
        },
        (err: unknown) => {
          if (current) {
            setState({ ruleSets: null, error: err instanceof Error ? err.message : String(err) });
          }
        },
      );
    return () => {
      current = false;
    };
  }, [enabled, client]);

  return state;
}
