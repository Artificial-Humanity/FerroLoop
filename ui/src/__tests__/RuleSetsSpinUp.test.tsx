// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import {
  buildCanonicalPermissionPolicy,
  type CanonicalPermissionPolicy,
  permissionModeRules,
  SpinUpAgentModal,
} from "../components/SpinUpAgentModal";
import type {
  RuleSetsResponse,
  SpinUpSessionRequest,
  SpinUpSessionResponse,
} from "../types/api";
import { TEST_PROJECTS } from "./fixtures/testAgents";
import { goldenRuleSets, stubGoldenRuleSets } from "./fixtures/ruleSets";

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

  it("does not offer bypass while the rule sets load: it would be sent without a policy", () => {
    vi.spyOn(HubApiClient.prototype, "getRuleSets").mockReturnValue(new Promise(() => {}));
    renderDialog();
    const options = postureOptions();
    expect(options.bypass.disabled).toBe(true);
    for (const value of ["ask", "accept-edits", "auto", "plan"]) {
      expect(options[value].disabled).toBe(false);
    }
  });

  it("does not offer or send bypass after the rule sets fail", async () => {
    vi.spyOn(HubApiClient.prototype, "getRuleSets").mockRejectedValue(new Error("Hub is down"));
    const onSpinUp = renderDialog();
    await screen.findByText(/Rule sets unavailable \(Hub is down\)/);
    expect(postureOptions().bypass.disabled).toBe(true);
    // Even a forced selection is refused before the request: the Hub would not gate it.
    fireEvent.change(screen.getByTestId("spin-up-posture-select"), { target: { value: "bypass" } });
    fireEvent.click(screen.getByTestId("spin-up-submit-btn"));
    expect(await screen.findByRole("alert")).toHaveTextContent(/bypass needs the Hub's rule sets/);
    expect(onSpinUp).not.toHaveBeenCalled();
  });

  it("offers bypass once the rule sets load, and sends it as a policy", async () => {
    stubGoldenRuleSets();
    const onSpinUp = renderDialog();
    await screen.findByTestId("spin-up-compile-receipt");
    expect(postureOptions().bypass.disabled).toBe(false);
    fireEvent.change(screen.getByTestId("spin-up-posture-select"), { target: { value: "bypass" } });
    fireEvent.click(screen.getByTestId("spin-up-submit-btn"));
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    const policy = onSpinUp.mock.calls[0][0].permission_policy as CanonicalPermissionPolicy;
    expect(policy.posture).toBe("bypass");
  });

  it("reports a served answer without the selected rule set as an error, and sends no policy", async () => {
    const served = goldenRuleSets();
    const withoutWorkspace: RuleSetsResponse = {
      ...served,
      rule_sets: served.rule_sets.filter((set) => set.id !== "workspace"),
    };
    vi.spyOn(HubApiClient.prototype, "getRuleSets").mockResolvedValue(withoutWorkspace);
    const onSpinUp = renderDialog();
    expect(
      await screen.findByText(/the Hub does not offer the workspace rule set/),
    ).toHaveTextContent(
      "Rule sets unavailable (the Hub does not offer the workspace rule set). Spin-up sends the posture only.",
    );
    expect(screen.getByTestId("spin-up-rule-sets-status")).not.toHaveTextContent("Loading");
    for (const id of RULE_CONTROLS) expect(screen.getByTestId(id)).toBeDisabled();
    expect(postureOptions().bypass.disabled).toBe(true);
    fireEvent.change(screen.getByTestId("spin-up-posture-select"), { target: { value: "ask" } });
    fireEvent.click(screen.getByTestId("spin-up-submit-btn"));
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).not.toHaveProperty("permission_policy");
  });

  it("shows in the auto-accept grid what the bypass policy holds for each capability", async () => {
    stubGoldenRuleSets();
    const onSpinUp = renderDialog();
    await screen.findByTestId("spin-up-compile-receipt");
    const mode = screen.getByTestId("spin-up-permission-mode-select");
    fireEvent.change(mode, { target: { value: "granular" } });
    fireEvent.change(mode, { target: { value: "auto-accept" } });
    expect(
      (screen.getByTestId("spin-up-perm-select-fs_write_protected") as HTMLSelectElement).value,
    ).toBe("deny");
    // The served default deny is no explicit deny rule, so bypass is not refused.
    expect(screen.queryByTestId("spin-up-compile-refused")).toBeNull();
    // Bypass applies no defaults: the Claude receipt claims no protected-path deny rules.
    expect(screen.queryByText(/fs_write_protected compiled as tool-scoped deny/)).toBeNull();
    fireEvent.click(screen.getByTestId("spin-up-submit-btn"));
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    const policy = onSpinUp.mock.calls[0][0].permission_policy as CanonicalPermissionPolicy;
    expect(policy.posture).toBe("bypass");
    for (const { id, default: canonicalDefault } of goldenRuleSets().capabilities) {
      const grid = screen.getByTestId(`spin-up-perm-select-${id}`) as HTMLSelectElement;
      expect(grid.value, id).toBe(holds(policy, id, canonicalDefault));
    }
  });

  it("builds auto-accept rules whose effect is the matrix value for every capability", () => {
    const ruleSets = goldenRuleSets();
    const rules = permissionModeRules("auto-accept", ruleSets)!;
    const policy = buildCanonicalPermissionPolicy({
      posture: "bypass",
      sandbox: "vendor-default",
      capabilities: ruleSets.capabilities,
      matrix: rules.effects,
      patternRules: rules.pattern_rules,
    });
    for (const { id, default: canonicalDefault } of ruleSets.capabilities) {
      expect(rules.effects[id], id).toBe(holds(policy, id, canonicalDefault));
    }
  });
});

/** The posture options by value. */
function postureOptions(): Record<string, HTMLOptionElement> {
  const select = screen.getByTestId("spin-up-posture-select") as HTMLSelectElement;
  return Object.fromEntries(Array.from(select.options).map((o) => [o.value, o]));
}

/** The effect a policy holds for a whole capability: its rule, else the canonical default. */
function holds(
  policy: Pick<CanonicalPermissionPolicy, "rules">,
  capability: string,
  canonicalDefault: string,
): string {
  const rule = policy.rules.find((r) => r.capability === capability && !r.pattern);
  return rule?.effect ?? canonicalDefault;
}
