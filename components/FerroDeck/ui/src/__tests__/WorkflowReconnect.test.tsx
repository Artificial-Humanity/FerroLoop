import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { App } from "../App";
import { HubApiClient, HubApiError } from "../api/client";
import type { HubWsClient } from "../api/ws";
import type { AuthSessionResponse, HubWsFrame, WorkflowRun } from "../types/api";

function makeFixture(login = "operator") {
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
        ? { authenticated: true, authority: { tier: "owner", login } }
        : {})),
  });
  const runs = vi.spyOn(api, "getWorkflowRuns").mockImplementation(async () => ({ runs: [{ ...run }] }));
  const workflows = vi.spyOn(api, "getWorkflows").mockResolvedValue({ workflows: [] });
  const handlers = new Map<string, (frame: HubWsFrame) => void>();
  let onStatus: ((connected: boolean) => void) | undefined;
  const sendFrame = vi.fn<HubWsClient["sendFrame"]>(() => true);
  const ws = {
    sendFrame,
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
    run, api, ws, runs, workflows, sendFrame,
    connection: (connected: boolean) => act(() => onStatus?.(connected)),
    frame: (channel: string, event: string, data: unknown = {}) =>
      act(() => handlers.get(channel)?.({ channel, event, data })),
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

it("clears the previous workflow snapshot during another owner's failed initial read", async () => {
  const first = makeFixture();
  const { rerender } = render(<App apiClient={first.api} wsClient={first.ws} />);
  await openWorkflowList();

  const second = makeFixture("another-operator");
  second.run.id = "replacement-run";
  let failRead = () => {};
  second.runs.mockImplementationOnce(() => new Promise((_, reject) => {
    failRead = () => reject(new Error("Workflow runs unavailable"));
  }));
  rerender(<App apiClient={second.api} wsClient={second.ws} />);
  expect(screen.queryByTestId("workflow-run-test-run")).not.toBeInTheDocument();

  await waitFor(() => expect(second.runs).toHaveBeenCalledTimes(1));
  await act(async () => failRead());
  expect(screen.queryByTestId("workflow-run-test-run")).not.toBeInTheDocument();

  second.frame("system", "resync_required");
  expect(await screen.findByTestId("workflow-run-replacement-run")).toBeInTheDocument();
});

it.each(["unauthenticated response", "HTTP 401"])(
  "ignores a startup %s that arrives after a newer cookie-only pairing",
  async (startupResult) => {
    const hub = makeFixture();
    let finishStartup = () => {};
    const auth = vi.spyOn(hub.api, "getAuthSession").mockImplementationOnce(
      () => new Promise((resolve, reject) => {
        finishStartup = startupResult === "HTTP 401"
          ? () => reject(new HubApiError(401, "Authentication required"))
          : () => resolve({ authenticated: false });
      }),
    );
    const owner: AuthSessionResponse = {
      authenticated: true,
      authority: { tier: "owner", login: "paired-operator" },
    };
    const pair = vi.spyOn(hub.api, "pair").mockResolvedValue(owner);
    const token = hub.api.getToken();
    render(<App apiClient={hub.api} wsClient={hub.ws} />);
    await waitFor(() => expect(auth).toHaveBeenCalledTimes(1));

    const authority = screen.getByTestId("authority-status-btn");
    fireEvent.click(authority);
    fireEvent.change(screen.getByRole("textbox", { name: "1-Hour Pairing Code" }), {
      target: { value: "FL-123456" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Pair with Code" }));
    expect(pair).toHaveBeenCalledWith({ code: "FL-123456" });
    expect((await openWorkflowList()).getByText("running")).toBeInTheDocument();
    expect(hub.api.getToken()).toBe(token);
    fireEvent.click(screen.getByTestId("left-panel-tab-terminal"));
    fireEvent.change(screen.getByRole("textbox", { name: "Shell Command" }), {
      target: { value: "printf current" },
    });

    await act(async () => finishStartup());

    expect(screen.queryByRole("dialog", { name: "Pair with FerroLoop Hub" })).not.toBeInTheDocument();
    expect(screen.getByRole("textbox", { name: "Shell Command" })).toHaveValue("printf current");
    expect((await openWorkflowList()).getByText("running")).toBeInTheDocument();
    expect(hub.runs).toHaveBeenCalledTimes(1);
  },
);

it("skips the startup load when its auth check finishes while pairing is pending", async () => {
  const hub = makeFixture();
  let finishStartup: (result: AuthSessionResponse) => void = () => {};
  let finishPair: (result: AuthSessionResponse) => void = () => {};
  const auth = vi.spyOn(hub.api, "getAuthSession").mockImplementationOnce(
    () => new Promise((resolve) => { finishStartup = resolve; }),
  );
  const pair = vi.spyOn(hub.api, "pair").mockImplementationOnce(
    () => new Promise((resolve) => { finishPair = resolve; }),
  );
  render(<App apiClient={hub.api} wsClient={hub.ws} />);
  await waitFor(() => expect(auth).toHaveBeenCalledTimes(1));

  fireEvent.click(screen.getByTestId("authority-status-btn"));
  fireEvent.change(screen.getByRole("textbox", { name: "1-Hour Pairing Code" }), {
    target: { value: "FL-123456" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Pair with Code" }));
  expect(pair).toHaveBeenCalledTimes(1);
  await act(async () => finishStartup({
    authenticated: true,
    authority: { tier: "owner", login: "startup-operator" },
  }));
  expect(hub.runs).not.toHaveBeenCalled();

  await act(async () => finishPair({
    authenticated: true,
    authority: { tier: "owner", login: "paired-operator" },
  }));
  expect((await openWorkflowList()).getByText("running")).toBeInTheDocument();
  expect(hub.runs).toHaveBeenCalledTimes(1);
});

it.each(["invalid pairing code", "password MFA challenge"])(
  "recovers the existing cookie session after an explicit %s interrupts startup",
  async (mode) => {
    const hub = makeFixture();
    let finishStartup: (result: AuthSessionResponse) => void = () => {};
    const auth = vi.spyOn(hub.api, "getAuthSession").mockImplementationOnce(
      () => new Promise((resolve) => { finishStartup = resolve; }),
    );
    vi.spyOn(hub.api, "pair").mockRejectedValue(new HubApiError(401, "Pairing code rejected"));
    vi.spyOn(hub.api, "loginWithPassword").mockResolvedValue({ ok: false, requires_totp: true });
    render(<App apiClient={hub.api} wsClient={hub.ws} />);
    await waitFor(() => expect(auth).toHaveBeenCalledTimes(1));

    const authority = screen.getByTestId("authority-status-btn");
    fireEvent.click(authority);
    if (mode === "invalid pairing code") {
      fireEvent.change(screen.getByRole("textbox", { name: "1-Hour Pairing Code" }), {
        target: { value: "FL-123456" },
      });
      fireEvent.click(screen.getByRole("button", { name: "Pair with Code" }));
      expect(await screen.findByRole("alert")).toHaveTextContent("Pairing code rejected");
    } else {
      fireEvent.click(screen.getByRole("tab", { name: "Password & MFA" }));
      fireEvent.change(screen.getByLabelText("Operator Username"), { target: { value: "operator" } });
      fireEvent.change(screen.getByLabelText("Password"), { target: { value: "fixture-password" } });
      fireEvent.click(screen.getByRole("button", { name: "Sign In with Password" }));
      expect(await screen.findByRole("alert")).toHaveTextContent("Multi-factor authentication required");
    }

    fireEvent.click(screen.getByRole("button", { name: "Close Pairing Modal" }));
    expect((await openWorkflowList()).getByText("running")).toBeInTheDocument();
    expect(auth).toHaveBeenCalledTimes(2);
    expect(authority).toHaveTextContent("Owner: operator");

    await act(async () => finishStartup({ authenticated: false }));
    expect(authority).toHaveTextContent("Owner: operator");
    expect(hub.runs).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("dialog", { name: "Pair with FerroLoop Hub" })).not.toBeInTheDocument();
  },
);

it("discards a startup load already in flight when a newer owner pairs", async () => {
  const hub = makeFixture();
  let finishStartup: (result: { runs: WorkflowRun[] }) => void = () => {};
  hub.runs.mockImplementationOnce(() => new Promise((resolve) => { finishStartup = resolve; }));
  vi.spyOn(hub.api, "pair").mockResolvedValue({
    authenticated: true,
    authority: { tier: "owner", login: "paired-operator" },
  });
  const transcript = vi.spyOn(hub.api, "getSessionTranscript");
  render(<App apiClient={hub.api} wsClient={hub.ws} />);
  await waitFor(() => expect(hub.runs).toHaveBeenCalledTimes(1));

  fireEvent.click(screen.getByTestId("authority-status-btn"));
  fireEvent.change(screen.getByRole("textbox", { name: "1-Hour Pairing Code" }), {
    target: { value: "FL-123456" },
  });
  // Settle the new owner's load and its transcript effects before counting
  // requests triggered by resolving the superseded startup load.
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Pair with Code" })));
  const list = await openWorkflowList();
  expect(list.getByText("running")).toBeInTheDocument();
  const transcriptCalls = transcript.mock.calls.length;

  await act(async () => finishStartup({ runs: [{ ...hub.run, status: "failed" }] }));

  expect(list.getByText("running")).toBeInTheDocument();
  expect(transcript).toHaveBeenCalledTimes(transcriptCalls);
});

it("retains an unconfirmed Quick Command through pane remounts for one owner", async () => {
  const hub = makeFixture();
  const { rerender } = render(<App apiClient={hub.api} wsClient={hub.ws} />);
  fireEvent.click(screen.getByTestId("left-panel-tab-terminal"));
  const input = await screen.findByRole("textbox", { name: "Shell Command" });
  fireEvent.change(input, { target: { value: "printf retained" } });
  fireEvent.click(screen.getByRole("button", { name: "Send Command" }));

  const inputFrames = () => hub.sendFrame.mock.calls.filter(
    ([channel, event]) => channel === "terminal" && event === "input",
  );
  expect(inputFrames()).toHaveLength(1);
  expect(screen.getByText("Waiting for terminal input receipt.")).toBeInTheDocument();

  fireEvent.click(screen.getByTestId("left-panel-tab-roster"));
  expect(screen.queryByRole("textbox", { name: "Shell Command" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByTestId("left-panel-tab-terminal"));
  expect(screen.getByRole("textbox", { name: "Shell Command" })).toHaveValue("printf retained");
  expect(screen.getByText("Command outcome unknown. Check terminal output before retrying.")).toBeInTheDocument();
  hub.frame("terminal", "input_accepted", inputFrames()[0][2]);
  expect(screen.getByRole("textbox", { name: "Shell Command" })).toHaveValue("printf retained");
  expect(inputFrames()).toHaveLength(1);

  fireEvent.click(screen.getByRole("button", { name: "Send Command" }));
  expect(inputFrames()).toHaveLength(2);
  hub.frame("terminal", "input_accepted", inputFrames()[1][2]);
  fireEvent.click(screen.getByTestId("left-panel-tab-roster"));
  fireEvent.click(screen.getByTestId("left-panel-tab-terminal"));
  const reopened = screen.getByRole("textbox", { name: "Shell Command" });
  expect(reopened).toHaveValue("");
  expect(screen.getByText("Command queued for terminal input.")).toBeInTheDocument();

  fireEvent.change(reopened, { target: { value: "previous owner's draft" } });
  const nextOwner = makeFixture("another-operator");
  rerender(<App apiClient={nextOwner.api} wsClient={nextOwner.ws} />);
  expect(await screen.findByRole("textbox", { name: "Shell Command" })).toHaveValue("");
  expect(screen.queryByText("Command queued for terminal input.")).not.toBeInTheDocument();
});
