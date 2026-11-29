import { describe, expect, it, vi } from "vitest";
import { HubApiClient, HubApiError } from "../api/client";
import {
  MalformedVendorResponseError,
  parseVendorCatalogResponse,
  parseVendorsResponse,
} from "../api/vendors";

// Copied byte for byte from `golden_json_of_both_endpoints` in
// crates/hub/src/vendors_api_tests.rs. If the Hub's JSON changes, both tests must change.
const GOLDEN_VENDORS =
  '{"vendors":[{"capabilities":["catalog"],"colour":"violet",' +
  '"id":"lumenfall","label":"Lumenfall"}]}';
const GOLDEN_MODELS =
  '"models":[{"context_window":200000,"default_effort":"high",' +
  '"effort_required":true,"efforts":[{"id":"low","label":"Low"},' +
  '{"id":"high","label":"High"}],"id":"lumen-large","is_default":true,' +
  '"label":"Lumen Large","selectable_windows":[200000,1000000]}],' +
  '"models_source":{"max_age_ms":3153600000000,"observed_at_ms":1700000000000,' +
  '"source":"cache"},' +
  '"permission_modes":[{"is_default":false,"posture":"ask"},' +
  '{"is_default":true,"posture":"auto"}],' +
  '"permission_source":{"max_age_ms":3153600000000,' +
  '"observed_at_ms":1700000000000,"source":"live"},';
const GOLDEN_CATALOG = `{"error":null,${GOLDEN_MODELS}"stale":false,"vendor":"lumenfall"}`;
const GOLDEN_STALE_CATALOG =
  '{"error":{"kind":"transport","message":"the vendor catalog could ' +
  `not be read; the Owner can see why"},${GOLDEN_MODELS}"stale":true,` +
  '"vendor":"lumenfall"}';

function respond(status: number, body: string) {
  return new Response(body, { status, headers: { "Content-Type": "application/json" } });
}

function clientAnswering(status: number, body: string) {
  const fetchImpl = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
    respond(status, body),
  );
  const client = new HubApiClient({
    baseUrl: "http://hub.test",
    fetchImpl: fetchImpl as unknown as typeof fetch,
    storageKey: "vendor-client-test-token",
  });
  return { client, fetchImpl };
}

function catalogWith(patch: Record<string, unknown>): Record<string, unknown> {
  return { ...JSON.parse(GOLDEN_CATALOG), ...patch };
}

function modelWith(patch: Record<string, unknown>): Record<string, unknown> {
  const golden = JSON.parse(GOLDEN_CATALOG);
  return catalogWith({ models: [{ ...golden.models[0], ...patch }] });
}

describe("vendor endpoints: the Hub's golden JSON", () => {
  it("parses the vendor list exactly as the Hub writes it", async () => {
    const { client, fetchImpl } = clientAnswering(200, GOLDEN_VENDORS);
    client.setToken("tok-1");
    const vendors = await client.getVendors();
    expect(vendors).toEqual(JSON.parse(GOLDEN_VENDORS).vendors);
    const [url, init] = fetchImpl.mock.calls[0];
    expect(String(url)).toBe("http://hub.test/api/v1/vendors");
    expect(new Headers(init?.headers).get("Authorization")).toBe("Bearer tok-1");
    client.setToken(null);
  });

  it("parses the catalog exactly as the Hub writes it", async () => {
    const { client, fetchImpl } = clientAnswering(200, GOLDEN_CATALOG);
    const catalog = await client.getVendorCatalog("lumenfall");
    expect(catalog).toEqual(JSON.parse(GOLDEN_CATALOG));
    expect(String(fetchImpl.mock.calls[0][0])).toBe(
      "http://hub.test/api/v1/vendors/lumenfall/catalog",
    );
  });

  it("parses the stale catalog with a 200 adapter error object", async () => {
    const { client } = clientAnswering(200, GOLDEN_STALE_CATALOG);
    const catalog = await client.getVendorCatalog("lumenfall");
    expect(catalog).toEqual(JSON.parse(GOLDEN_STALE_CATALOG));
    expect(catalog.stale).toBe(true);
    expect(catalog.error).toEqual({
      kind: "transport",
      message: "the vendor catalog could not be read; the Owner can see why",
    });
  });
});

describe("vendor endpoints: requests and Hub errors", () => {
  it("asks for refresh=1 and encodes the trimmed vendor id", async () => {
    const { client, fetchImpl } = clientAnswering(200, GOLDEN_CATALOG);
    await client.getVendorCatalog("  quill moor ", { refresh: true });
    expect(String(fetchImpl.mock.calls[0][0])).toBe(
      "http://hub.test/api/v1/vendors/quill%20moor/catalog?refresh=1",
    );
    await client.getVendorCatalog("quillmoor", { refresh: false });
    expect(String(fetchImpl.mock.calls[1][0])).toBe(
      "http://hub.test/api/v1/vendors/quillmoor/catalog",
    );
  });

  it("rejects an empty vendor id without a request", async () => {
    const { client, fetchImpl } = clientAnswering(200, GOLDEN_CATALOG);
    await expect(client.getVendorCatalog("  ")).rejects.toThrow("A vendor id is required");
    expect(fetchImpl).not.toHaveBeenCalled();
  });

  it.each([
    [404, "unknown vendor `quillmoor`"],
    [403, "owner authority required"],
    [400, "`refresh` must be 1 or 0"],
    [500, "the built-in catalog of vendor `quillmoor` failed"],
  ])("turns a %i string error into HubApiError", async (status, message) => {
    const { client } = clientAnswering(status, JSON.stringify({ error: message }));
    const failure = client.getVendorCatalog("quillmoor", { refresh: true });
    await expect(failure).rejects.toBeInstanceOf(HubApiError);
    await expect(failure).rejects.toMatchObject({ status, message });
  });

  it("turns a non-2xx vendor list into HubApiError", async () => {
    const { client } = clientAnswering(405, JSON.stringify({ error: "vendors takes only GET" }));
    await expect(client.getVendors()).rejects.toMatchObject({
      status: 405,
      message: "vendors takes only GET",
    });
  });
});

describe("vendor endpoints: malformed answers", () => {
  it.each<[string, unknown]>([
    ["a non-object body", []],
    ["an empty body", {}],
    ["no vendors array", { vendors: "lumenfall" }],
    ["a vendor that is not an object", { vendors: [null] }],
    ["an empty vendor id", { vendors: [{ id: " ", label: "X", colour: "red", capabilities: [] }] }],
    ["a missing label", { vendors: [{ id: "quillmoor", colour: "red", capabilities: [] }] }],
    [
      "a capability that is not a string",
      { vendors: [{ id: "quillmoor", label: "Quillmoor", colour: "red", capabilities: [7] }] },
    ],
  ])("rejects a vendor list with %s", (_what, body) => {
    expect(() => parseVendorsResponse(body)).toThrow(MalformedVendorResponseError);
  });

  it.each<[string, unknown]>([
    ["a non-object body", "lumenfall"],
    ["an empty body", {}],
    ["no stale flag", catalogWith({ stale: undefined })],
    ["a string stale flag", catalogWith({ stale: "false" })],
    ["no vendor", catalogWith({ vendor: undefined })],
    ["a string error on a 200", catalogWith({ error: "boom" })],
    ["an error without a kind", catalogWith({ error: { message: "boom" } })],
    ["an error without a message", catalogWith({ error: { kind: "transport" } })],
    ["no models_source", catalogWith({ models_source: undefined })],
    ["a provenance without a source", catalogWith({ permission_source: { observed_at_ms: 1 } })],
    [
      "a string observed_at_ms",
      catalogWith({ models_source: { source: "live", observed_at_ms: "1700000000000" } }),
    ],
    ["a negative max_age_ms", catalogWith({ models_source: { source: "live", max_age_ms: -1 } })],
    ["models that are not an array", catalogWith({ models: {} })],
    ["a model without an id", modelWith({ id: undefined })],
    ["a numeric model label", modelWith({ label: 3 })],
    ["a string is_default", modelWith({ is_default: "yes" })],
    ["an effort without an id", modelWith({ efforts: [{ label: "Low" }] })],
    ["a zero context window", modelWith({ context_window: 0 })],
    ["a fractional context window", modelWith({ context_window: 1.5 })],
    ["an unsafe context window", modelWith({ context_window: 2 ** 53 })],
    ["a string selectable window", modelWith({ selectable_windows: ["200000"] })],
    ["a permission mode without a posture", catalogWith({ permission_modes: [{ is_default: true }] })],
  ])("rejects a catalog with %s", (_what, body) => {
    expect(() => parseVendorCatalogResponse(body)).toThrow(MalformedVendorResponseError);
  });

  it("names the broken field in the message", () => {
    expect(() => parseVendorCatalogResponse(modelWith({ context_window: -5 }))).toThrow(
      "Invalid vendor catalog response: `models[0].context_window` must be an integer of at least 1",
    );
  });

  it("rejects a malformed 200 through the client", async () => {
    const { client } = clientAnswering(200, JSON.stringify({ vendors: [{ id: 1 }] }));
    await expect(client.getVendors()).rejects.toBeInstanceOf(MalformedVendorResponseError);
  });

  it("reads missing optional fields with the contract's defaults", () => {
    const parsed = parseVendorCatalogResponse({
      vendor: "quillmoor",
      stale: false,
      models: [{ id: "quill-small", efforts: [{ id: "low" }] }],
      models_source: { source: "built_in" },
      permission_modes: [{ posture: "plan" }],
      permission_source: { source: "built_in", observed_at_ms: null, max_age_ms: null },
    });
    expect(parsed).toEqual({
      vendor: "quillmoor",
      stale: false,
      error: null,
      models: [
        {
          id: "quill-small",
          label: null,
          is_default: false,
          efforts: [{ id: "low", label: null }],
          default_effort: null,
          effort_required: false,
          context_window: null,
          selectable_windows: [],
        },
      ],
      models_source: { source: "built_in", observed_at_ms: null, max_age_ms: null },
      permission_modes: [{ posture: "plan", is_default: false }],
      permission_source: { source: "built_in", observed_at_ms: null, max_age_ms: null },
    });
  });
});

describe("vendor endpoints: enum values from a newer Hub", () => {
  it("maps an unknown colour to the neutral fallback and keeps unknown capabilities", () => {
    const parsed = parseVendorsResponse({
      vendors: [
        {
          id: "quillmoor",
          label: "Quillmoor",
          colour: "chartreuse",
          capabilities: ["catalog", "telemetry", "launch"],
        },
        { id: "brightwater", label: "Brightwater", colour: 12, capabilities: [] },
      ],
    });
    expect(parsed.vendors.map((v) => v.colour)).toEqual(["slate", "slate"]);
    expect(parsed.vendors[0].capabilities).toEqual(["catalog", "telemetry", "launch"]);
  });

  it("keeps every known colour token", () => {
    const tokens = ["slate", "red", "orange", "amber", "green", "teal", "cyan", "blue", "indigo", "violet", "pink"];
    const parsed = parseVendorsResponse({
      vendors: tokens.map((colour) => ({ id: colour, label: colour, colour, capabilities: [] })),
    });
    expect(parsed.vendors.map((v) => v.colour)).toEqual(tokens);
  });

  it("keeps an unknown source and error kind, and leaves out an unknown posture", () => {
    const parsed = parseVendorCatalogResponse(
      catalogWith({
        models_source: { source: "federated", observed_at_ms: null, max_age_ms: null },
        error: { kind: "rate_limited", message: "later" },
        permission_modes: [
          { posture: "accept-edits", is_default: false },
          { posture: "yolo", is_default: true },
          { posture: "bypass", is_default: false },
        ],
      }),
    );
    expect(parsed.models_source.source).toBe("federated");
    expect(parsed.error).toEqual({ kind: "rate_limited", message: "later" });
    expect(parsed.permission_modes).toEqual([
      { posture: "accept-edits", is_default: false },
      { posture: "bypass", is_default: false },
    ]);
  });
});
