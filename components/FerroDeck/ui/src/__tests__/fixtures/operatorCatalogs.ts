import { beforeEach, vi } from "vitest";
import { HubApiClient } from "../../api/client";
import { parseVendorCatalogResponse } from "../../api/vendors";

const source = { source: "built_in", observed_at_ms: null, max_age_ms: null };
const efforts = [
  { id: "low", label: "Low" },
  { id: "medium", label: "Balanced" },
  { id: "high", label: "High" },
];

const models: Record<string, string[]> = {
  claude: ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-4-5"],
  antigravity: ["gemini-4-argon", "gemini-3.8-flash", "claude-opus-5-5", "claude-sonnet-5-5", "gpt-oss-120b"],
  codex: ["gpt-6-astra", "gpt-6-sol"],
  muse: ["muse-wonder-full-1.0", "muse-wonder-1.0", "muse-spark-1.3"],
};

export function operatorCatalog(vendor: string) {
  return parseVendorCatalogResponse({
    vendor,
    stale: false,
    models_source: source,
    permission_source: source,
    models: (models[vendor] ?? []).map((id) => ({
      id,
      efforts,
      default_effort: vendor === "antigravity" ? null : "high",
      effort_required: vendor === "antigravity",
    })),
  }, vendor);
}

export function mockOperatorCatalogs() {
  beforeEach(() => {
    vi.spyOn(HubApiClient.prototype, "getVendorCatalog").mockImplementation(async (vendor) => operatorCatalog(vendor));
  });
}

export function mockLaunchVendors() {
  mockOperatorCatalogs();
  beforeEach(() => {
    vi.spyOn(HubApiClient.prototype, "getVendors").mockResolvedValue([
      { id: "claude", label: "Claude", capabilities: ["launch"] },
      { id: "antigravity", label: "Antigravity", capabilities: ["launch"] },
      { id: "codex", label: "Codex", capabilities: ["launch"] },
      { id: "muse", label: "Muse", capabilities: ["launch"] },
    ]);
  });
}
