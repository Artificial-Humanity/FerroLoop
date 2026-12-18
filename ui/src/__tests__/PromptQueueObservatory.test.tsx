import { act, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import { PromptQueueObservatory } from "../components/PromptQueueObservatory";

const snapshot = (age: number | null, epoch = "hub-1") => ({
  queue_epoch: epoch,
  queue: [
    { id: "archive", session_id: "archive-thread", state: "refused", codex_thread_unavailable: "archived",
      unconfirmed_age_ms: null },
    { id: "unloaded", session_id: "unloaded-thread", state: "refused", codex_thread_unavailable: "unloaded",
      unconfirmed_age_ms: null },
    { id: "unknown", session_id: "uncertain-thread", state: "unconfirmed", codex_thread_unavailable: null,
      unconfirmed_age_ms: age },
  ],
  unconfirmed_dispatches: [{ session_id: "direct-thread", id: "direct", age_ms: age }],
  native_claim_refusals: null,
  legacy_registration_refusals: [],
});

describe("Prompt Queue Observatory", () => {
  afterEach(() => vi.useRealTimers());

  it("polls with Owner auth and requires consecutive evidence and an age of five minutes", async () => {
    vi.useFakeTimers();
    const response = (body: unknown) => new Response(JSON.stringify(body));
    const fetchImpl = vi.fn<typeof fetch>()
      .mockResolvedValueOnce(response(snapshot(239_999)))
      .mockResolvedValueOnce(response(snapshot(299_999)))
      .mockResolvedValueOnce(response(snapshot(300_000)))
      .mockResolvedValueOnce(response(snapshot(360_000)))
      .mockRejectedValueOnce(new Error("unavailable"))
      .mockResolvedValueOnce(response(snapshot(420_000)))
      .mockResolvedValueOnce(response(snapshot(480_000, "hub-2")))
      .mockResolvedValueOnce(response(snapshot(null, "hub-2")))
      .mockResolvedValueOnce(response(snapshot(540_000, "hub-2")))
      .mockResolvedValueOnce(response(snapshot(600_000, "hub-2")));
    const apiClient = new HubApiClient({ fetchImpl });
    apiClient.setToken("owner-fixture-token");
    const view = render(<PromptQueueObservatory apiClient={apiClient} />);
    const step = (ms = 60_000) => act(() => vi.advanceTimersByTimeAsync(ms));
    const alerts = () => within(screen.getByRole("status")).queryAllByRole("listitem");

    await step(0);
    expect(alerts()).toHaveLength(0);
    expect(within(screen.getByRole("region", { name: "Prompt Queue Observatory" })).queryAllByRole("button")).toEqual([]);
    expect(fetchImpl.mock.calls[0][0]).toBe("/api/v1/doctor/prompt-queue");
    expect(new Headers(fetchImpl.mock.calls[0][1]?.headers).get("Authorization")).toBe("Bearer owner-fixture-token");
    await step(59_999);
    expect(fetchImpl).toHaveBeenCalledTimes(1);
    await step(1);
    expect(alerts().map((item) => item.textContent)).toEqual([
      "Archived target · archive-thread",
    ]);
    await step();
    expect(alerts()).toHaveLength(1);
    expect(screen.queryByText(/Stuck unconfirmed delivery/)).toBeNull();
    await step();
    expect(alerts()).toHaveLength(3);
    expect(screen.getByText("Stuck unconfirmed delivery · uncertain-thread")).toBeTruthy();
    expect(screen.getByText("Stuck unconfirmed delivery · direct-thread")).toBeTruthy();
    await step();
    expect(screen.getByText("Queue evidence unknown.")).toBeTruthy();
    expect(alerts()).toHaveLength(0);
    await step();
    expect(alerts()).toHaveLength(0);
    await step();
    expect(alerts()).toHaveLength(0);
    await step();
    expect(screen.getByText(/unconfirmed age unknown for 2/)).toBeTruthy();
    expect(alerts().map((item) => item.textContent)).toEqual(["Archived target · archive-thread"]);
    await step();
    expect(alerts().map((item) => item.textContent)).toEqual(["Archived target · archive-thread"]);
    await step();
    expect(alerts()).toHaveLength(3);
    view.unmount();
    await step();
    expect(fetchImpl).toHaveBeenCalledTimes(10);
    expect(fetchImpl.mock.calls.every(([path, options]) =>
      path === "/api/v1/doctor/prompt-queue" && (options?.method ?? "GET") === "GET"
    )).toBe(true);
    apiClient.setToken(null);
  });
});

it("shows recorded refusals independently of queue findings", async () => {
  vi.useFakeTimers();
  const evidence = {
    ...snapshot(null),
    legacy_registration_refusals: [{ challenger: "older", adapter: "codex",
      reason: "hosted_identity_mismatch", last_seen_at: "2026-12-18T17:00:00.000Z" }],
    native_claim_refusals: [{
      challenger: "bravo", owner: "alpha", adapter: "codex",
      identity_digest: "fixture-hash", last_seen_at: "2026-12-18T18:00:00.000Z",
    }],
  };
  const fetchImpl = vi.fn<typeof fetch>()
    .mockResolvedValueOnce(Response.json(evidence))
    .mockResolvedValueOnce(Response.json({ ...evidence, queue: [], unconfirmed_dispatches: [] }))
    .mockResolvedValueOnce(Response.json(snapshot(null)));
  const apiClient = new HubApiClient({ fetchImpl });
  const view = render(<PromptQueueObservatory apiClient={apiClient} />);
  const step = (ms = 60_000) => act(() => vi.advanceTimersByTimeAsync(ms));

  try {
    await step(0);
    expect(screen.getByText("1 historical native claim refusal")).toBeVisible();
    expect(screen.getByText("1 earlier route registration refusal")).toBeVisible();
    await step();
    expect(screen.getByText("1 historical native claim refusal")).toBeVisible();
    expect(screen.getByText("1 earlier route registration refusal")).toBeVisible();
    expect(within(screen.getByRole("status")).queryAllByRole("listitem")).toEqual([]);
    await step();
    expect(screen.queryByText(/claim refusal|registration refusal/)).toBeNull();
  } finally {
    view.unmount();
    vi.useRealTimers();
  }
});
