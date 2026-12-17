// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import { AgentSettingsModal } from "../components/AgentSettingsModal";
import { ChatPane } from "../components/ChatPane";

const source = { source: "built_in", observed_at_ms: null, max_age_ms: null };
let fixtureNumber = 0;

function catalogClient(models: unknown[], vendor = "codex") {
  const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
    const path = String(input);
    if (path.endsWith(`/vendors/${vendor}/catalog`)) {
      return Response.json({
        vendor,
        models,
        models_source: source,
        permission_source: source,
        stale: false,
      });
    }
    return Response.json({ sessions: [] });
  });
  return { fetchImpl, client: new HubApiClient({ fetchImpl, baseUrl: `https://deck-catalog-fixture-${++fixtureNumber}.invalid` }) };
}

type SettingsOverride = Partial<React.ComponentProps<typeof AgentSettingsModal>>;

function settingsElement(
  apiClient: HubApiClient,
  settings: SettingsOverride = {},
  onChangeModelAndThinking = vi.fn(),
) {
  return <AgentSettingsModal
    isOpen onClose={vi.fn()} agentName="fixture" sessionId="exact-thread" adapter="codex"
    selectedModel="retired-model" selectedThinkingLevel="unlisted-effort"
    availableModels={["discovery-only", "gpt-6.1-sol"]}
    apiClient={apiClient} onChangeModelAndThinking={onChangeModelAndThinking}
    contextEstimate={{ usedTokens: 0, maxTokens: 1000, percent: 0 }}
    canCompact={false} compacting={false} onCompactContext={vi.fn()}
    canClear={false} clearing={false} onOpenClearModal={vi.fn()}
    canDecommission={false} decommissioning={false} onOpenDecommissionModal={vi.fn()}
    {...settings}
  />;
}

function renderSettings(apiClient: HubApiClient, settings?: SettingsOverride) {
  const onChangeModelAndThinking = vi.fn();
  render(settingsElement(apiClient, settings, onChangeModelAndThinking));
  return onChangeModelAndThinking;
}

const modelSelect = () => screen.getByTestId<HTMLSelectElement>("session-model-select");
const effortSelect = () => screen.getByTestId<HTMLSelectElement>("session-thinking-select");

afterEach(cleanup);

describe("session model catalog", () => {
  it("offers only catalog models and keeps an unavailable current model as a disabled choice", async () => {
    const { client } = catalogClient([{ id: "offered-model", label: "Offered model" }]);
    const change = renderSettings(client);
    await waitFor(() => expect(within(modelSelect()).getByRole("option", { name: "Offered model" })).toBeEnabled());

    expect(modelSelect()).toHaveValue("retired-model");
    expect(within(modelSelect()).getByRole("option", { name: /retired-model.*current.*unavailable/i })).toBeDisabled();
    expect(within(modelSelect()).queryByRole("option", { name: /discovery-only|gpt-6\.1-sol/ })).toBeNull();
    expect(effortSelect()).toBeDisabled();
    fireEvent.change(modelSelect(), { target: { value: "offered-model" } });
    expect(change).toHaveBeenCalledWith("offered-model", "");
  });

  it("shows the exact model's available efforts and requests a required effort before switching", async () => {
    const { client } = catalogClient([
      { id: "first-model", efforts: [{ id: "high" }] },
      { id: "second-model", effort_required: true, efforts: [{ id: "low", label: "Economy" }] },
    ], "grok");
    const change = renderSettings(client, {
      adapter: "grok", selectedModel: "first-model", selectedThinkingLevel: "high",
    });
    await waitFor(() => expect(within(modelSelect()).getByRole("option", { name: "second-model" })).toBeEnabled());
    fireEvent.change(modelSelect(), { target: { value: "second-model" } });
    expect(change).not.toHaveBeenCalled();
    expect(within(effortSelect()).queryByRole("option", { name: "high" })).toBeNull();
    fireEvent.change(effortSelect(), { target: { value: "low" } });
    expect(change).toHaveBeenCalledWith("second-model", "low");
  });

  it("keeps the requested session's model when another session has the same persona", async () => {
    const { client } = catalogClient([{ id: "offered-model", label: "Offered model" }]);
    vi.spyOn(client, "getSessions").mockResolvedValue({ sessions: [{
      id: "sibling-thread", source: "route", persona: "fixture", adapter: "muse",
      status: "active", model: "sibling-model", thinking_level: "high",
    }] });
    renderSettings(client);
    await waitFor(() => expect(within(modelSelect()).getByRole("option", { name: "Offered model" })).toBeEnabled());

    expect(modelSelect()).toHaveValue("retired-model");
    expect(effortSelect()).toHaveValue("unlisted-effort");
    expect(screen.getByTestId("chat-active-model-badge")).toHaveTextContent("retired-model");
  });

  it.each(["client", "token", "epoch"])(
    "discards a late settings read after the %s changes for the same session",
    async (change) => {
      const { client } = catalogClient([{ id: "old-model" }, { id: "new-model" }]);
      const replacement = catalogClient([{ id: "new-model" }]).client;
      type Sessions = Awaited<ReturnType<HubApiClient["getSessions"]>>;
      const session = (model: string): Sessions => ({ sessions: [{
        id: "exact-thread", persona: "fixture", adapter: "codex", model,
        source: "route", status: "running",
      }] });
      let finishOldRead!: (value: Sessions) => void;
      const old = new Promise<Sessions>((resolve) => { finishOldRead = resolve; });
      const read = vi.spyOn(client, "getSessions").mockReturnValueOnce(old)
        .mockResolvedValue(session("new-model"));
      vi.spyOn(replacement, "getSessions").mockResolvedValue(session("new-model"));
      let epoch = 0;
      const settings = { selectedModel: "", getSessionSettingsAuthEpoch: () => epoch };
      const { rerender } = render(settingsElement(client, settings));
      await waitFor(() => expect(read).toHaveBeenCalledOnce());

      if (change === "token") act(() => client.setToken("rotated-fixture-token"));
      if (change === "epoch") epoch++;
      rerender(settingsElement(change === "client" ? replacement : client, settings));
      await waitFor(() => expect(modelSelect()).toHaveValue("new-model"));

      await act(async () => finishOldRead(session("old-model")));
      expect(modelSelect()).toHaveValue("new-model");
      if (change === "token") act(() => client.setToken(null));
    },
  );

  it.each(["settled", "pending"])(
    "reloads a %s catalog across owner-to-peer cookie pairing",
    async (oldResponse) => {
      const pending: Array<(response: Response) => void> = [];
      const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        if (!String(input).endsWith("/vendors/codex/catalog")) return Response.json({ sessions: [] });
        expect(new Headers(init?.headers).get("Authorization")).toBeNull();
        return new Promise<Response>((resolve) => pending.push(resolve));
      });
      const fixture = `settings-auth-catalog-${++fixtureNumber}`;
      const client = new HubApiClient({ fetchImpl, baseUrl: `https://${fixture}.invalid`, storageKey: fixture });
      const catalog = (id: string, label: string) => Response.json({
        vendor: "codex", stale: false, models: [{ id, label }], models_source: source, permission_source: source,
      });
      let epoch = 1;
      const getSessionSettingsAuthEpoch = () => epoch;
      const { rerender } = render(settingsElement(client, {
        getSessionSettingsAuthEpoch, settingsAuthority: { tier: "owner", login: "fixture" },
      }));
      await waitFor(() => expect(pending).toHaveLength(1));
      const ownerOption = () => within(modelSelect()).queryByRole("option", { name: "Owner model" });
      if (oldResponse === "settled") {
        await act(async () => pending[0](catalog("owner-choice", "Owner model")));
        expect(ownerOption()).toBeInTheDocument();
      }

      epoch++;
      rerender(settingsElement(client, {
        getSessionSettingsAuthEpoch, settingsAuthority: { tier: "peer", agent: "fixture" },
      }));
      expect(ownerOption()).toBeNull();
      expect(modelSelect()).toBeDisabled();
      await waitFor(() => expect(pending).toHaveLength(2));
      await act(async () => pending[1](catalog("peer-choice", "Peer model")));
      expect(within(modelSelect()).getByRole("option", { name: "Peer model" })).toBeEnabled();

      if (oldResponse === "pending") {
        await act(async () => pending[0](catalog("owner-choice", "Owner model")));
      }
      expect(ownerOption()).toBeNull();
      expect(within(modelSelect()).getByRole("option", { name: "Peer model" })).toBeEnabled();
    },
  );

  it("clears a pending model choice when re-pairing with the same token and session ID", async () => {
    const { client } = catalogClient([{ id: "original-model" }, { id: "next-model" }]);
    client.setToken("same-fixture-token");
    let failWrite!: (reason: Error) => void;
    const pending = new Promise<unknown>((_resolve, reject) => { failWrite = reject; });
    const write = vi.fn(() => pending);
    let epoch = 1;
    const chat = () => <ChatPane
      agentName="fixture" sessionId="exact-thread" adapter="codex" model="original-model"
      turns={[]} agentSettingsOpen apiClient={client} onSetSessionModel={write}
      getSessionSettingsAuthEpoch={() => epoch}
    />;
    const { rerender } = render(chat());
    await waitFor(() => expect(within(modelSelect()).getByRole("option", { name: "next-model" })).toBeEnabled());
    fireEvent.change(modelSelect(), { target: { value: "next-model" } });
    expect(write).toHaveBeenCalledOnce();
    expect(modelSelect()).toHaveValue("next-model");

    epoch++;
    rerender(chat());
    expect(modelSelect()).toHaveValue("original-model");
    await waitFor(() => expect(modelSelect()).toBeEnabled());
    await act(async () => failWrite(new Error("late old model error")));
    expect(modelSelect()).toHaveValue("original-model");
    expect(screen.queryByText("late old model error")).toBeNull();
    act(() => client.setToken(null));
  });

  it("does not synthesize choices for an empty authoritative catalog", async () => {
    const { client, fetchImpl } = catalogClient([], "muse");
    renderSettings(client, { adapter: "muse", selectedModel: "", selectedThinkingLevel: "" });
    await waitFor(() => expect(fetchImpl).toHaveBeenCalledWith(
      expect.stringMatching(/\/api\/v1\/vendors\/muse\/catalog$/), expect.anything(),
    ));
    await waitFor(() => expect(screen.getByRole("status", { name: "Model catalog status" })).toHaveTextContent(/offers no models/i));
    expect(modelSelect()).toBeDisabled();
    expect(Array.from(modelSelect().options, (option) => option.value)).toEqual([""]);
    expect(effortSelect()).toBeDisabled();
  });
});
