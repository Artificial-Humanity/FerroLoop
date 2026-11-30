// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import { parseVendorsResponse } from "../api/vendors";
import {
  NO_PERMISSION_PREVIEW,
  SPIN_UP_LAST_VENDOR_STORAGE_KEY,
  SpinUpAgentModal,
  spinUpVendorOptions,
} from "../components/SpinUpAgentModal";
import type { SpinUpSessionRequest, SpinUpSessionResponse } from "../types/api";
import { stubGoldenRuleSets } from "./fixtures/ruleSets";
import { TEST_PROJECTS } from "./fixtures/testAgents";
import {
  FIRST_LAUNCH_VENDOR,
  GOLDEN_LAUNCH_VENDORS,
  GOLDEN_STALE_CATALOG,
  goldenCatalogJson,
  goldenLaunchVendors,
  goldenModelCatalogJson,
  stubGoldenVendors,
} from "./fixtures/vendors";

beforeEach(() => {
  stubGoldenRuleSets();
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function renderDialog(fail = false) {
  const onSpinUp = vi.fn(
    async (req: SpinUpSessionRequest): Promise<SpinUpSessionResponse> => {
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
    },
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

const vendorSelect = () => screen.getByTestId("spin-up-vendor-select") as HTMLSelectElement;
const modelSelect = () => screen.getByTestId("spin-up-model-input") as HTMLSelectElement;
const effortSelect = () => screen.getByTestId("spin-up-effort-select") as HTMLSelectElement;
const windowSelect = () => screen.getByTestId("spin-up-window-select") as HTMLSelectElement;
const submit = () => screen.getByTestId("spin-up-submit-btn") as HTMLButtonElement;
const options = (select: HTMLSelectElement) =>
  Array.from(select.options).map((o) => [o.value, o.textContent]);

/** Wait until the vendor list and the selected vendor's catalog are loaded. */
async function catalogLoaded() {
  await screen.findByTestId("spin-up-catalog-source");
  await waitFor(() => expect(submit()).toBeEnabled());
}

describe("spin-up dialog from the Hub's vendor catalog (#635)", () => {
  it("offers only the vendors whose catalog says they can launch, with the Hub's labels", async () => {
    // The fixture is the Hub's golden list, parsed as the client parses it.
    expect(goldenLaunchVendors()).toEqual(JSON.parse(GOLDEN_LAUNCH_VENDORS).vendors);
    expect(spinUpVendorOptions(goldenLaunchVendors())).toEqual([
      { value: "aurelith", label: "Aurelith Code" },
      { value: "zephyrine", label: "Zephyrine CLI" },
    ]);
    // A blank label shows the id.
    const blank = parseVendorsResponse({
      vendors: [{ id: "quillfast", label: " ", colour: "teal", capabilities: ["launch"] }],
    }).vendors;
    expect(spinUpVendorOptions(blank)).toEqual([{ value: "quillfast", label: "quillfast" }]);

    stubGoldenVendors();
    renderDialog();
    await catalogLoaded();
    expect(options(vendorSelect())).toEqual([
      ["aurelith", "Aurelith Code"],
      ["zephyrine", "Zephyrine CLI"],
    ]);
    expect(vendorSelect().value).toBe(FIRST_LAUNCH_VENDOR);
    // The #72 provider selector is gone; no permission preset is shown yet (slice E).
    expect(screen.queryByTestId("spin-up-local-provider-select")).toBeNull();
    expect(screen.queryByText(/Ask before changes/)).toBeNull();
  });

  it("offers the catalog's models with the default marked, and its efforts with labels and default", async () => {
    stubGoldenVendors();
    renderDialog();
    await catalogLoaded();
    expect(options(modelSelect())).toEqual([
      ["", "Vendor default"],
      ["lumen-large", "Lumen Large (default)"],
    ]);
    expect(modelSelect().value).toBe("");
    // No model chosen: the efforts of the default model; it requires one, so no vendor default.
    expect(options(effortSelect())).toEqual([
      ["low", "Low"],
      ["high", "High (default)"],
    ]);
    expect(effortSelect().value).toBe("high");
  });

  it("shows the id of an effort without a label, and offers the vendor default when none is set", async () => {
    stubGoldenVendors({
      [FIRST_LAUNCH_VENDOR]: goldenModelCatalogJson(FIRST_LAUNCH_VENDOR, {
        efforts: [{ id: "minimal", label: "Minimal" }, { id: "xhigh" }],
        default_effort: null,
        effort_required: false,
      }),
    });
    renderDialog();
    await catalogLoaded();
    expect(options(effortSelect())).toEqual([
      ["", "Vendor default"],
      ["minimal", "Minimal"],
      ["xhigh", "xhigh"],
    ]);
    expect(effortSelect().value).toBe("");
  });

  it("hides the effort control when the model lists no efforts, and the window control without windows", async () => {
    stubGoldenVendors({
      [FIRST_LAUNCH_VENDOR]: goldenModelCatalogJson(FIRST_LAUNCH_VENDOR, {
        efforts: [],
        default_effort: null,
        effort_required: false,
        selectable_windows: [],
      }),
    });
    const onSpinUp = renderDialog();
    await catalogLoaded();
    expect(screen.queryByTestId("spin-up-effort-select")).toBeNull();
    expect(screen.queryByTestId("spin-up-window-select")).toBeNull();
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).toEqual({
      persona: "fixture-persona",
      project: "ai-lab-amd",
      role: "assistant",
      vendor: FIRST_LAUNCH_VENDOR,
      posture: "auto",
      hosted: true,
    });
  });

  it("hides the effort control when no model is chosen and the catalog marks no default model", async () => {
    stubGoldenVendors({
      [FIRST_LAUNCH_VENDOR]: goldenModelCatalogJson(FIRST_LAUNCH_VENDOR, { is_default: false }),
    });
    renderDialog();
    await catalogLoaded();
    expect(options(modelSelect())).toEqual([
      ["", "Vendor default"],
      ["lumen-large", "Lumen Large"],
    ]);
    expect(screen.queryByTestId("spin-up-effort-select")).toBeNull();
    fireEvent.change(modelSelect(), { target: { value: "lumen-large" } });
    expect(effortSelect().value).toBe("high");
  });

  it("offers the model's selectable context windows, the Hub's default first", async () => {
    stubGoldenVendors();
    renderDialog();
    await catalogLoaded();
    expect(options(windowSelect())).toEqual([
      ["", "Default"],
      ["200000", "200K tokens (model default)"],
      ["1000000", "1M tokens"],
    ]);
    expect(windowSelect().value).toBe("");
  });

  it("notes where the model list came from, and a stale catalog's error", async () => {
    const stale = JSON.parse(GOLDEN_STALE_CATALOG);
    stubGoldenVendors({
      aurelith: goldenCatalogJson("aurelith"),
      zephyrine: { ...stale, vendor: "zephyrine" },
    });
    renderDialog();
    await catalogLoaded();
    expect(screen.getByTestId("spin-up-catalog-source")).toHaveTextContent(
      /^Models: read from the vendor's cache file$/,
    );
    fireEvent.change(vendorSelect(), { target: { value: "zephyrine" } });
    await waitFor(() =>
      expect(screen.getByTestId("spin-up-catalog-source")).toHaveTextContent(
        "Models: read from the vendor's cache file · may be out of date · last read failed: " +
          "the vendor catalog could not be read; the Owner can see why",
      ),
    );
  });

  it("names a built-in and a live model list", async () => {
    const source = (s: string) => ({ source: s, observed_at_ms: null, max_age_ms: null });
    stubGoldenVendors({
      aurelith: goldenCatalogJson("aurelith", { models_source: source("built_in") }),
      zephyrine: goldenCatalogJson("zephyrine", { models_source: source("live") }),
    });
    renderDialog();
    await catalogLoaded();
    expect(screen.getByTestId("spin-up-catalog-source")).toHaveTextContent(
      /^Models: built-in list$/,
    );
    fireEvent.change(vendorSelect(), { target: { value: "zephyrine" } });
    await waitFor(() =>
      expect(screen.getByTestId("spin-up-catalog-source")).toHaveTextContent(
        /^Models: read from the vendor$/,
      ),
    );
  });

  it("sends the chosen vendor, model, effort and window exactly", async () => {
    stubGoldenVendors();
    const onSpinUp = renderDialog();
    await catalogLoaded();
    fireEvent.change(vendorSelect(), { target: { value: "zephyrine" } });
    await catalogLoaded();
    fireEvent.change(modelSelect(), { target: { value: "lumen-large" } });
    fireEvent.change(effortSelect(), { target: { value: "low" } });
    fireEvent.change(windowSelect(), { target: { value: "1000000" } });
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).toEqual({
      persona: "fixture-persona",
      project: "ai-lab-amd",
      role: "assistant",
      vendor: "zephyrine",
      model: "lumen-large",
      thinking_level: "low",
      context_window: 1000000,
      posture: "auto",
      hosted: true,
    });
  });

  it("sends the default effort with no model, and drops a model choice on a vendor change", async () => {
    stubGoldenVendors();
    const onSpinUp = renderDialog();
    await catalogLoaded();
    fireEvent.change(modelSelect(), { target: { value: "lumen-large" } });
    fireEvent.change(effortSelect(), { target: { value: "low" } });
    fireEvent.change(vendorSelect(), { target: { value: "zephyrine" } });
    await catalogLoaded();
    expect(modelSelect().value).toBe("");
    expect(effortSelect().value).toBe("high");
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).toEqual({
      persona: "fixture-persona",
      project: "ai-lab-amd",
      role: "assistant",
      vendor: "zephyrine",
      thinking_level: "high",
      posture: "auto",
      hosted: true,
    });
  });

  it("cannot spin up while the vendor list loads, and guesses no vendor", async () => {
    stubGoldenVendors().vendors.mockImplementation(() => new Promise(() => {}));
    const onSpinUp = renderDialog();
    await waitFor(() =>
      expect(screen.getByTestId("spin-up-vendor-status")).toHaveTextContent(
        "Loading vendors from the Hub…",
      ),
    );
    expect(options(vendorSelect())).toEqual([["", "Loading vendors…"]]);
    expect(vendorSelect()).toBeDisabled();
    expect(submit()).toBeDisabled();
    fireEvent.submit(screen.getByTestId("spin-up-agent-modal").querySelector("form")!);
    expect(await screen.findByText("The vendor list is still loading.")).toBeInTheDocument();
    expect(onSpinUp).not.toHaveBeenCalled();
  });

  it("cannot spin up after the vendor list fails, and spins up after a retry", async () => {
    const { vendors } = stubGoldenVendors();
    vendors.mockRejectedValueOnce(new Error("Hub unreachable"));
    const onSpinUp = renderDialog();
    const status = await screen.findByText("Vendors unavailable: Hub unreachable");
    expect(status.closest("[role=alert]")).not.toBeNull();
    expect(options(vendorSelect())).toEqual([["", "Vendors unavailable"]]);
    expect(submit()).toBeDisabled();
    fireEvent.submit(screen.getByTestId("spin-up-agent-modal").querySelector("form")!);
    expect(
      await screen.findByText("The vendor list could not be loaded: Hub unreachable"),
    ).toBeInTheDocument();
    expect(onSpinUp).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId("spin-up-vendor-retry-btn"));
    await catalogLoaded();
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).toMatchObject({ vendor: FIRST_LAUNCH_VENDOR });
  });

  it("cannot spin up when no vendor can launch", async () => {
    stubGoldenVendors().vendors.mockResolvedValue(
      goldenLaunchVendors().filter((v) => !v.capabilities.includes("launch")),
    );
    renderDialog();
    await waitFor(() =>
      expect(screen.getByTestId("spin-up-vendor-status")).toHaveTextContent(
        "The Hub offers no vendor that can launch.",
      ),
    );
    expect(options(vendorSelect())).toEqual([["", "No vendor can launch"]]);
    expect(submit()).toBeDisabled();
  });

  it("cannot spin up while the vendor's catalog loads or after it fails", async () => {
    const { catalog } = stubGoldenVendors();
    let fail!: (err: Error) => void;
    catalog.mockImplementation(
      () =>
        new Promise((_, reject) => {
          fail = reject;
        }),
    );
    const onSpinUp = renderDialog();
    await waitFor(() =>
      expect(screen.getByTestId("spin-up-vendor-status")).toHaveTextContent("Loading models…"),
    );
    expect(vendorSelect().value).toBe(FIRST_LAUNCH_VENDOR);
    expect(submit()).toBeDisabled();
    fail(new Error("catalog down"));
    const status = await screen.findByText("Models unavailable: catalog down");
    expect(status.closest("[role=alert]")).not.toBeNull();
    expect(submit()).toBeDisabled();
    fireEvent.submit(screen.getByTestId("spin-up-agent-modal").querySelector("form")!);
    expect(
      await within(screen.getByTestId("spin-up-agent-modal")).findByText(
        "The vendor's models could not be loaded: catalog down",
      ),
    ).toBeInTheDocument();
    expect(onSpinUp).not.toHaveBeenCalled();
  });

  it("reads the vendors only while the dialog is open", async () => {
    const { vendors } = stubGoldenVendors();
    const { rerender } = render(<SpinUpAgentModal isOpen={false} onClose={vi.fn()} />);
    await Promise.resolve();
    expect(vendors).not.toHaveBeenCalled();
    rerender(<SpinUpAgentModal isOpen onClose={vi.fn()} apiClient={new HubApiClient()} />);
    await waitFor(() => expect(vendors).toHaveBeenCalledTimes(1));
  });
});

describe("spin-up dialog remembers the last vendor used (#635)", () => {
  const saved = () => window.localStorage.getItem(SPIN_UP_LAST_VENDOR_STORAGE_KEY);

  it("selects the first launchable vendor when no vendor is saved", async () => {
    stubGoldenVendors();
    expect(saved()).toBeNull();
    renderDialog();
    await catalogLoaded();
    expect(vendorSelect().value).toBe(FIRST_LAUNCH_VENDOR);
  });

  it("selects the saved vendor while the Hub offers it for launch", async () => {
    stubGoldenVendors();
    window.localStorage.setItem(SPIN_UP_LAST_VENDOR_STORAGE_KEY, "zephyrine");
    const onSpinUp = renderDialog();
    await catalogLoaded();
    expect(vendorSelect().value).toBe("zephyrine");
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).toMatchObject({ vendor: "zephyrine" });
  });

  it.each([
    ["a vendor that cannot launch", "lumenfall"],
    ["a vendor the Hub does not list", "retired-vendor"],
  ])("selects the first launchable vendor when the saved one is %s", async (_, savedVendor) => {
    stubGoldenVendors();
    window.localStorage.setItem(SPIN_UP_LAST_VENDOR_STORAGE_KEY, savedVendor);
    renderDialog();
    await catalogLoaded();
    expect(vendorSelect().value).toBe(FIRST_LAUNCH_VENDOR);
  });

  it("works when browser storage throws: first launchable vendor, spin-up still succeeds", async () => {
    stubGoldenVendors();
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("storage disabled");
    });
    const setItem = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("storage disabled");
    });
    const onClose = vi.fn();
    const onSpinUp = vi.fn(async (req: SpinUpSessionRequest) => ({
      session_id: "fixture",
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
        onClose={onClose}
        initialProject="ai-lab-amd"
        projects={TEST_PROJECTS}
        onSpinUp={onSpinUp}
      />,
    );
    fireEvent.change(screen.getByTestId("spin-up-persona-input"), {
      target: { value: "fixture-persona" },
    });
    await catalogLoaded();
    expect(vendorSelect().value).toBe(FIRST_LAUNCH_VENDOR);
    fireEvent.click(submit());
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(setItem).toHaveBeenCalledWith(SPIN_UP_LAST_VENDOR_STORAGE_KEY, FIRST_LAUNCH_VENDOR);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("saves the vendor on a successful spin-up only, not on a select change or a failed spin-up", async () => {
    stubGoldenVendors();
    const failing = renderDialog(true);
    await catalogLoaded();
    fireEvent.change(vendorSelect(), { target: { value: "zephyrine" } });
    await catalogLoaded();
    expect(saved()).toBeNull();
    fireEvent.click(submit());
    expect(await screen.findByText("spin-up refused")).toBeInTheDocument();
    expect(failing).toHaveBeenCalledTimes(1);
    expect(saved()).toBeNull();
    cleanup();

    renderDialog();
    await catalogLoaded();
    fireEvent.change(vendorSelect(), { target: { value: "zephyrine" } });
    await catalogLoaded();
    fireEvent.click(submit());
    await waitFor(() => expect(saved()).toBe("zephyrine"));
  });
});

describe("spin-up error stays until the user acts (#635)", () => {
  /** Let React flush the effects that follow the failed spin-up's render. */
  const settle = () => new Promise((resolve) => setTimeout(resolve, 50));

  it("keeps a refused spin-up's error until the user changes the vendor", async () => {
    stubGoldenVendors();
    renderDialog(true);
    await catalogLoaded();
    fireEvent.click(submit());
    expect(await screen.findByRole("alert")).toHaveTextContent("spin-up refused");
    await settle();
    expect(screen.getByRole("alert")).toHaveTextContent("spin-up refused");
    expect(submit()).toBeEnabled();

    fireEvent.change(vendorSelect(), { target: { value: "zephyrine" } });
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("clears the error on a retry and on reopening the dialog", async () => {
    stubGoldenVendors();
    let finishRetry: (res: SpinUpSessionResponse) => void = () => {};
    const onSpinUp = vi
      .fn<(req: SpinUpSessionRequest) => Promise<SpinUpSessionResponse>>()
      .mockRejectedValueOnce(new Error("spin-up refused"))
      .mockImplementationOnce(
        () => new Promise<SpinUpSessionResponse>((resolve) => (finishRetry = resolve)),
      )
      .mockRejectedValueOnce(new Error("spin-up refused again"));
    const onClose = vi.fn();
    const dialog = (isOpen: boolean) => (
      <SpinUpAgentModal
        isOpen={isOpen}
        onClose={onClose}
        initialProject="ai-lab-amd"
        projects={TEST_PROJECTS}
        onSpinUp={onSpinUp}
      />
    );
    const { rerender } = render(dialog(true));
    const typePersona = () =>
      fireEvent.change(screen.getByTestId("spin-up-persona-input"), {
        target: { value: "fixture-persona" },
      });
    typePersona();
    await catalogLoaded();

    fireEvent.click(submit());
    expect(await screen.findByRole("alert")).toHaveTextContent("spin-up refused");
    await settle();
    expect(screen.getByRole("alert")).toHaveTextContent("spin-up refused");

    // Retry: the old error goes as the new spin-up starts.
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(2));
    expect(screen.queryByRole("alert")).toBeNull();
    finishRetry({
      session_id: "fixture",
      persona: "fixture-persona",
      project: "ai-lab-amd",
      role: "engineer",
      vendor: FIRST_LAUNCH_VENDOR,
      model: null,
      node_id: "",
      hosted: true,
      status: "running",
      hydration_dispatched: true,
    });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));

    // A third, refused spin-up; closing and reopening the dialog clears its error.
    typePersona();
    await catalogLoaded();
    fireEvent.click(submit());
    expect(await screen.findByRole("alert")).toHaveTextContent("spin-up refused again");
    await settle();
    expect(screen.getByRole("alert")).toHaveTextContent("spin-up refused again");
    rerender(dialog(false));
    rerender(dialog(true));
    expect(screen.queryByRole("alert")).toBeNull();
  });
});

describe("spin-up effort sends nothing unless chosen or required (#635)", () => {
  // A model like Codex's: a catalog default effort, but the vendor does not require one.
  const optional = () =>
    stubGoldenVendors({
      [FIRST_LAUNCH_VENDOR]: goldenModelCatalogJson(FIRST_LAUNCH_VENDOR, {
        default_effort: "high",
        effort_required: false,
      }),
    });

  it("starts an optional effort at the vendor default, naming the catalog default, and sends none", async () => {
    optional();
    const onSpinUp = renderDialog();
    await catalogLoaded();
    expect(options(effortSelect())).toEqual([
      ["", "Vendor default (catalog: High)"],
      ["low", "Low"],
      ["high", "High"],
    ]);
    expect(effortSelect().value).toBe("");
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).not.toHaveProperty("thinking_level");
  });

  it("sends an optional effort the user picks, even the catalog default", async () => {
    optional();
    const onSpinUp = renderDialog();
    await catalogLoaded();
    fireEvent.change(effortSelect(), { target: { value: "high" } });
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).toMatchObject({ thinking_level: "high" });
  });

  it("sends a required effort's default unchanged, with no vendor-default option", async () => {
    stubGoldenVendors();
    const onSpinUp = renderDialog();
    await catalogLoaded();
    expect(options(effortSelect()).map(([value]) => value)).toEqual(["low", "high"]);
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).toMatchObject({ thinking_level: "high" });
  });
});

describe("spin-up permission preview for a vendor it does not know (#635)", () => {
  it("shows a neutral note and sends the posture without a policy", async () => {
    // The golden vendors can launch, but the permission preview knows neither of them.
    stubGoldenVendors();
    const onSpinUp = renderDialog();
    await catalogLoaded();
    expect(await screen.findByTestId("spin-up-no-permission-preview")).toHaveTextContent(
      `${NO_PERMISSION_PREVIEW} Spin-up sends the posture only.`,
    );
    expect(screen.queryByTestId("spin-up-compile-receipt")).toBeNull();
    expect(screen.queryByText(/Muse/)).toBeNull();
    expect(screen.getByTestId("spin-up-permission-vendor-preview")).toHaveTextContent(
      NO_PERMISSION_PREVIEW,
    );
    const posture = screen.getByTestId("spin-up-posture-select") as HTMLSelectElement;
    fireEvent.change(posture, { target: { value: "ask" } });
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).toMatchObject({ posture: "ask" });
    expect(onSpinUp.mock.calls[0][0]).not.toHaveProperty("permission_policy");
  });

  it("offers bypass once the rule sets are ready and sends it as the plain posture", async () => {
    // The Hub gates a plain `posture: bypass` on Owner authority (#688).
    stubGoldenVendors();
    const onSpinUp = renderDialog();
    await catalogLoaded();
    await screen.findByTestId("spin-up-no-permission-preview");
    const posture = screen.getByTestId("spin-up-posture-select") as HTMLSelectElement;
    expect(Array.from(posture.options).find((o) => o.value === "bypass")).toBeEnabled();
    fireEvent.change(posture, { target: { value: "bypass" } });
    expect(posture).toHaveValue("bypass");
    fireEvent.click(submit());
    await waitFor(() => expect(onSpinUp).toHaveBeenCalledTimes(1));
    expect(onSpinUp.mock.calls[0][0]).toMatchObject({ posture: "bypass" });
    expect(onSpinUp.mock.calls[0][0]).not.toHaveProperty("permission_policy");
  });
});

describe("spin-up context window note (#635)", () => {
  it("says the window is recorded but not applied at launch", async () => {
    stubGoldenVendors();
    renderDialog();
    await catalogLoaded();
    expect(screen.getByTestId("spin-up-window-note")).toHaveTextContent(
      "Recorded; not applied at launch yet.",
    );
  });
});
