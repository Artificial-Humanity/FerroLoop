// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "../App";
import { HubApiClient } from "../api/client";
import type { HubWsClient } from "../api/ws";
import { operatorCatalog } from "./fixtures/operatorCatalogs";

const sibling = {
  id: "sibling-thread", persona: "ferris", source: "route",
  adapter: "claude", model: "claude-opus-5-5", status: "running",
};

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

function dashboard({ unknown = false, model = "gpt-6-astra", launched = false, write, action }: {
  unknown?: boolean;
  model?: string;
  launched?: boolean;
  write?: Promise<Response>;
  action?: Promise<Response>;
} = {}) {
  const actions = vi.fn((path: string, body: string) => action ?? Response.json({}));
  const modelWrites = vi.fn((path: string, body: string) => write ?? Promise.resolve(Response.json({
    session_id: "launched-thread", vendor: "codex", model: JSON.parse(body).model,
    persisted: true, restart_applies: true, live: { status: "applied" },
  })));
  const fetchImpl = vi.fn(async (input: RequestInfo | URL, options?: RequestInit) => {
    const path = new URL(String(input)).pathname;
    if (path === "/api/v1/auth/session") {
      return Response.json({ authenticated: true, authority: { tier: "owner", login: "settings-fixture" } });
    }
    if (path === "/api/v1/agents") {
      return Response.json({
        agents: [{ name_key: "ferris", display_name: "Ferris", project: "FerroLoop", role: "lead" }],
        routes: [sibling],
      });
    }
    if (path === "/api/v1/projects") {
      return Response.json({ projects: [{ name: "FerroLoop", slug: "ferroloop", path: "FerroLoop" }] });
    }
    if (path === "/api/v1/sessions") {
      return Response.json({ sessions: launched ? [sibling] : [{
        id: "exact-thread", persona: "ferris", source: "route", status: "running",
        adapter: unknown ? "unknown" : "codex", model, thinking_level: unknown ? undefined : "high",
      }, sibling] });
    }
    if (path === "/api/v1/sessions/spin-up") {
      return Response.json({
        session_id: "launched-thread", persona: "ferris", project: "ferroloop",
        vendor: "codex", model: "gpt-6-astra", status: "running", hosted: true, hydration_dispatched: true,
      });
    }
    if (path.endsWith("/model")) {
      return modelWrites(path, String(options?.body));
    }
    if (path.endsWith("/interrupt") || path.endsWith("/decommission")) {
      return actions(path, String(options?.body));
    }
    if (path.endsWith("/transcript")) {
      return Response.json({ session_id: path.split("/").at(-2), is_busy: true, turns: [] });
    }
    return Response.json({});
  });
  const apiClient = new HubApiClient({ fetchImpl, baseUrl: "https://settings-app-fixture.invalid" });
  const catalog = vi.spyOn(apiClient, "getVendorCatalog").mockImplementation(async (vendor) => operatorCatalog(vendor));
  vi.spyOn(apiClient, "getVendors").mockResolvedValue([{ id: "codex", label: "Codex", capabilities: ["launch"] }]);
  return { apiClient, catalog, modelWrites, actions };
}

function socket() {
  return {
    setToken: vi.fn(), connect: vi.fn(), disconnect: vi.fn(),
    onStatusChange: () => () => {}, subscribe: () => () => {},
  } as unknown as HubWsClient;
}

async function openSettings(discoveredId?: string) {
  if (discoveredId) {
    await waitFor(() => expect(screen.getByTestId("session-selector")).toHaveValue(discoveredId));
  }
  fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
  return screen.findByTestId<HTMLSelectElement>("session-model-select");
}

beforeEach(() => window.localStorage.clear());
afterEach(cleanup);

describe.each([
  ["interrupt", "interrupt-session-btn", "interrupt-confirm-btn", {}],
  ["decommission", "open-decommission-modal-btn", "decommission-teardown-btn", { mode: "teardown" }],
] as const)("App %s confirmation", (endpoint, open, confirm, body) => {
  async function arm(action?: Promise<Response>) {
    const hub = dashboard({ action });
    render(<App apiClient={hub.apiClient} wsClient={socket()} initialSelectedAgentName="ferris" />);
    fireEvent.change(await screen.findByTestId("session-selector"), { target: { value: sibling.id } });
    if (endpoint === "decommission") fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    fireEvent.click(screen.getByTestId(open));
    expect(screen.getByTestId(confirm)).toBeEnabled();
    return hub;
  }

  async function replaceSession(apiClient: HubApiClient) {
    vi.spyOn(apiClient, "getSessions").mockResolvedValue({ sessions: [{ ...sibling, id: "replacement-thread" }] });
    fireEvent.focus(window);
    await waitFor(() => expect(screen.queryByTestId("session-selector")).toBeNull());
  }

  it("refuses confirmation when another session replaces the selection for the same persona", async () => {
    const { apiClient, actions } = await arm();
    await replaceSession(apiClient);
    await act(async () => { fireEvent.click(screen.getByTestId(confirm)); });
    expect(actions).not.toHaveBeenCalled();
    expect(screen.getByText(/selected session is no longer available/i)).toBeInTheDocument();
  });

  if (endpoint === "decommission") {
    it("keeps the replacement visible when teardown finishes after discovery changes", async () => {
      const pending = deferred<Response>();
      const { apiClient } = await arm(pending.promise);
      fireEvent.click(screen.getByTestId(confirm));
      await replaceSession(apiClient);
      const transcripts = vi.spyOn(apiClient, "getSessionTranscript");
      await act(async () => pending.resolve(Response.json({ session_id: sibling.id, unregistered: false, ...body })));
      expect(transcripts).toHaveBeenCalledWith("replacement-thread");
      expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
    });
  }

  it("dispatches the exact selection and ignores a late reply after a switch", async () => {
    const pending = deferred<Response>();
    const { actions } = await arm(pending.promise);
    fireEvent.click(screen.getByTestId(confirm));
    expect(actions).toHaveBeenCalledExactlyOnceWith(`/api/v1/sessions/${sibling.id}/${endpoint}`, JSON.stringify(body));
    fireEvent.change(screen.getByTestId("session-selector"), { target: { value: "exact-thread" } });
    await waitFor(() => expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy"));
    expect(screen.getByTestId("interrupt-session-btn")).toBeEnabled();
    if (endpoint === "decommission") {
      fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
      fireEvent.click(screen.getByTestId(open));
    }
    await act(async () => pending.resolve(Response.json({ session_id: sibling.id, ...body })));
    if (endpoint === "decommission") expect(screen.getByTestId(confirm)).toBeEnabled();
    expect(screen.getByTestId("session-selector")).toHaveValue("exact-thread");
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
    expect(screen.queryByTestId("compact-feedback")).toBeNull();
  });
});

describe("App session settings selection", () => {
  it("keeps the catalog unavailable for an exact session with an unknown adapter and a known same-persona route", async () => {
    const { apiClient, catalog } = dashboard({ unknown: true, model: "gpt-6-astra" });
    render(<App apiClient={apiClient} wsClient={socket()} initialSelectedAgentName="ferris" />);
    const select = await openSettings("exact-thread");
    await waitFor(() => expect(select).toHaveValue("gpt-6-astra"));
    expect(select).toBeDisabled();
    expect(within(select).queryByRole("option", { name: sibling.model })).toBeNull();
    expect(catalog).not.toHaveBeenCalled();
  });

  it("writes to the launched exact ID when discovery still shows its same-persona sibling", async () => {
    const { apiClient, modelWrites } = dashboard({ launched: true });
    render(<App apiClient={apiClient} wsClient={socket()} initialSelectedAgentName="ferris" />);
    fireEvent.click(await screen.findByTestId("spin-up-agent-btn"));
    fireEvent.change(await screen.findByTestId("spin-up-persona-input"), { target: { value: "ferris" } });
    fireEvent.change(screen.getByTestId("spin-up-project-select"), { target: { value: "ferroloop" } });
    const submit = screen.getByTestId("spin-up-submit-btn");
    await waitFor(() => expect(submit).toBeEnabled());
    fireEvent.click(submit);
    await waitFor(() => expect(screen.queryByTestId("spin-up-agent-modal")).toBeNull());
    const select = await openSettings();
    await waitFor(() => expect(select).toHaveValue("gpt-6-astra"));
    await waitFor(() => expect(select).toBeEnabled());
    fireEvent.change(select, { target: { value: "gpt-6-sol" } });
    await waitFor(() => expect(modelWrites).toHaveBeenCalledExactlyOnceWith(
      "/api/v1/sessions/launched-thread/model", expect.stringContaining('"model":"gpt-6-sol"'),
    ));
  });

  it("discards an in-flight App model write when the API client changes for the same session", async () => {
    const pending = deferred<Response>();
    const old = dashboard({ write: pending.promise });
    const replacement = dashboard({ model: "gpt-6-astra" });
    const wsClient = socket();
    const { rerender } = render(<App apiClient={old.apiClient} wsClient={wsClient} initialSelectedAgentName="ferris" />);
    const select = await openSettings("exact-thread");
    await waitFor(() => expect(select).toBeEnabled());
    fireEvent.change(select, { target: { value: "gpt-6-sol" } });
    await waitFor(() => expect(old.modelWrites).toHaveBeenCalledOnce());

    rerender(<App apiClient={replacement.apiClient} wsClient={wsClient} initialSelectedAgentName="ferris" />);
    await screen.findByTestId("agent-settings-btn-ferris");
    if (!screen.queryByTestId("session-model-select")) await openSettings("exact-thread");
    const currentModel = () => screen.getByTestId<HTMLSelectElement>("session-model-select");
    await waitFor(() => expect(currentModel()).toHaveValue("gpt-6-astra"));
    await act(async () => pending.resolve(Response.json({
      session_id: "exact-thread", vendor: "codex", model: "gpt-6-sol",
      persisted: true, restart_applies: true, live: { status: "applied" },
    })));
    expect(currentModel()).toHaveValue("gpt-6-astra");
    expect(currentModel()).toBeEnabled();
    expect(screen.queryByText(/Model: gpt-6-sol/i)).toBeNull();
    expect(replacement.modelWrites).not.toHaveBeenCalled();
  });
});
