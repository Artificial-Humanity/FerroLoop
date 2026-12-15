import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { App } from "../App";
import { HubApiClient } from "../api/client";
import type { HubWsClient } from "../api/ws";
import type { HubWsFrame, WorkflowRun } from "../types/api";

function makeFixture() {
  const run: WorkflowRun = {
    id: "test-run",
    workflow_id: "test-flow",
    project: "test",
    title: "Offline workflow",
    status: "running",
    active_steps: [],
    steps: {},
    total_steps_executed: 0,
    total_tokens: 0,
    total_cost_usd_micros: 0,
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:00Z",
    by: "operator",
  };
  const api = new HubApiClient({
    fetchImpl: vi.fn(async (input: RequestInfo | URL) =>
      Response.json(String(input).endsWith("/auth/session")
        ? { authenticated: true, authority: { tier: "owner", login: "operator" } }
        : {})),
  });
  const runs = vi.spyOn(api, "getWorkflowRuns").mockImplementation(async () => ({ runs: [{ ...run }] }));
  const workflows = vi.spyOn(api, "getWorkflows").mockResolvedValue({ workflows: [] });
  const handlers = new Map<string, (frame: HubWsFrame) => void>();
  let onStatus: ((connected: boolean) => void) | undefined;
  const ws = {
    setToken: vi.fn(),
    connect: vi.fn(),
    disconnect: vi.fn(),
    onStatusChange: (cb: (connected: boolean) => void) => {
      onStatus = cb;
      return () => { onStatus = undefined; };
    },
    subscribe: (channel: string, cb: (frame: HubWsFrame) => void) => {
      handlers.set(channel, cb);
      return () => { handlers.delete(channel); };
    },
  } as unknown as HubWsClient;
  return {
    run, api, ws, runs, workflows,
    connection: (connected: boolean) => act(() => onStatus?.(connected)),
    frame: (channel: string, event: string) =>
      act(() => handlers.get(channel)?.({ channel, event, data: {} })),
  };
}

async function openWorkflowList() {
  fireEvent.click(screen.getByTestId("left-panel-tab-hub"));
  fireEvent.click(screen.getByTestId("subtab-workflows"));
  return within(await screen.findByTestId("workflow-run-test-run"));
}

it("refreshes workflow definitions and runs after reconnect and a lag notification", async () => {
  const hub = makeFixture();
  render(<App apiClient={hub.api} wsClient={hub.ws} />);
  const list = await openWorkflowList();
  expect(list.getByText("running")).toBeInTheDocument();
  hub.connection(true);
  hub.connection(false);
  hub.run.status = "completed";
  hub.connection(true);
  expect(list.getByText("running")).toBeInTheDocument();
  hub.frame("system", "connected");

  expect(await list.findByText("completed")).toBeInTheDocument();
  expect(hub.workflows).toHaveBeenCalledTimes(2);

  hub.run.status = "failed";
  hub.frame("system", "resync_required");
  expect(await list.findByText("failed")).toBeInTheDocument();
  expect(hub.workflows).toHaveBeenCalledTimes(3);
});

it("ignores a delayed workflow read after a newer resync or an API client replacement", async () => {
  const first = makeFixture();
  const { rerender } = render(<App apiClient={first.api} wsClient={first.ws} />);
  const list = await openWorkflowList();
  expect(list.getByText("running")).toBeInTheDocument();

  let returnOlder: (response: { runs: WorkflowRun[] }) => void = () => {};
  first.runs.mockImplementationOnce(() => new Promise((resolve) => { returnOlder = resolve; }));
  first.frame("workflow", "run.updated");
  first.run.status = "completed";
  first.frame("system", "resync_required");
  expect(await list.findByText("completed")).toBeInTheDocument();
  await act(async () => returnOlder({ runs: [{ ...first.run, status: "stale" }] }));
  expect(list.queryByText("stale")).not.toBeInTheDocument();

  first.runs.mockImplementationOnce(() => new Promise((resolve) => { returnOlder = resolve; }));
  first.frame("workflow", "run.updated");
  const second = makeFixture();
  second.run.status = "failed";
  rerender(<App apiClient={second.api} wsClient={second.ws} />);
  await waitFor(() => expect(screen.getByTestId("workflow-run-test-run")).toHaveTextContent("failed"));
  await act(async () => returnOlder({ runs: [{ ...first.run, status: "stale" }] }));
  expect(screen.getByTestId("workflow-run-test-run")).toHaveTextContent("failed");
  expect(screen.queryByText("stale")).not.toBeInTheDocument();
});
