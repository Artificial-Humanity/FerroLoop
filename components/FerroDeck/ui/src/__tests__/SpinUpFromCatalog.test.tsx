import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import { SpinUpAgentModal } from "../components/SpinUpAgentModal";

const source = { source: "built_in", observed_at_ms: null, max_age_ms: null };

describe("standalone spin-up catalog", () => {
  it.each([
    ["an empty vendor list", []],
    ["a catalog-only vendor list", [
      { id: "claude", label: "Claude Code CLI", colour: "orange", capabilities: ["catalog"] },
    ]],
  ])("guards launch when the Hub returns %s", async (_name, vendors) => {
    const fetchImpl = vi.fn(async () => Response.json({ vendors }));
    const apiClient = new HubApiClient({ baseUrl: "https://catalog-fixture.invalid", fetchImpl });
    render(<SpinUpAgentModal isOpen onClose={vi.fn()} apiClient={apiClient} />);

    await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent("The Hub offers no vendor that can launch."));
    expect(screen.getByTestId("spin-up-vendor-select")).toBeDisabled();
    expect(screen.getByTestId("spin-up-model-input")).toBeDisabled();
    expect(screen.getByTestId("spin-up-submit-btn")).toBeDisabled();

    fireEvent.change(screen.getByTestId("spin-up-persona-input"), { target: { value: "fiona" } });
    fireEvent.submit(screen.getByTestId("spin-up-submit-btn").closest("form")!);
    expect(fetchImpl).toHaveBeenCalledTimes(1);
    expect(fetchImpl).toHaveBeenCalledWith("https://catalog-fixture.invalid/api/v1/vendors", expect.anything());
  });

  it.each([
    ["empty", { efforts: [], default_effort: null, effort_required: false }],
    ["omitted", {}],
  ])("offers launchable vendors and submits the model alone when effort fields are %s", async (_name, effortFields) => {
    const spinUp = vi.fn();
    const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const path = new URL(String(input)).pathname;
      if (path === "/api/v1/vendors") {
        return Response.json({ vendors: [
          { id: "antigravity", label: "Google Antigravity", colour: "violet", capabilities: ["catalog", "launch"] },
          { id: "claude", label: "Claude Code CLI", colour: "orange", capabilities: ["catalog", "launch"] },
          { id: "grok", label: "xAI Grok", colour: "amber", capabilities: ["catalog"] },
        ] });
      }
      if (path === "/api/v1/vendors/claude/catalog") {
        return Response.json({
          vendor: "claude", stale: false, error: null, models_source: source,
          permission_modes: [], permission_presets: [], permission_source: source,
          models: [{
            id: "listed-model", label: "Adapter model", is_default: false,
            context_window: 32000, selectable_windows: [], ...effortFields,
          }],
        });
      }
      if (path === "/api/v1/sessions/spin-up" && init?.method === "POST") {
        spinUp(JSON.parse(String(init.body)));
        return Response.json({ session_id: "claude:fiona" });
      }
      return new Response("Not found", { status: 404 });
    });
    const apiClient = new HubApiClient({ baseUrl: "https://catalog-fixture.invalid", fetchImpl });
    render(<SpinUpAgentModal isOpen onClose={vi.fn()} apiClient={apiClient} />);

    const vendor = screen.getByTestId("spin-up-vendor-select");
    const model = screen.getByTestId("spin-up-model-input");
    const submit = screen.getByTestId("spin-up-submit-btn");
    await waitFor(() => expect(submit).toBeEnabled());

    expect(vendor).toHaveValue("claude");
    expect(within(vendor).queryByRole("option", { name: "xAI Grok" })).toBeNull();
    expect(within(model).getAllByRole("option")).toHaveLength(2);
    expect(screen.queryByTestId("spin-up-effort-select")).toBeNull();

    fireEvent.change(model, { target: { value: "listed-model" } });
    fireEvent.change(screen.getByTestId("spin-up-persona-input"), { target: { value: "fiona" } });
    fireEvent.click(submit);

    await waitFor(() => expect(spinUp).toHaveBeenCalledTimes(1));
    const [body] = spinUp.mock.calls[0];
    expect(body).toMatchObject({ vendor: "claude", model: "listed-model" });
    expect(body).not.toHaveProperty("thinking_level");
  });
});
