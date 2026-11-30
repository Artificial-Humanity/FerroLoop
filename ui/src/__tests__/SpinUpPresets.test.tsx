// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import { parseVendorCatalogResponse } from "../api/vendors";
import {
  SpinUpAgentModal,
  spinUpDefaultPreset,
  spinUpPresetConfirmText,
  spinUpPresetNeedsConfirmation,
  spinUpPresetsAdvancedOnly,
} from "../components/SpinUpAgentModal";
import type { SpinUpSessionRequest, SpinUpSessionResponse } from "../types/api";
import { stubGoldenRuleSets } from "./fixtures/ruleSets";
import { TEST_PROJECTS } from "./fixtures/testAgents";
import {
  chooseAdvanced,
  goldenCatalogJson,
  launchVendors,
  previewedLaunchVendors,
  stubGoldenVendors,
  waitForSpinUpCatalog,
} from "./fixtures/vendors";

// The spin-up dialog offers the vendor catalog's permission presets (#635 slice E). The ids are
// the catalog's: the dialog renders whatever the catalog lists, in its order.

function preset(id: string, patch: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    id,
    label: `Label ${id}`,
    description: `Description of ${id}.`,
    posture: "ask",
    sandbox: "vendor-default",
    rules: null,
    unenforced_defaults: "refuse",
    requires_confirmation: false,
    is_default: false,
    ...patch,
  };
}

const FULL_ACCESS = preset("full", {
  label: "Full access",
  description: "No limits.",
  posture: "bypass",
  sandbox: "off",
  rules: "custom",
  unenforced_defaults: "acknowledge",
  requires_confirmation: true,
});

/** Four presets: the catalog's default is the second one; the last needs confirmation. */
const CLAUDE_PRESETS = [
  preset("read", { label: "Read only", rules: "read-only" }),
  preset("work", {
    label: "Work in the project",
    description: "Changes in the project and the web.",
    posture: "accept-edits",
    rules: "workspace-web",
    is_default: true,
  }),
  preset("plan-first", { label: "Plan first", posture: "plan", description: null }),
  FULL_ACCESS,
];

const CODEX_PRESETS = [
  preset("accept-edits", { label: "Accept edits", posture: "accept-edits" }),
  preset("work", { label: "Work in the project", is_default: true }),
];

function catalogs(claude: unknown[] = CLAUDE_PRESETS, codex: unknown[] = CODEX_PRESETS) {
  return {
    claude: goldenCatalogJson("claude", { permission_presets: claude }),
    codex: goldenCatalogJson("codex", { permission_presets: codex }),
  };
}

function stubVendors(claude?: unknown[], codex?: unknown[]) {
  const stubs = stubGoldenVendors(catalogs(claude, codex));
  stubs.vendors.mockImplementation(async () => previewedLaunchVendors());
  return stubs;
}

beforeEach(() => {
  stubGoldenRuleSets();
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function dialog(
  isOpen: boolean,
  onSpinUp: (req: SpinUpSessionRequest) => Promise<SpinUpSessionResponse>,
  apiClient?: HubApiClient,
) {
  return (
    <SpinUpAgentModal
      isOpen={isOpen}
      onClose={vi.fn()}
      initialProject="ai-lab-amd"
      projects={TEST_PROJECTS}
      onSpinUp={onSpinUp}
      apiClient={apiClient}
    />
  );
}

function spinUpSpy(fail = false) {
  return vi.fn(async (req: SpinUpSessionRequest): Promise<SpinUpSessionResponse> => {
    if (fail) throw new Error("spin-up refused");
    return {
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
    };
  });
}

function renderDialog(fail = false) {
  const onSpinUp = spinUpSpy(fail);
  const view = render(dialog(true, onSpinUp));
  fireEvent.change(screen.getByTestId("spin-up-persona-input"), {
    target: { value: "fixture-persona" },
  });
  return { onSpinUp, ...view };
}

const submit = () => screen.getByTestId("spin-up-submit-btn") as HTMLButtonElement;
const radio = (id: string) => screen.getByTestId(`spin-up-preset-option-${id}`) as HTMLInputElement;
const advancedRadio = () => screen.getByTestId("spin-up-preset-advanced") as HTMLInputElement;
const checkedOption = () =>
  within(screen.getByTestId("spin-up-preset-group"))
    .getAllByRole("radio")
    .filter((r) => (r as HTMLInputElement).checked)
    .map((r) => r.getAttribute("data-testid"));

async function submitAndBody(onSpinUp: ReturnType<typeof spinUpSpy>, call = 1) {
  fireEvent.click(submit());
  await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(call));
  return onSpinUp.mock.calls[call - 1][0];
}

const PERMISSION_FIELDS = [
  "posture",
  "permission_preset",
  "confirm_permission_preset",
  "permission_policy",
] as const;

/** The permission fields of a spin-up body. */
function permissionFields(body: SpinUpSessionRequest) {
  const fields: Record<string, unknown> = {};
  for (const key of PERMISSION_FIELDS) {
    if (key in body) fields[key] = body[key];
  }
  return fields;
}

describe("spin-up permission presets from the vendor catalog (#635 slice E)", () => {
  it("lists presets in catalog order with labels and descriptions, default chosen", async () => {
    stubVendors();
    renderDialog();
    await waitForSpinUpCatalog();
    const group = screen.getByTestId("spin-up-preset-group");
    expect(group).toHaveAttribute("role", "radiogroup");
    expect(
      within(group)
        .getAllByRole("radio")
        .map((r) => r.getAttribute("data-testid")),
    ).toEqual([
      "spin-up-preset-option-read",
      "spin-up-preset-option-work",
      "spin-up-preset-option-plan-first",
      "spin-up-preset-option-full",
      "spin-up-preset-advanced",
    ]);
    expect(within(group).getByText("Work in the project")).toBeInTheDocument();
    expect(within(group).getByText("Changes in the project and the web.")).toBeInTheDocument();
    expect(within(group).getByText("Advanced…")).toBeInTheDocument();
    expect(checkedOption()).toEqual(["spin-up-preset-option-work"]);
    // A preset shows its catalog description as its receipt; the dialog compiles nothing.
    expect(screen.getByTestId("spin-up-preset-description")).toHaveTextContent(
      "Changes in the project and the web.",
    );
    expect(screen.getByTestId("spin-up-preset-summary")).toHaveTextContent(
      "posture=accept-edits · sandbox=vendor-default · rules=workspace-web",
    );
    expect(screen.queryByTestId("spin-up-permissions-section")).toBeNull();
    expect(screen.queryByTestId("spin-up-compile-receipt")).toBeNull();
    expect(screen.queryByTestId("spin-up-posture-select")).toBeNull();
  });

  it("sends the default preset by id, with no posture and no policy", async () => {
    stubVendors();
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({
      permission_preset: "work",
    });
  });

  it.each(["read", "work", "plan-first"])(
    "sends exactly permission_preset %s when the user picks it",
    async (id) => {
      stubVendors();
      const { onSpinUp } = renderDialog();
      await waitForSpinUpCatalog();
      fireEvent.click(radio(id));
      expect(radio(id)).toBeChecked();
      expect(submit()).toBeEnabled();
      expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({ permission_preset: id });
    },
  );

  it("says in the receipt when a preset acknowledges unenforced defaults", async () => {
    stubVendors();
    renderDialog();
    await waitForSpinUpCatalog();
    expect(screen.getByTestId("spin-up-preset-summary")).not.toHaveTextContent("acknowledged");
    fireEvent.click(radio("full"));
    expect(screen.getByTestId("spin-up-preset-summary")).toHaveTextContent(
      "posture=bypass · sandbox=off · rules=custom · unenforced defaults acknowledged",
    );
  });

  it.each([
    ["fail", () => Promise.reject(new Error("rule sets down"))],
    ["are still loading", () => new Promise<never>(() => {})],
  ])("sends the default preset when the rule sets %s", async (_, getRuleSets) => {
    vi.spyOn(HubApiClient.prototype, "getRuleSets").mockImplementation(getRuleSets);
    stubVendors();
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    expect(checkedOption()).toEqual(["spin-up-preset-option-work"]);
    expect(submit()).toBeEnabled();
    expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({
      permission_preset: "work",
    });
  });

  it("shows a preset without a description as such", async () => {
    stubVendors();
    renderDialog();
    await waitForSpinUpCatalog();
    fireEvent.click(radio("plan-first"));
    expect(screen.getByTestId("spin-up-preset-description")).toHaveTextContent(
      "The vendor catalog gives no description of this preset.",
    );
  });

  it("needs confirmation for full access, and sends confirm_permission_preset then", async () => {
    stubVendors();
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    expect(screen.queryByTestId("spin-up-preset-confirm")).toBeNull();
    fireEvent.click(radio("full"));
    const confirm = screen.getByTestId("spin-up-preset-confirm");
    expect(confirm).toHaveTextContent(
      "Full access: no limits. The agent can change any file and run any command.",
    );
    const box = screen.getByTestId("spin-up-preset-confirm-checkbox") as HTMLInputElement;
    expect(box.checked).toBe(false);
    expect(submit()).toBeDisabled();
    expect(submit()).toHaveAttribute("title", "Confirm the Full access preset to spin up with it.");
    // A submit (Enter in a field) is refused too.
    fireEvent.submit(screen.getByTestId("spin-up-agent-modal").querySelector("form")!);
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Confirm the Full access preset to spin up with it.",
    );
    expect(onSpinUp).not.toHaveBeenCalled();

    fireEvent.click(box);
    expect(box.checked).toBe(true);
    expect(submit()).toBeEnabled();
    expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({
      permission_preset: "full",
      confirm_permission_preset: true,
    });
  });

  it("asks for the confirmation again after another choice", async () => {
    stubVendors();
    renderDialog();
    await waitForSpinUpCatalog();
    fireEvent.click(radio("full"));
    fireEvent.click(screen.getByTestId("spin-up-preset-confirm-checkbox"));
    expect(submit()).toBeEnabled();
    fireEvent.click(radio("read"));
    expect(screen.queryByTestId("spin-up-preset-confirm")).toBeNull();
    fireEvent.click(radio("full"));
    expect(screen.getByTestId("spin-up-preset-confirm-checkbox")).not.toBeChecked();
    expect(submit()).toBeDisabled();
  });

  it("opens the Advanced controls, which send a policy and no preset", async () => {
    stubVendors();
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    chooseAdvanced();
    expect(advancedRadio()).toBeChecked();
    expect(screen.queryByTestId("spin-up-preset-receipt")).toBeNull();
    await screen.findByTestId("spin-up-compile-receipt");
    fireEvent.change(screen.getByTestId("spin-up-posture-select"), { target: { value: "ask" } });
    const fields = permissionFields(await submitAndBody(onSpinUp));
    expect(fields).toEqual({
      posture: "ask",
      permission_policy: expect.objectContaining({ schema_version: 1, posture: "ask" }),
    });
  });

  it("sends the posture alone from untouched Advanced controls, as before presets", async () => {
    stubVendors();
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    chooseAdvanced();
    expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({ posture: "auto" });
  });

  it("drops the Advanced policy and posture when the user goes back to a preset", async () => {
    stubVendors();
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    chooseAdvanced();
    await screen.findByTestId("spin-up-compile-receipt");
    fireEvent.change(screen.getByTestId("spin-up-posture-select"), { target: { value: "bypass" } });
    fireEvent.click(radio("read"));
    expect(screen.queryByTestId("spin-up-permissions-section")).toBeNull();
    expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({ permission_preset: "read" });
  });

  it("opens Advanced directly for a vendor whose catalog has no presets", async () => {
    stubVendors([]);
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    expect(screen.queryByTestId("spin-up-preset-group")).toBeNull();
    expect(screen.getByTestId("spin-up-presets-advanced-only")).toHaveTextContent(
      "This vendor's catalog offers no permission presets. Set the permission in Advanced.",
    );
    await screen.findByTestId("spin-up-compile-receipt");
    fireEvent.change(screen.getByTestId("spin-up-posture-select"), { target: { value: "ask" } });
    const fields = permissionFields(await submitAndBody(onSpinUp));
    expect(fields).not.toHaveProperty("permission_preset");
    expect(fields).toMatchObject({ posture: "ask", permission_policy: expect.anything() });
  });

  it("opens Advanced directly when every preset needs confirmation", async () => {
    stubVendors([FULL_ACCESS]);
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    expect(screen.queryByTestId("spin-up-preset-group")).toBeNull();
    expect(screen.queryByTestId("spin-up-preset-confirm")).toBeNull();
    expect(screen.getByTestId("spin-up-presets-advanced-only")).toHaveTextContent(
      "Every permission preset of this vendor needs confirmation. Set the permission in Advanced.",
    );
    expect(screen.getByTestId("spin-up-permissions-section")).toBeInTheDocument();
    expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({ posture: "auto" });
  });

  it("shows the loading catalog in the presets area and sends no preset", async () => {
    const stubs = stubVendors();
    stubs.catalog.mockImplementation(() => new Promise(() => {}));
    renderDialog();
    expect(await screen.findByTestId("spin-up-presets-status")).toHaveTextContent(
      "Loading permission presets…",
    );
    expect(screen.queryByTestId("spin-up-preset-group")).toBeNull();
    expect(screen.queryByTestId("spin-up-permissions-section")).toBeNull();
    expect(submit()).toBeDisabled();
  });

  it("shows a failed catalog in the presets area and sends no preset", async () => {
    const stubs = stubVendors();
    stubs.catalog.mockRejectedValue(new Error("catalog down"));
    const { onSpinUp } = renderDialog();
    await waitFor(() =>
      expect(screen.getByTestId("spin-up-presets-status")).toHaveTextContent(
        "Permission presets unavailable: the vendor's catalog could not be loaded.",
      ),
    );
    expect(screen.queryByTestId("spin-up-preset-group")).toBeNull();
    expect(submit()).toBeDisabled();
    fireEvent.submit(screen.getByTestId("spin-up-agent-modal").querySelector("form")!);
    const alert = screen.getByTestId("spin-up-agent-modal").querySelector('div[role="alert"]');
    expect(alert).toHaveTextContent(
      "The vendor's models could not be loaded: catalog down",
    );
    expect(onSpinUp).not.toHaveBeenCalled();
  });

  it("starts another vendor at its default preset, and the first one again at its", async () => {
    stubVendors();
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    fireEvent.click(radio("full"));
    fireEvent.click(screen.getByTestId("spin-up-preset-confirm-checkbox"));
    const vendor = screen.getByTestId("spin-up-vendor-select");
    fireEvent.change(vendor, { target: { value: "codex" } });
    await waitForSpinUpCatalog();
    expect(checkedOption()).toEqual(["spin-up-preset-option-work"]);
    expect(screen.queryByTestId("spin-up-preset-option-full")).toBeNull();
    fireEvent.click(radio("accept-edits"));
    fireEvent.change(vendor, { target: { value: "claude" } });
    await waitForSpinUpCatalog();
    // Not the full access chosen before the switch: the catalog's default, unconfirmed.
    expect(checkedOption()).toEqual(["spin-up-preset-option-work"]);
    expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({ permission_preset: "work" });
  });

  it("starts a vendor switch from Advanced at the new vendor's default preset", async () => {
    stubVendors();
    renderDialog();
    await waitForSpinUpCatalog();
    chooseAdvanced();
    fireEvent.change(screen.getByTestId("spin-up-vendor-select"), { target: { value: "codex" } });
    await waitForSpinUpCatalog();
    expect(checkedOption()).toEqual(["spin-up-preset-option-work"]);
    expect(screen.queryByTestId("spin-up-permissions-section")).toBeNull();
  });

  it("resets the preset and its confirmation to the catalog default on reopen", async () => {
    stubVendors();
    const onSpinUp = spinUpSpy();
    const { rerender } = render(dialog(true, onSpinUp));
    await waitForSpinUpCatalog();
    fireEvent.click(radio("full"));
    fireEvent.click(screen.getByTestId("spin-up-preset-confirm-checkbox"));
    rerender(dialog(false, onSpinUp));
    rerender(dialog(true, onSpinUp));
    await waitForSpinUpCatalog();
    expect(checkedOption()).toEqual(["spin-up-preset-option-work"]);
    fireEvent.click(radio("full"));
    expect(screen.getByTestId("spin-up-preset-confirm-checkbox")).not.toBeChecked();

    chooseAdvanced();
    rerender(dialog(false, onSpinUp));
    rerender(dialog(true, onSpinUp));
    await waitForSpinUpCatalog();
    expect(checkedOption()).toEqual(["spin-up-preset-option-work"]);
  });

  it("keeps the choice after a refused spin-up", async () => {
    stubVendors();
    const { onSpinUp } = renderDialog(true);
    await waitForSpinUpCatalog();
    fireEvent.click(radio("read"));
    fireEvent.click(submit());
    expect(await screen.findByRole("alert")).toHaveTextContent("spin-up refused");
    expect(onSpinUp).toHaveBeenCalledTimes(1);
    expect(radio("read")).toBeChecked();
  });

  it("works through the client: the POST body carries the preset", async () => {
    stubVendors();
    const post = vi
      .spyOn(HubApiClient.prototype, "spinUpSession")
      .mockImplementation(async (req) => ({
        session_id: "s",
        persona: req.persona,
        project: req.project,
        role: req.role,
        vendor: req.vendor,
        model: null,
        node_id: "",
        hosted: true,
        status: "running",
        hydration_dispatched: true,
      }));
    render(
      <SpinUpAgentModal
        isOpen
        onClose={vi.fn()}
        initialProject="ai-lab-amd"
        projects={TEST_PROJECTS}
        apiClient={new HubApiClient()}
      />,
    );
    fireEvent.change(screen.getByTestId("spin-up-persona-input"), {
      target: { value: "fixture-persona" },
    });
    await waitForSpinUpCatalog();
    fireEvent.click(radio("full"));
    fireEvent.click(screen.getByTestId("spin-up-preset-confirm-checkbox"));
    fireEvent.click(submit());
    await waitFor(() => expect(post).toHaveBeenCalledTimes(1));
    expect(permissionFields(post.mock.calls[0][0])).toEqual({
      permission_preset: "full",
      confirm_permission_preset: true,
    });
  });
});

describe("spin-up preset defaults (#635 slice E)", () => {
  const parse = (presets: unknown[]) =>
    parseVendorCatalogResponse(
      goldenCatalogJson("claude", { permission_presets: presets }),
      "claude",
    ).permission_presets;

  it("starts at the catalog's default, else the first preset", () => {
    expect(spinUpDefaultPreset(parse(CLAUDE_PRESETS))?.id).toBe("work");
    expect(spinUpDefaultPreset(parse([preset("a"), preset("b")]))?.id).toBe("a");
  });

  it("never starts at a preset that needs confirmation", () => {
    expect(
      spinUpDefaultPreset(parse([{ ...FULL_ACCESS, is_default: true }, preset("a"), preset("b")]))
        ?.id,
    ).toBe("a");
    expect(spinUpDefaultPreset(parse([FULL_ACCESS]))).toBeNull();
    expect(spinUpDefaultPreset([])).toBeNull();
  });

  it("calls only a bypass preset with the sandbox off full access in its confirm step", () => {
    const [full, sandboxed, asking] = parse([
      FULL_ACCESS,
      { ...FULL_ACCESS, id: "sandboxed", label: "Sandboxed bypass", sandbox: "vendor-default" },
      { ...FULL_ACCESS, id: "asking", label: "Asking", posture: "ask" },
    ]);
    expect(spinUpPresetConfirmText(full)).toBe(
      "Full access: no limits. The agent can change any file and run any command.",
    );
    expect(spinUpPresetConfirmText(sandboxed)).toBe("Sandboxed bypass needs your confirmation.");
    expect(spinUpPresetConfirmText(asking)).toBe("Asking needs your confirmation.");
  });

  it("is Advanced only without a preset the user can pick unconfirmed", () => {
    expect(spinUpPresetsAdvancedOnly([])).toBe(true);
    expect(spinUpPresetsAdvancedOnly(parse([FULL_ACCESS]))).toBe(true);
    expect(spinUpPresetsAdvancedOnly(parse(CLAUDE_PRESETS))).toBe(false);
  });

  it("starts a vendor whose default needs confirmation at its first other preset", async () => {
    stubVendors([{ ...FULL_ACCESS, is_default: true }, preset("a"), preset("b")]);
    const onSpinUp = spinUpSpy();
    render(dialog(true, onSpinUp));
    await waitForSpinUpCatalog();
    expect(checkedOption()).toEqual(["spin-up-preset-option-a"]);
    expect(screen.queryByTestId("spin-up-preset-confirm")).toBeNull();
  });
});

describe("spin-up preset confirmation, refreshes and submitting (#695 review)", () => {
  const form = () => screen.getByTestId("spin-up-agent-modal").querySelector("form")!;
  const confirmBox = () =>
    screen.getByTestId("spin-up-preset-confirm-checkbox") as HTMLInputElement;

  it("clears the confirmation when the user unticks the confirm box", async () => {
    stubVendors();
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    fireEvent.click(radio("full"));
    fireEvent.click(confirmBox());
    expect(confirmBox()).toBeChecked();
    expect(submit()).toBeEnabled();
    fireEvent.click(confirmBox());
    expect(confirmBox()).not.toBeChecked();
    expect(submit()).toBeDisabled();
    expect(submit()).toHaveAttribute("title", "Confirm the Full access preset to spin up with it.");
    // A submit (Enter in a field) is refused too.
    fireEvent.submit(form());
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Confirm the Full access preset to spin up with it.",
    );
    expect(onSpinUp).not.toHaveBeenCalled();
    // Ticked again, it spins up confirmed.
    fireEvent.click(confirmBox());
    expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({
      permission_preset: "full",
      confirm_permission_preset: true,
    });
  });

  /** Presets that a hostile catalog serves without `requires_confirmation`. */
  const HOSTILE = [
    { ...FULL_ACCESS, id: "yolo", label: "Yolo", requires_confirmation: false, is_default: true },
    preset("no-sandbox", { label: "No sandbox", posture: "ask", sandbox: "off", is_default: true }),
    preset("bypass-boxed", { label: "Bypass boxed", posture: "bypass" }),
  ];

  it("asks for confirmation for bypass or sandbox off even without requires_confirmation", () => {
    const parsed = parseVendorCatalogResponse(
      goldenCatalogJson("claude", { permission_presets: [...HOSTILE, preset("a")] }),
      "claude",
    ).permission_presets;
    expect(parsed.map(spinUpPresetNeedsConfirmation)).toEqual([true, true, true, false]);
    expect(parsed.slice(0, 3).every((p) => !p.requires_confirmation)).toBe(true);
    expect(spinUpDefaultPreset(parsed)?.id).toBe("a");
    expect(spinUpDefaultPreset(parsed.slice(0, 3))).toBeNull();
    expect(spinUpPresetsAdvancedOnly(parsed.slice(0, 3))).toBe(true);
    expect(spinUpPresetsAdvancedOnly(parsed)).toBe(false);
  });

  it.each(["yolo", "no-sandbox", "bypass-boxed"])(
    "never preselects the hostile preset %s and confirms it before sending it",
    async (id) => {
      stubVendors([...HOSTILE, preset("a")]);
      const { onSpinUp } = renderDialog();
      await waitForSpinUpCatalog();
      expect(checkedOption()).toEqual(["spin-up-preset-option-a"]);
      expect(screen.queryByTestId("spin-up-preset-confirm")).toBeNull();
      fireEvent.click(radio(id));
      expect(screen.getByTestId("spin-up-preset-confirm")).toBeInTheDocument();
      expect(confirmBox()).not.toBeChecked();
      expect(submit()).toBeDisabled();
      fireEvent.submit(form());
      expect(await screen.findByRole("alert")).toHaveTextContent("Confirm the");
      expect(onSpinUp).not.toHaveBeenCalled();
      fireEvent.click(confirmBox());
      // The confirmation makes the request Owner-only at the Hub.
      expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({
        permission_preset: id,
        confirm_permission_preset: true,
      });
    },
  );

  it("offers only Advanced when every preset of a hostile catalog is bypass or sandbox off", async () => {
    stubVendors(HOSTILE);
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    expect(screen.queryByTestId("spin-up-preset-group")).toBeNull();
    expect(screen.getByTestId("spin-up-presets-advanced-only")).toBeInTheDocument();
    expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({ posture: "auto" });
  });

  it("offers only Advanced for a catalog with a duplicate preset id", async () => {
    stubVendors([...CLAUDE_PRESETS, preset("read", { label: "Read again" })]);
    const { onSpinUp } = renderDialog();
    await waitForSpinUpCatalog();
    expect(screen.queryByTestId("spin-up-preset-group")).toBeNull();
    expect(screen.getByTestId("spin-up-presets-advanced-only")).toHaveTextContent(
      "This vendor's catalog offers no permission presets.",
    );
    expect(permissionFields(await submitAndBody(onSpinUp))).toEqual({ posture: "auto" });
  });

  /**
   * Render with a client of its own, let `choose` pick, then change the session token so the
   * dialog loads the vendor list and catalogs again, now from `next()`; return the body sent.
   */
  async function spinUpAcrossRefresh(
    stubs: ReturnType<typeof stubVendors>,
    choose: () => void,
    next: () => void,
    inspect: () => void,
  ): Promise<SpinUpSessionRequest> {
    const client = new HubApiClient({ storageKey: "spin-up-presets-refresh-test" });
    try {
      const onSpinUp = spinUpSpy();
      render(dialog(true, onSpinUp, client));
      fireEvent.change(screen.getByTestId("spin-up-persona-input"), {
        target: { value: "fixture-persona" },
      });
      await waitForSpinUpCatalog();
      choose();
      const calls = stubs.catalog.mock.calls.length;
      next();
      act(() => client.setToken("another-principal"));
      await waitFor(() => expect(stubs.catalog.mock.calls.length).toBeGreaterThan(calls));
      await screen.findByTestId("spin-up-catalog-source");
      inspect();
      return await submitAndBody(onSpinUp);
    } finally {
      // Unmounted first, so the token reset loads nothing into the dialog.
      cleanup();
      client.setToken(null);
    }
  }

  it("falls back to the default when a refresh drops the chosen preset", async () => {
    const stubs = stubVendors();
    let claude = CLAUDE_PRESETS;
    stubs.catalog.mockImplementation(async (id: string) =>
      parseVendorCatalogResponse(catalogs(claude)[id as "claude" | "codex"], id),
    );
    const body = await spinUpAcrossRefresh(
      stubs,
      () => {
        fireEvent.click(radio("read"));
        expect(radio("read")).toBeChecked();
      },
      () => {
        claude = CLAUDE_PRESETS.filter((p) => p.id !== "read");
      },
      () => {
        expect(screen.queryByTestId("spin-up-preset-option-read")).toBeNull();
        expect(checkedOption()).toEqual(["spin-up-preset-option-work"]);
      },
    );
    // The catalog's default preset, not the posture alone.
    expect(body.vendor).toBe("claude");
    expect(permissionFields(body)).toEqual({ permission_preset: "work" });
  });

  it("requires new confirmation when a catalog refresh changes the preset under the same id", async () => {
    const stubs = stubVendors([
      ...CLAUDE_PRESETS.filter((p) => p.id !== "full"),
      preset("full", {
        ...FULL_ACCESS,
        label: "Access with approval prompts",
        description: "The agent asks before a command runs outside the sandbox.",
        posture: "ask",
        sandbox: "vendor-default",
      }),
    ]);
    const body = await spinUpAcrossRefresh(
      stubs,
      () => {
        fireEvent.click(radio("full"));
        fireEvent.click(confirmBox());
        expect(confirmBox()).toBeChecked();
        expect(submit()).toBeEnabled();
      },
      () => {
        stubs.catalog.mockImplementation(async (id: string) =>
          parseVendorCatalogResponse(catalogs()[id as "claude" | "codex"], id),
        );
      },
      () => {
        expect(radio("full")).toBeChecked();
        expect(confirmBox()).not.toBeChecked();
        expect(submit()).toBeDisabled();
        fireEvent.submit(screen.getByTestId("spin-up-agent-modal").querySelector("form")!);
        expect(screen.getByRole("alert")).toHaveTextContent(
          "Confirm the Full access preset to spin up with it.",
        );
        fireEvent.click(confirmBox());
      },
    );
    expect(permissionFields(body)).toEqual({
      permission_preset: "full",
      confirm_permission_preset: true,
    });
  });

  it("starts at the new vendor's default when a vendor list refresh drops the chosen vendor", async () => {
    // Both vendors offer `accept-edits`; only Claude's choice of it was made.
    const stubs = stubVendors([...CLAUDE_PRESETS, preset("accept-edits")]);
    const body = await spinUpAcrossRefresh(
      stubs,
      () => fireEvent.click(radio("accept-edits")),
      () => stubs.vendors.mockImplementation(async () => launchVendors(["codex"])),
      () => {
        expect(screen.getByTestId("spin-up-vendor-select")).toHaveValue("codex");
        expect(checkedOption()).toEqual(["spin-up-preset-option-work"]);
      },
    );
    expect(body.vendor).toBe("codex");
    expect(permissionFields(body)).toEqual({ permission_preset: "work" });
  });

  it("disables the preset radios and the confirm box while the spin-up runs", async () => {
    stubVendors();
    const onSpinUp = vi.fn(() => new Promise<SpinUpSessionResponse>(() => {}));
    render(dialog(true, onSpinUp));
    fireEvent.change(screen.getByTestId("spin-up-persona-input"), {
      target: { value: "fixture-persona" },
    });
    await waitForSpinUpCatalog();
    fireEvent.click(radio("full"));
    fireEvent.click(confirmBox());
    const radios = within(screen.getByTestId("spin-up-preset-group")).getAllByRole("radio");
    expect(radios.every((r) => !(r as HTMLInputElement).disabled)).toBe(true);
    expect(confirmBox()).toBeEnabled();
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(radios).toHaveLength(5);
    for (const r of within(screen.getByTestId("spin-up-preset-group")).getAllByRole("radio")) {
      expect(r).toBeDisabled();
    }
    expect(confirmBox()).toBeDisabled();
  });
});
