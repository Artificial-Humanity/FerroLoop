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

function dashboard({ unknown = false, model = "gpt-6-astra", launched = false, write, action, registrationId }: {
  unknown?: boolean;
  model?: string;
  launched?: boolean;
  write?: Promise<Response>;
  action?: Promise<Response>;
  registrationId?: string;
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
        session_id: registrationId ?? "launched-thread", persona: "ferris", project: "ferroloop",
        vendor: "codex", model: "gpt-6-astra", status: "running", hosted: !registrationId, hydration_dispatched: !registrationId,
      });
    }
    if (path.endsWith("/model")) {
      return modelWrites(path, String(options?.body));
    }
    if (path.endsWith("/interrupt") || path.endsWith("/decommission")) {
      return actions(path, String(options?.body));
    }
    if (path.endsWith("/transcript")) {
      return Response.json({ session_id: decodeURIComponent(path.split("/").at(-2)!), is_busy: true, turns: [] });
    }
    return Response.json({});
  });
  const apiClient = new HubApiClient({ fetchImpl, baseUrl: "https://settings-app-fixture.invalid" });
  const catalog = vi.spyOn(apiClient, "getVendorCatalog").mockImplementation(async (vendor) => operatorCatalog(vendor));
  vi.spyOn(apiClient, "getVendors").mockResolvedValue([
    { id: "codex", label: "Codex", capabilities: [registrationId ? "register" : "launch"] },
  ]);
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

async function spinUpFerris() {
  fireEvent.click(await screen.findByTestId("spin-up-agent-btn"));
  fireEvent.change(await screen.findByTestId("spin-up-persona-input"), { target: { value: "ferris" } });
  fireEvent.change(screen.getByTestId("spin-up-project-select"), { target: { value: "ferroloop" } });
  const submit = screen.getByTestId("spin-up-submit-btn");
  await waitFor(() => expect(submit).toBeEnabled());
  fireEvent.click(submit);
  await waitFor(() => expect(screen.queryByTestId("spin-up-agent-modal")).toBeNull());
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

  if (endpoint === "interrupt") {
    it("confirms a positive Stop receipt for the selected native ID", async () => {
      const { apiClient } = await arm(Promise.resolve(Response.json({
        session_id: sibling.id, vendor: sibling.adapter, interrupted: true, method: "noop-test",
      })));
      await waitFor(() => expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy"));
      vi.spyOn(apiClient, "getSessionTranscript").mockResolvedValue({ session_id: sibling.id, turns: [], is_busy: false });
      await act(async () => { fireEvent.click(screen.getByTestId(confirm)); });
      expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
      expect(screen.getByTestId("compact-feedback")).toHaveTextContent("Stopped session");
    });

    it.each([
      { session_id: "exact-thread", interrupted: true },
      { session_id: sibling.id, vendor: "muse", interrupted: true },
      { session_id: sibling.id.toUpperCase(), interrupted: true },
      { session_id: sibling.id, interrupted: false },
      { session_id: sibling.id },
      { interrupted: true },
    ])("keeps the selection busy without a matching positive receipt %j", async (receipt) => {
      const { apiClient } = await arm(Promise.resolve(Response.json({ vendor: "claude", method: "sigint", ...receipt })));
      await waitFor(() => expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy"));
      const refresh = vi.spyOn(apiClient, "getSessionTranscript").mockRejectedValue(new Error("offline"));
      await act(async () => { fireEvent.click(screen.getByTestId(confirm)); });
      expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
      expect(screen.queryByText("Stopped session")).toBeNull();
      expect(screen.getByRole("alert")).toHaveTextContent(/confirm/i);
      expect(refresh).not.toHaveBeenCalled();
    });
  } else {
    const registrationId = "codex:ferris";
    async function pendingTeardown(target: string) {
      const pending = deferred<Response>();
      const { apiClient, actions } = dashboard({ registrationId, action: pending.promise });
      render(<App apiClient={apiClient} wsClient={socket()} initialSelectedAgentName="ferris" />);
      await screen.findByTestId("session-selector");
      vi.spyOn(apiClient, "getAgents").mockResolvedValue({ agents: [], areas: [], routes: [] });
      await spinUpFerris();
      if (target !== registrationId) {
        fireEvent.change(screen.getByTestId("session-selector"), { target: { value: target } });
      }
      await openSettings();
      fireEvent.click(screen.getByTestId(open));
      fireEvent.click(screen.getByTestId(confirm));
      expect(actions).toHaveBeenCalledExactlyOnceWith(
        `/api/v1/sessions/${encodeURIComponent(target)}/decommission`, JSON.stringify(body),
      );
      const finish = () => act(async () => pending.resolve(Response.json({
        session_id: registrationId, persona: "ferris", ...body, status: "decommissioned", unregistered: false,
      })));
      return { apiClient, finish };
    }

    it("retires both old IDs after switching to a sibling without clearing its state", async () => {
      const { apiClient, finish } = await pendingTeardown("exact-thread");
      fireEvent.change(screen.getByTestId("session-selector"), { target: { value: sibling.id } });
      await waitFor(() => expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy"));
      const transcripts = vi.spyOn(apiClient, "getSessionTranscript");
      await finish();
      expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
      expect(transcripts).not.toHaveBeenCalled();

      // Reselect the persona after discovery drops the sibling.
      const sessions = vi.spyOn(apiClient, "getSessions").mockResolvedValue({ sessions: [] });
      await act(async () => { fireEvent.focus(window); });
      await act(async () => { fireEvent.click(screen.getByTestId("agent-row-ferris")); });
      await openSettings();
      expect(screen.queryByTestId("session-id-pill")).toBeNull();
      sessions.mockResolvedValue({ sessions: [registrationId, "exact-thread"].map((id) => ({
        ...sibling, id, adapter: "codex",
      })) });
      await act(async () => { fireEvent.focus(window); });
      expect(screen.queryByTestId("session-id-pill")).toBeNull();
      expect(transcripts).not.toHaveBeenCalledWith(registrationId);
      expect(transcripts).not.toHaveBeenCalledWith("exact-thread");
      expect(transcripts).not.toHaveBeenCalledWith("ferris");
    });

    it("preserves a fresh spin-up that reuses the same persona and registration ID", async () => {
      const { apiClient, finish } = await pendingTeardown(registrationId);
      vi.spyOn(apiClient, "getSessions").mockResolvedValue({ sessions: [] });
      await spinUpFerris();
      await finish();
      expect(screen.queryByText("Tore down session")).toBeNull();
      const transcripts = vi.spyOn(apiClient, "getSessionTranscript");
      await act(async () => { fireEvent.click(screen.getByTestId("agent-row-ferris")); });
      await act(async () => { fireEvent.focus(window); });
      await openSettings();
      expect(screen.getByTestId("session-id-pill")).toHaveAttribute("title", registrationId);
      expect(transcripts).toHaveBeenCalledWith(registrationId);
      expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
    });

    it("ignores teardown across a new cookie authentication on the same client", async () => {
      const { apiClient, finish } = await pendingTeardown("exact-thread");
      vi.spyOn(apiClient, "pair").mockResolvedValue({
        authenticated: true, authority: { tier: "owner", login: "new-owner" },
      });
      fireEvent.click(screen.getByTestId("authority-status-btn"));
      fireEvent.change(screen.getByRole("textbox", { name: "1-Hour Pairing Code" }), {
        target: { value: "FL-123456" },
      });
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Pair with Code" })); });
      expect(screen.getByTestId("authority-status-btn")).toHaveTextContent("Owner: new-owner");
      await finish();
      await act(async () => { fireEvent.focus(window); });
      expect(screen.getByTestId("session-selector")).toHaveValue("exact-thread");
      expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
    });

    it.each([sibling.id.toUpperCase(), "ferris"])("loads a distinct replacement named %s after teardown", async (id) => {
      const { apiClient } = await arm(Promise.resolve(Response.json({
        session_id: sibling.id, persona: "ferris", ...body, status: "decommissioned", unregistered: false,
      })));
      vi.spyOn(apiClient, "getSessions").mockResolvedValue({ sessions: [sibling, { ...sibling, id }] });
      const transcripts = vi.spyOn(apiClient, "getSessionTranscript");
      await act(async () => { fireEvent.click(screen.getByTestId(confirm)); });
      expect(transcripts).toHaveBeenCalledWith(id);
      expect(transcripts).not.toHaveBeenCalledWith(sibling.id);
      expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
    });

    it.each(["exact-thread", sibling.id])("only retires a registration matched by teardown of %s", async (target) => {
      const matching = target === "exact-thread";
      const { apiClient, actions } = dashboard({ registrationId, action: Promise.resolve(Response.json({
        session_id: matching ? registrationId : target, persona: "ferris", ...body, status: "decommissioned",
        handshake_dispatched: false, runtime_stopped: true, unregistered: false, prompt: null,
      })) });
      render(<App apiClient={apiClient} wsClient={socket()} initialSelectedAgentName="ferris" />);
      await spinUpFerris();
      fireEvent.change(screen.getByTestId("session-selector"), { target: { value: target } });
      await openSettings(target);
      expect(screen.getByTestId("session-id-pill")).toHaveAttribute("title", target);
      fireEvent.click(screen.getByTestId(open));
      const sessions = vi.spyOn(apiClient, "getSessions").mockResolvedValue({ sessions: [] });
      vi.spyOn(apiClient, "getAgents").mockResolvedValue({ agents: [], areas: [], routes: [] });
      const transcripts = vi.spyOn(apiClient, "getSessionTranscript");
      await act(async () => { fireEvent.click(screen.getByTestId(confirm)); });
      expect(actions).toHaveBeenCalledExactlyOnceWith(`/api/v1/sessions/${target}/decommission`, JSON.stringify(body));
      await openSettings();
      if (!matching) {
        expect(screen.getByTestId("session-id-pill")).toHaveAttribute("title", registrationId);
        expect(transcripts).toHaveBeenCalledWith(registrationId);
        return;
      }
      expect(transcripts).not.toHaveBeenCalledWith(registrationId);
      expect(screen.queryByTestId("session-id-pill")).toBeNull();

      // Stale discovery must not restore either ID or fall back to the bare persona.
      sessions.mockResolvedValue({ sessions: [registrationId, "exact-thread"].map((id) => ({
        ...sibling, id, adapter: "codex",
      })) });
      await act(async () => { fireEvent.focus(window); });
      expect(screen.queryByTestId("session-selector")).toBeNull();
      expect(transcripts).not.toHaveBeenCalledWith(registrationId);
      expect(transcripts).not.toHaveBeenCalledWith("exact-thread");
      expect(transcripts).not.toHaveBeenCalledWith("ferris");
    });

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
    expect(actions).toHaveBeenCalledExactlyOnceWith(
      `/api/v1/sessions/${sibling.id}/${endpoint}`,
      JSON.stringify(endpoint === "interrupt" ? { require_exact_native_id: true } : body),
    );
    fireEvent.change(screen.getByTestId("session-selector"), { target: { value: "exact-thread" } });
    await waitFor(() => expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy"));
    expect(screen.getByTestId("interrupt-session-btn")).toBeEnabled();
    if (endpoint === "decommission") {
      fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
      fireEvent.click(screen.getByTestId(open));
    }
    await act(async () => pending.resolve(Response.json({ session_id: sibling.id, ...body,
      ...(endpoint === "interrupt" ? { interrupted: true, vendor: "claude", method: "sigint" } : {}),
    })));
    if (endpoint === "decommission") {
      expect(screen.getByTestId(confirm)).toBeEnabled();
      // Only the selected session remains, so the multi-session picker disappears.
      expect(screen.queryByTestId("session-selector")).toBeNull();
      fireEvent.click(screen.getByTestId("decommission-modal-close-btn"));
      await openSettings();
      expect(screen.getByTestId("session-id-pill")).toHaveAttribute("title", "exact-thread");
    } else {
      expect(screen.getByTestId("session-selector")).toHaveValue("exact-thread");
    }
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
    expect(screen.queryByTestId("compact-feedback")).toBeNull();
  });
});

describe("App session settings selection", () => {
  it("refreshes the queue and busy badge before polling when spin-up reuses the selected ID", async ({ onTestFinished }) => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    onTestFinished(() => { vi.useRealTimers(); });
    const registrationId = "codex:ferris";
    const { apiClient } = dashboard({ registrationId });
    render(<App apiClient={apiClient} wsClient={socket()} initialSelectedAgentName="ferris" />);
    await screen.findByTestId("session-selector");
    const transcript = (id: string, busy: boolean) => ({
      session_id: registrationId, turns: [], is_busy: busy,
      queue: [{ id, session_id: registrationId, prompt: id, by: "owner", created_at: "2026-01-01T00:00:00Z" }],
    });
    const transcripts = vi.spyOn(apiClient, "getSessionTranscript").mockResolvedValue(transcript("previous", true));
    await spinUpFerris();
    expect(await screen.findByTestId("queued-prompt-item-previous")).toBeInTheDocument();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");

    // Let the new registration commit before the old selection's discovery request returns.
    const discovery = deferred<{ sessions: typeof sibling[] }>();
    const sessions = vi.spyOn(apiClient, "getSessions").mockReturnValueOnce(discovery.promise);
    transcripts.mockResolvedValue(transcript("current", false));
    const spinUp = spinUpFerris();
    await waitFor(() => expect(sessions).toHaveBeenCalled());
    await act(async () => discovery.resolve({ sessions: [sibling] }));
    await spinUp;

    expect(screen.queryByTestId("queued-prompt-item-previous")).toBeNull();
    expect(screen.getByTestId("queued-prompt-item-current")).toBeInTheDocument();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
  });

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
    await spinUpFerris();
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
