// @vitest-environment jsdom
import { act, renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { HubApiClient } from "../api/client";
import { useRuleSets } from "../hooks/useRuleSets";
import type { RuleSetsResponse } from "../types/api";
import { goldenRuleSets } from "./fixtures/ruleSets";

/** A client whose one `getRuleSets` call the test settles by hand. */
function pendingClient() {
  let resolve!: (value: RuleSetsResponse) => void;
  let reject!: (err: Error) => void;
  const getRuleSets = vi.fn(
    () =>
      new Promise<RuleSetsResponse>((res, rej) => {
        resolve = res;
        reject = rej;
      }),
  );
  return {
    client: { getRuleSets } as unknown as HubApiClient,
    getRuleSets,
    resolve: (value: RuleSetsResponse) => act(async () => resolve(value)),
    reject: (err: Error) => act(async () => reject(err)),
  };
}

/** The golden rule sets with only `id` left, to tell two answers apart. */
function only(id: RuleSetsResponse["rule_sets"][number]["id"]): RuleSetsResponse {
  const served = goldenRuleSets();
  return { ...served, rule_sets: served.rule_sets.filter((set) => set.id === id) };
}

describe("useRuleSets ignores an answer it no longer waits for (#667)", () => {
  it("keeps the new client's rule sets when the old client answers late", async () => {
    const first = pendingClient();
    const second = pendingClient();
    const { result, rerender } = renderHook(
      ({ client }) => useRuleSets(true, client),
      { initialProps: { client: first.client } },
    );
    await act(async () => {});
    expect(first.getRuleSets).toHaveBeenCalledTimes(1);
    rerender({ client: second.client });
    await act(async () => {});
    expect(second.getRuleSets).toHaveBeenCalledTimes(1);

    await second.resolve(only("workspace"));
    expect(result.current.ruleSets).toEqual(only("workspace"));
    await first.resolve(only("read-only"));
    expect(result.current).toEqual({ ruleSets: only("workspace"), error: null });
    await first.reject(new Error("late failure"));
    expect(result.current.error).toBeNull();
  });

  it("drops a late failure of the old client too", async () => {
    const first = pendingClient();
    const second = pendingClient();
    const { result, rerender } = renderHook(
      ({ client }) => useRuleSets(true, client),
      { initialProps: { client: first.client } },
    );
    await act(async () => {});
    rerender({ client: second.client });
    await act(async () => {});
    await second.resolve(only("custom"));
    await first.reject(new Error("Hub is down"));
    expect(result.current).toEqual({ ruleSets: only("custom"), error: null });
  });

  it("does not take an answer that arrives after the modal closes", async () => {
    const pending = pendingClient();
    const { result, rerender } = renderHook(
      ({ enabled }) => useRuleSets(enabled, pending.client),
      { initialProps: { enabled: true } },
    );
    await act(async () => {});
    rerender({ enabled: false });
    await pending.resolve(only("workspace"));
    expect(result.current).toEqual({ ruleSets: null, error: null });
  });
});
