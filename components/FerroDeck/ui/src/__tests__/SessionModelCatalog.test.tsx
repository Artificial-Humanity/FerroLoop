// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import { AgentSettingsModal } from "../components/AgentSettingsModal";

const source = { source: "built_in", observed_at_ms: null, max_age_ms: null };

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
  return { fetchImpl, client: new HubApiClient({ fetchImpl, baseUrl: "https://deck-catalog-fixture.invalid" }) };
}

function renderSettings(apiClient: HubApiClient, settings: {
  selectedModel?: string;
  selectedThinkingLevel?: string;
  adapter?: string;
} = {}) {
  const onChangeModelAndThinking = vi.fn();
  render(<AgentSettingsModal
    isOpen onClose={vi.fn()} agentName="fixture" sessionId="exact-thread" adapter="codex"
    selectedModel="retired-model" selectedThinkingLevel="unlisted-effort"
    availableModels={["discovery-only", "gpt-6.1-sol"]}
    apiClient={apiClient} onChangeModelAndThinking={onChangeModelAndThinking}
    contextEstimate={{ usedTokens: 0, maxTokens: 1000, percent: 0 }}
    canCompact={false} compacting={false} onCompactContext={vi.fn()}
    canClear={false} clearing={false} onOpenClearModal={vi.fn()}
    canDecommission={false} decommissioning={false} onOpenDecommissionModal={vi.fn()}
    {...settings}
  />);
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

  it("does not synthesize choices for an empty authoritative catalog", async () => {
    const { client, fetchImpl } = catalogClient([], "muse");
    renderSettings(client, { adapter: "muse", selectedModel: "", selectedThinkingLevel: "" });
    await waitFor(() => expect(fetchImpl).toHaveBeenCalledWith(
      "https://deck-catalog-fixture.invalid/api/v1/vendors/muse/catalog", expect.anything(),
    ));
    await waitFor(() => expect(screen.getByRole("status", { name: "Model catalog status" })).toHaveTextContent(/offers no models/i));
    expect(modelSelect()).toBeDisabled();
    expect(Array.from(modelSelect().options, (option) => option.value)).toEqual([""]);
    expect(effortSelect()).toBeDisabled();
  });
});
