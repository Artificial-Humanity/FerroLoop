import { describe, expect, it, vi } from "vitest";
import { HubApiClient, HubApiError, subscribeToTokenChanges } from "../api/client";
import {
  MalformedVendorResponseError,
  canonicalVendorId,
  parseVendorCatalogResponse,
  parseVendorsResponse,
  utf8ByteLength,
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
  '"permission_presets":[{"description":"Asks before each change or command.",' +
  '"id":"ask","is_default":true,"label":"Ask before changes","posture":"ask",' +
  '"requires_confirmation":false,"rules":null,"sandbox":"vendor-default",' +
  '"unenforced_defaults":"refuse"},' +
  '{"description":null,"id":"open","is_default":false,"label":"Open",' +
  '"posture":"auto","requires_confirmation":true,"rules":"custom","sandbox":"off",' +
  '"unenforced_defaults":"acknowledge"}],' +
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

/** A Hub that answers every catalog request with the golden catalog for the id in the path. */
function echoingClient() {
  const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
    const segment = /\/vendors\/([^/]*)\/catalog/.exec(String(input))?.[1] ?? "";
    return respond(200, JSON.stringify(catalogWith({ vendor: decodeURIComponent(segment) })));
  });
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

function presetWith(patch: Record<string, unknown>): Record<string, unknown> {
  const golden = JSON.parse(GOLDEN_CATALOG);
  return catalogWith({ permission_presets: [{ ...golden.permission_presets[0], ...patch }] });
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
    const { client, fetchImpl } = echoingClient();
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

  it("sends the canonical id: Rust's trim and ASCII-only lowercase", async () => {
    const { client, fetchImpl } = echoingClient();
    const catalog = await client.getVendorCatalog("\u0085 \u00c4RGO\u3000");
    expect(String(fetchImpl.mock.calls[0][0])).toBe(
      "http://hub.test/api/v1/vendors/%C3%84rgo/catalog",
    );
    expect(catalog.vendor).toBe("\u00c4rgo");
  });

  it("rejects an answer for another vendor", async () => {
    const { client } = clientAnswering(200, JSON.stringify(catalogWith({ vendor: "brightwater" })));
    await expect(client.getVendorCatalog("quillmoor")).rejects.toThrow(
      "Invalid vendor catalog response: `vendor` must be the requested vendor `quillmoor`",
    );
  });

  it("rejects a vendor that only a Unicode lowercase would match", async () => {
    // The Hub folds only A-Z: `ÄRGO` is `Ärgo` there, never `ärgo`.
    const { client } = clientAnswering(200, JSON.stringify(catalogWith({ vendor: "\u00e4rgo" })));
    await expect(client.getVendorCatalog("\u00c4RGO")).rejects.toBeInstanceOf(
      MalformedVendorResponseError,
    );
  });

  it.each([".", "..", " .. ", "\u3000.\u0085"])(
    "rejects the dot segment %j without a request",
    async (id) => {
      const { client, fetchImpl } = clientAnswering(200, GOLDEN_CATALOG);
      await expect(client.getVendorCatalog(id)).rejects.toThrow(/is not a vendor id$/);
      await expect(client.getVendorCatalog(id, { refresh: true })).rejects.toThrow(
        /is not a vendor id$/,
      );
      expect(fetchImpl).not.toHaveBeenCalled();
    },
  );

  it("rejects an id that Rust's trim empties, without a request", async () => {
    const { client, fetchImpl } = clientAnswering(200, GOLDEN_CATALOG);
    await expect(client.getVendorCatalog("\u0085\u2028")).rejects.toThrow(
      "A vendor id is required",
    );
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
    ["presets that are not an array", catalogWith({ permission_presets: {} })],
    ["a preset that is not an object", catalogWith({ permission_presets: [null] })],
    ["a preset without an id", presetWith({ id: undefined })],
    ["a blank preset id", presetWith({ id: " " })],
    ["a preset without a label", presetWith({ label: undefined })],
    ["a blank preset label", presetWith({ label: "" })],
    ["a numeric preset description", presetWith({ description: 3 })],
    ["a preset without a posture", presetWith({ posture: undefined })],
    ["a preset without a sandbox", presetWith({ sandbox: undefined })],
    ["a numeric preset rules value", presetWith({ rules: 1 })],
    ["a blank preset rules value", presetWith({ rules: "" })],
    ["a numeric preset sandbox", presetWith({ sandbox: 1 })],
    ["a numeric unenforced_defaults", presetWith({ unenforced_defaults: 1 })],
    ["a null unenforced_defaults", presetWith({ unenforced_defaults: null })],
    ["a string requires_confirmation", presetWith({ requires_confirmation: "no" })],
    ["a string preset is_default", presetWith({ is_default: "yes" })],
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
    const withPreset = parseVendorCatalogResponse({
      ...catalogWith({}),
      permission_presets: [
        { id: "read-only", label: "Read only", posture: "plan", sandbox: "off" },
        { id: "custom", label: "Custom", posture: "plan", sandbox: "off", rules: "custom" },
      ],
    });
    expect(withPreset.permission_presets).toEqual([
      {
        id: "read-only",
        label: "Read only",
        description: null,
        posture: "plan",
        sandbox: "off",
        rules: null,
        unenforced_defaults: "refuse",
        requires_confirmation: false,
        is_default: false,
      },
      {
        id: "custom",
        label: "Custom",
        description: null,
        posture: "plan",
        sandbox: "off",
        rules: "custom",
        unenforced_defaults: "refuse",
        requires_confirmation: false,
        is_default: false,
      },
    ]);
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
      permission_presets: [],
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

describe("vendor endpoints: permission presets from a newer Hub", () => {
  it("leaves out a preset with an unknown posture, sandbox, rules or unenforced_defaults value", () => {
    const golden = JSON.parse(GOLDEN_CATALOG);
    const [ask, open] = golden.permission_presets;
    const parsed = parseVendorCatalogResponse(
      catalogWith({
        permission_presets: [
          ask,
          { ...open, id: "yolo", posture: "yolo" },
          { ...open, id: "jail", sandbox: "jail" },
          { ...open, id: "web-only", rules: "web-only" },
          { ...open, id: "ignore", unenforced_defaults: "ignore" },
          open,
        ],
      }),
    );
    expect(parsed.permission_presets.map((p) => p.id)).toEqual(["ask", "open"]);
  });

  it("reads a preset without unenforced_defaults as refuse", () => {
    const golden = JSON.parse(GOLDEN_CATALOG);
    const [ask, open] = golden.permission_presets;
    const { unenforced_defaults: _dropped, ...old } = open;
    const parsed = parseVendorCatalogResponse(catalogWith({ permission_presets: [ask, old] }));
    expect(parsed.permission_presets[1]).toEqual({ ...open, unenforced_defaults: "refuse" });
  });

  it("can leave no default preset when the default is dropped", () => {
    const golden = JSON.parse(GOLDEN_CATALOG);
    const [ask, open] = golden.permission_presets;
    const parsed = parseVendorCatalogResponse(
      catalogWith({ permission_presets: [{ ...ask, rules: "full" }, open] }),
    );
    expect(parsed.permission_presets).toEqual([open]);
    expect(parsed.permission_presets.some((p) => p.is_default)).toBe(false);
  });
});

describe("vendor ids: the Hub's canonical form", () => {
  it.each([
    ["  QuillMoor\t", "quillmoor"],
    ["\u0085quill\u2028", "quill"],
    ["\u00c4RGO", "\u00c4rgo"],
    ["\u0130STANBUL", "\u0130stanbul"],
    ["\ufeffquill", "\ufeffquill"],
    ["\u3000", ""],
  ])("canonicalVendorId(%j) is %j", (raw, canonical) => {
    expect(canonicalVendorId(raw)).toBe(canonical);
  });

  it("counts UTF-8 bytes as Rust does", () => {
    expect(utf8ByteLength("a\u00e9\u20ac\u{1f600}")).toBe(1 + 2 + 3 + 4);
  });
});

describe("vendor catalog: the contract's size limits", () => {
  const golden = JSON.parse(GOLDEN_CATALOG);
  const model = (i: number) => ({ ...golden.models[0], id: `m${i}`, is_default: false });
  const efforts = (n: number) => Array.from({ length: n }, (_, i) => ({ id: `e${i}` }));
  const windows = (n: number) => Array.from({ length: n }, (_, i) => i + 1);
  // `\u00e9` is two UTF-8 bytes, so these strings are longer in bytes than in characters.
  const bytes = (n: number) => "\u00e9".repeat(Math.floor(n / 2)) + (n % 2 ? "a" : "");
  const noDefaultEffort = { default_effort: null, effort_required: false };
  const presets = (n: number) =>
    Array.from({ length: n }, (_, i) => ({ ...golden.permission_presets[0], id: `p${i}` }));

  it.each<[string, Record<string, unknown>, Record<string, unknown>]>([
    [
      "256 models",
      catalogWith({ models: Array.from({ length: 256 }, (_, i) => model(i)) }),
      catalogWith({ models: Array.from({ length: 257 }, (_, i) => model(i)) }),
    ],
    [
      "32 efforts",
      modelWith({ ...noDefaultEffort, efforts: efforts(32) }),
      modelWith({ ...noDefaultEffort, efforts: efforts(33) }),
    ],
    [
      "32 selectable windows",
      modelWith({ selectable_windows: windows(32) }),
      modelWith({ selectable_windows: windows(33) }),
    ],
    ["a 128-byte model id", modelWith({ id: bytes(128) }), modelWith({ id: bytes(129) })],
    [
      "a 128-byte effort id",
      modelWith({ ...noDefaultEffort, efforts: [{ id: bytes(128) }] }),
      modelWith({ ...noDefaultEffort, efforts: [{ id: bytes(129) }] }),
    ],
    ["a 256-byte model label", modelWith({ label: bytes(256) }), modelWith({ label: bytes(257) })],
    [
      "a 256-byte effort label",
      modelWith({ ...noDefaultEffort, efforts: [{ id: "low", label: bytes(256) }] }),
      modelWith({ ...noDefaultEffort, efforts: [{ id: "low", label: bytes(257) }] }),
    ],
    [
      "8 permission presets",
      catalogWith({ permission_presets: presets(8) }),
      catalogWith({ permission_presets: presets(9) }),
    ],
    ["a 128-byte preset id", presetWith({ id: bytes(128) }), presetWith({ id: bytes(129) })],
    [
      "a 256-byte preset label",
      presetWith({ label: bytes(256) }),
      presetWith({ label: bytes(257) }),
    ],
    [
      "a 256-byte preset description",
      presetWith({ description: bytes(256) }),
      presetWith({ description: bytes(257) }),
    ],
  ])("accepts %s and rejects one more", (_what, atLimit, overLimit) => {
    expect(() => parseVendorCatalogResponse(atLimit)).not.toThrow();
    expect(() => parseVendorCatalogResponse(overLimit)).toThrow(MalformedVendorResponseError);
  });

  it("names the limit in the message", () => {
    expect(() => parseVendorCatalogResponse(modelWith({ id: bytes(129) }))).toThrow(
      "`models[0].id` must be at most 128 bytes long",
    );
    expect(() => parseVendorCatalogResponse(modelWith({ selectable_windows: windows(33) }))).toThrow(
      "`models[0].selectable_windows` must be an array of at most 32 items",
    );
  });
});

describe("principal key and token change notification", () => {
  let storageSeq = 0;
  const KEY_FORMAT = /^client-\d+:gen-\d+$/;

  function freshClient() {
    return new HubApiClient({
      baseUrl: "http://hub.test",
      fetchImpl: vi.fn() as unknown as typeof fetch,
      storageKey: `principal-key-test-${++storageSeq}`,
    });
  }

  it("is anonymous without a token and never contains the token", () => {
    const client = freshClient();
    expect(client.getPrincipalKey()).toBe("anonymous");
    client.setToken("secret-token-abc");
    const key = client.getPrincipalKey();
    expect(key).toMatch(KEY_FORMAT);
    expect(key).not.toContain("secret-token-abc");
    client.setToken(null);
  });

  it("gives two clients with different tokens different keys", () => {
    const a = freshClient();
    const b = freshClient();
    a.setToken("peer-token");
    b.setToken("owner-token");
    expect(a.getPrincipalKey()).not.toBe(b.getPrincipalKey());
    a.setToken(null);
    b.setToken(null);
  });

  it("gives the same client a new key after a token change", () => {
    const client = freshClient();
    client.setToken("peer-token");
    const before = client.getPrincipalKey();
    client.setToken("owner-token");
    expect(client.getPrincipalKey()).not.toBe(before);
    expect(client.getPrincipalKey()).toMatch(KEY_FORMAT);
    client.setToken(null);
  });

  it("keeps the key, and notifies no one, when the same token is set again", () => {
    const client = freshClient();
    client.setToken("peer-token");
    const before = client.getPrincipalKey();
    const listener = vi.fn();
    const unsubscribe = subscribeToTokenChanges(listener);
    client.setToken("peer-token");
    client.setToken("  peer-token  ");
    expect(client.getPrincipalKey()).toBe(before);
    expect(listener).not.toHaveBeenCalled();
    unsubscribe();
    client.setToken(null);
  });

  it("keeps no token after logout: the same token logged in again gets a new key", () => {
    // A module-level token-to-id map would hand the same token its old key back.
    const client = freshClient();
    client.setToken("peer-token");
    const first = client.getPrincipalKey();
    client.setToken(null);
    expect(client.getPrincipalKey()).toBe("anonymous");
    client.setToken("peer-token");
    const second = client.getPrincipalKey();
    expect(second).toMatch(KEY_FORMAT);
    expect(second).not.toBe(first);
    client.setToken(null);
  });

  it("follows a token another client stores or removes, from a client made while logged out", () => {
    const storageKey = `principal-key-test-${++storageSeq}`;
    const make = () =>
      new HubApiClient({
        baseUrl: "http://hub.test",
        fetchImpl: vi.fn() as unknown as typeof fetch,
        storageKey,
      });
    const a = make();
    const b = make();
    expect(b.getToken()).toBeNull();
    expect(b.getPrincipalKey()).toBe("anonymous");

    a.setToken("peer-token");
    expect(b.getToken()).toBe("peer-token");
    const loggedIn = b.getPrincipalKey();
    expect(loggedIn).toMatch(KEY_FORMAT);

    // Logout through the other client: B must not keep sending the revoked token.
    a.setToken(null);
    expect(b.getToken()).toBeNull();
    expect(b.getPrincipalKey()).toBe("anonymous");

    a.setToken("owner-token");
    expect(b.getToken()).toBe("owner-token");
    const relogged = b.getPrincipalKey();
    expect(relogged).toMatch(KEY_FORMAT);
    expect(relogged).not.toBe(loggedIn);
    a.setToken(null);
  });

  it("reads the token without side effects: each call shows what storage holds now", () => {
    const client = freshClient();
    const storageKey = `principal-key-test-${storageSeq}`;
    expect(client.getToken()).toBeNull();
    window.localStorage.setItem(storageKey, "peer-token");
    expect(client.getToken()).toBe("peer-token");
    expect(client.getToken()).toBe("peer-token");
    window.localStorage.setItem(storageKey, "  owner-token  ");
    expect(client.getToken()).toBe("owner-token");
    window.localStorage.removeItem(storageKey);
    expect(client.getToken()).toBeNull();
    window.localStorage.setItem(storageKey, "   ");
    expect(client.getToken()).toBeNull();
    window.localStorage.removeItem(storageKey);
  });

  it("keeps the key when a failed removeItem leaves the stored token in place", () => {
    const client = freshClient();
    const storageKey = `principal-key-test-${storageSeq}`;
    client.setToken("peer-token");
    const before = client.getPrincipalKey();
    const listener = vi.fn();
    const unsubscribe = subscribeToTokenChanges(listener);
    const remove = vi.spyOn(Storage.prototype, "removeItem").mockImplementation(() => {
      throw new Error("storage blocked");
    });
    try {
      expect(() => client.setToken(null)).not.toThrow();
      // As on main: the stored token is still what this client sends, so the key and the
      // listeners see no change. The key changes only when the token it sends changes.
      expect(client.getToken()).toBe("peer-token");
      expect(client.getPrincipalKey()).toBe(before);
      expect(listener).not.toHaveBeenCalled();
    } finally {
      remove.mockRestore();
      unsubscribe();
    }
    client.setToken(null);
    expect(window.localStorage.getItem(storageKey)).toBeNull();
    expect(client.getPrincipalKey()).toBe("anonymous");
  });

  it("stores the token and runs later listeners when a listener throws", () => {
    const client = freshClient();
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    const thrower = vi.fn(() => {
      throw new Error("listener failed");
    });
    const later = vi.fn();
    const offThrower = subscribeToTokenChanges(thrower);
    const offLater = subscribeToTokenChanges(later);
    try {
      expect(() => client.setToken("peer-token")).not.toThrow();
      expect(client.getToken()).toBe("peer-token");
      expect(client.getPrincipalKey()).toMatch(KEY_FORMAT);
      expect(thrower).toHaveBeenCalledTimes(1);
      expect(later).toHaveBeenCalledTimes(1);
      expect(errors).toHaveBeenCalledTimes(1);

      expect(() => client.setToken(null)).not.toThrow();
      expect(client.getToken()).toBeNull();
      expect(later).toHaveBeenCalledTimes(2);
    } finally {
      offThrower();
      offLater();
      errors.mockRestore();
      client.setToken(null);
    }
  });
});
