import { act, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import { PromptQueueObservatory } from "../components/PromptQueueObservatory";

const snapshot = (age: number | null, epoch = "hub-1") => ({
  queue_epoch: epoch,
  refusal_history: "complete",
  queue: [
    { id: "archive", session_id: "reused-seat", intended_codex_thread_id: "10000000-0000-4000-8000-000000000001",
      state: "refused", codex_thread_unavailable: "archived",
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

  it("requires two reads of the same pinned thread even when a queue label is reused", async () => {
    vi.useFakeTimers();
    const sample = (thread?: string) => {
      const data = snapshot(0);
      return Response.json({ ...data, queue: [{ ...data.queue[0], intended_codex_thread_id: thread }] });
    };
    const old = "10000000-0000-4000-8000-000000000001";
    const next = "10000000-0000-4000-8000-000000000002";
    const fetchImpl = vi.fn<typeof fetch>()
      .mockResolvedValueOnce(sample(old)).mockResolvedValueOnce(sample(old))
      .mockResolvedValueOnce(sample(next)).mockResolvedValueOnce(sample(next))
      .mockResolvedValueOnce(sample()).mockResolvedValueOnce(sample());
    const view = render(<PromptQueueObservatory apiClient={new HubApiClient({ fetchImpl })} />);
    const step = (ms = 60_000) => act(() => vi.advanceTimersByTimeAsync(ms));
    const status = screen.getByRole("status");
    await step(0);
    await step();
    expect(status).toHaveTextContent("Queue archive refusal from earlier dispatch · Codex thread " + old);
    expect(status).not.toHaveTextContent("reused-seat");
    expect(screen.getByText("1 recorded archive refusal")).toBeVisible();
    await step();
    expect(status).toBeEmptyDOMElement();
    await step();
    expect(status).toHaveTextContent(next);
    await step();
    expect(status).toBeEmptyDOMElement();
    await step();
    expect(status).toHaveTextContent("Queue archive refusal from earlier dispatch · queue record archive");
    view.unmount();
  });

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
      "Queue archive refusal from earlier dispatch · Codex thread 10000000-0000-4000-8000-000000000001",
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
    expect(alerts().map((item) => item.textContent)).toEqual(["Queue archive refusal from earlier dispatch · Codex thread 10000000-0000-4000-8000-000000000001"]);
    await step();
    expect(alerts().map((item) => item.textContent)).toEqual(["Queue archive refusal from earlier dispatch · Codex thread 10000000-0000-4000-8000-000000000001"]);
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
    refusal_history: "partial",
    legacy_registration_refusals: [{ challenger: "older", adapter: "codex",
      reason: "hosted_identity_mismatch", last_seen_at: "2026-12-18T17:00:00.000Z" }],
    native_claim_refusals: [{
      challenger: "bravo", owner: "alpha", adapter: "codex",
      identity_digest: "fixture-hash", last_seen_at: "2026-12-18T18:00:00.000Z",
    }],
  };
  const fetchImpl = vi.fn<typeof fetch>()
    .mockResolvedValueOnce(Response.json(evidence))
    .mockResolvedValueOnce(Response.json({ ...evidence, refusal_history: "complete", queue: [], unconfirmed_dispatches: [] }))
    .mockResolvedValueOnce(Response.json({ ...snapshot(null), refusal_history: "unavailable" }));
  const apiClient = new HubApiClient({ fetchImpl });
  const view = render(<PromptQueueObservatory apiClient={apiClient} />);
  const step = (ms = 60_000) => act(() => vi.advanceTimersByTimeAsync(ms));

  try {
    await step(0);
    expect(screen.getByText("Route refusal history partial")).toBeVisible();
    expect(screen.getByText("1 historical native claim refusal")).toBeVisible();
    expect(screen.getByText("1 earlier route registration refusal")).toBeVisible();
    await step();
    expect(screen.getByText("Route refusal history complete")).toBeVisible();
    expect(screen.getByText("1 historical native claim refusal")).toBeVisible();
    expect(screen.getByText("1 earlier route registration refusal")).toBeVisible();
    expect(within(screen.getByRole("status")).queryAllByRole("listitem")).toEqual([]);
    await step();
    expect(screen.getByText("Route refusal history unavailable")).toBeVisible();
    expect(screen.getByText(/2 refused · 2 unconfirmed/)).toBeVisible();
    expect(screen.queryByText(/claim refusal|registration refusal/)).toBeNull();
  } finally {
    view.unmount();
    vi.useRealTimers();
  }
});
