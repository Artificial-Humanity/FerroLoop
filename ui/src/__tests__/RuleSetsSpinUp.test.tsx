// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import { SpinUpAgentModal } from "../components/SpinUpAgentModal";
import type { SpinUpSessionRequest, SpinUpSessionResponse } from "../types/api";
import { TEST_PROJECTS } from "./fixtures/testAgents";
import { stubGoldenRuleSets } from "./fixtures/ruleSets";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function renderDialog() {
  const onSpinUp = vi.fn(
    async (req: SpinUpSessionRequest): Promise<SpinUpSessionResponse> => ({
      session_id: "fixture",
      persona: req.persona,
      project: req.project,
      role: req.role,
      vendor: req.vendor,
      model: req.model ?? null,
      node_id: "",
      hosted: true,
      status: "running",
      hydration_dispatched: true,
    }),
  );
  render(
    <SpinUpAgentModal
      isOpen
      onClose={vi.fn()}
      initialProject="ai-lab-amd"
      projects={TEST_PROJECTS}
      onSpinUp={onSpinUp}
    />,
  );
  fireEvent.change(screen.getByTestId("spin-up-persona-input"), {
    target: { value: "fixture-persona" },
  });
  return onSpinUp;
}

const RULE_CONTROLS = [
  "spin-up-sandbox-select",
  "spin-up-rule-preset-select",
  "spin-up-require-fs-enforcement-checkbox",
  "spin-up-unenforced-defaults-select",
  "spin-up-permission-mode-select",
];

describe("spin-up rule controls read the Hub's rule sets (#667)", () => {
  it("disables the rule controls while the rule sets load", () => {
    vi.spyOn(HubApiClient.prototype, "getRuleSets").mockReturnValue(new Promise(() => {}));
    renderDialog();
    expect(screen.getByTestId("spin-up-rule-sets-status")).toHaveTextContent("Loading rule sets");
    for (const id of RULE_CONTROLS) expect(screen.getByTestId(id)).toBeDisabled();
    expect(screen.queryByTestId("spin-up-compile-receipt")).toBeNull();
    expect(screen.getByTestId("spin-up-posture-select")).toBeEnabled();
  });

  it("spins up with the posture alone, never a policy, when the rule sets fail", async () => {
    vi.spyOn(HubApiClient.prototype, "getRuleSets").mockRejectedValue(new Error("Hub is down"));
    const onSpinUp = renderDialog();
    expect(await screen.findByTestId("spin-up-rule-sets-status")).toHaveTextContent(
      "Rule sets unavailable (Hub is down). Spin-up sends the posture only.",
    );
    for (const id of RULE_CONTROLS) expect(screen.getByTestId(id)).toBeDisabled();
    // A touched posture would send a policy; without rule sets it sends the posture.
    fireEvent.change(screen.getByTestId("spin-up-posture-select"), { target: { value: "ask" } });
    fireEvent.click(screen.getByTestId("spin-up-submit-btn"));
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).toMatchObject({ posture: "ask" });
    expect(onSpinUp.mock.calls[0][0]).not.toHaveProperty("permission_policy");
  });

  it("sends the policy of the served rule set the user picks", async () => {
    stubGoldenRuleSets();
    const onSpinUp = renderDialog();
    await screen.findByTestId("spin-up-compile-receipt");
    const preset = screen.getByTestId("spin-up-rule-preset-select") as HTMLSelectElement;
    expect(preset).toBeEnabled();
    expect(preset.value).toBe("workspace");
    expect(Array.from(preset.options).map((o) => o.value)).toEqual([
      "read-only",
      "workspace",
      "workspace-web",
      "custom",
    ]);
    expect(
      (screen.getByTestId("spin-up-perm-select-network_web") as HTMLSelectElement).value,
    ).toBe("deny");
    fireEvent.change(screen.getByTestId("spin-up-posture-select"), { target: { value: "ask" } });
    fireEvent.change(preset, { target: { value: "read-only" } });
    expect(
      (screen.getByTestId("spin-up-perm-select-shell_exec") as HTMLSelectElement).value,
    ).toBe("ask");
    fireEvent.click(screen.getByTestId("spin-up-submit-btn"));
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0].permission_policy).toEqual({
      schema_version: 1,
      posture: "ask",
      sandbox: "vendor-default",
      require_fs_enforcement: false,
      unenforced_defaults: "refuse",
      rules: [
        { capability: "fs_read_workspace", effect: "allow" },
        { capability: "fs_write_workspace", effect: "deny" },
        { capability: "network_web", effect: "deny" },
      ],
    });
  });
});
