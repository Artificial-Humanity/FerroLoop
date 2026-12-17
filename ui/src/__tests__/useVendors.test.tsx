import { StrictMode, type ReactNode } from "react";
import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import {
  VENDOR_CATALOG_TTL_MS,
  clearVendorCaches,
  useVendorCatalog,
  useVendors,
  vendorCacheSize,
} from "../hooks/useVendors";

const NOW = 1_800_000_000_000;

function catalog(overrides: Record<string, unknown> = {}) {
  return {
    vendor: "quillmoor",
    stale: false,
    error: null,
    models: [
      {
        id: "quill-medium",
        label: "Quill Medium",
        is_default: true,
        efforts: [{ id: "low", label: "Low" }],
        default_effort: "low",
        effort_required: false,
        context_window: 100000,
        selectable_windows: [],
      },
    ],
    models_source: { source: "live", observed_at_ms: NOW, max_age_ms: null },
    permission_modes: [{ posture: "auto", is_default: true }],
    permission_source: { source: "built_in", observed_at_ms: null, max_age_ms: null },
    ...overrides,
  };
}

type Route = (url: string, authorization: string | null) => { status: number; body: unknown };

let clientCount = 0;

function hub(route: Route, options: { baseUrl?: string; token?: string } = {}) {
  const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const { status, body } = route(String(input), new Headers(init?.headers).get("Authorization"));
    return new Response(JSON.stringify(body), {
      status,
      headers: { "Content-Type": "application/json" },
    });
  });
  const client = new HubApiClient({
    baseUrl: options.baseUrl,
    fetchImpl: fetchImpl as unknown as typeof fetch,
    storageKey: `vendor-hook-test-${++clientCount}`,
  });
  if (options.token) client.setToken(options.token);
  const urls = () => fetchImpl.mock.calls.map(([input]) => String(input));
  const auths = () =>
    fetchImpl.mock.calls.map(([, init]) => new Headers(init?.headers).get("Authorization"));
  return { client, fetchImpl, urls, auths };
}

/** The catalog the Hub would show each principal; the Peer's is redacted. */
function catalogFor(authorization: string | null) {
  return source(authorization === "Bearer owner-token" ? "owner-view" : "peer-view");
}

function vendorsFor(authorization: string | null) {
  const label = authorization === "Bearer owner-token" ? "Owner view" : "Peer view";
  return { vendors: [{ id: "quillmoor", label, colour: "teal", capabilities: [] }] };
}

const viewOf = (token: string) => (token === "owner-token" ? "owner-view" : "peer-view");

interface Pending {
  url: string;
  respond: (status: number, body: unknown) => Promise<void>;
}

/** A Hub whose answers the test sends by hand, in any order. */
function deferredHub() {
  const pending: Pending[] = [];
  const fetchImpl = vi.fn(
    (input: RequestInfo | URL) =>
      new Promise<Response>((resolve) => {
        const url = String(input);
        pending.push({
          url,
          respond: async (status, body) => {
            await act(async () => {
              resolve(
                new Response(JSON.stringify(body), {
                  status,
                  headers: { "Content-Type": "application/json" },
                }),
              );
            });
          },
        });
      }),
  );
  const client = new HubApiClient({ fetchImpl: fetchImpl as unknown as typeof fetch });
  /** The one pending request whose URL matches; it is removed from the list. */
  const take = (match: (url: string) => boolean): Pending => {
    const found = pending.filter((p) => match(p.url));
    expect(found.map((p) => p.url)).toHaveLength(1);
    pending.splice(pending.indexOf(found[0]), 1);
    return found[0];
  };
  return { client, fetchImpl, pending, take };
}

const isRefresh = (url: string) => url.includes("refresh=1");
const isPlain = (url: string) => !url.includes("refresh=1");

function source(source: string) {
  return catalog({ models_source: { source, observed_at_ms: NOW, max_age_ms: null } });
}

let now = NOW;

beforeEach(() => {
  clearVendorCaches();
  now = NOW;
  vi.spyOn(Date, "now").mockImplementation(() => now);
});

afterEach(() => {
  vi.restoreAllMocks();
  window.localStorage.clear();
});

/**
 * Load `body` once at NOW, then open the hook again `ms` later. Returns how many requests the
 * Hub got: 1 when the answer was still fresh, 2 when it had expired.
 */
async function catalogRequestsAfter(body: unknown, ms: number): Promise<number> {
  clearVendorCaches();
  now = NOW;
  const { client, fetchImpl } = hub(() => ({ status: 200, body }));
  const first = renderHook(() => useVendorCatalog("quillmoor", client));
  await waitFor(() => expect(first.result.current.catalog).not.toBeNull());
  first.unmount();
  now = NOW + ms;
  const second = renderHook(() => useVendorCatalog("quillmoor", client));
  await waitFor(() => expect(second.result.current.loading).toBe(false));
  expect(second.result.current.catalog).not.toBeNull();
  second.unmount();
  return fetchImpl.mock.calls.length;
}

async function listRequestsAfter(ms: number): Promise<number> {
  clearVendorCaches();
  now = NOW;
  const { client, fetchImpl } = hub((_, auth) => ({ status: 200, body: vendorsFor(auth) }));
  const first = renderHook(() => useVendors(client));
  await waitFor(() => expect(first.result.current.vendors).toHaveLength(1));
  first.unmount();
  now = NOW + ms;
  const second = renderHook(() => useVendors(client));
  await waitFor(() => expect(second.result.current.loading).toBe(false));
  second.unmount();
  return fetchImpl.mock.calls.length;
}

describe("cache times (the documented numbers)", () => {
  const expiredProvenance = {
    source: "cache",
    observed_at_ms: NOW - 100_000,
    max_age_ms: 1_000,
  };
  it.each<[string, number, unknown]>([
    ["a fresh catalog", 60_000, catalog()],
    ["a stale catalog", 5_000, catalog({ stale: true })],
    [
      "a catalog with an error and stale: false",
      5_000,
      catalog({ stale: false, error: { kind: "transport", message: "down" } }),
    ],
    [
      "a catalog whose provenance has already expired",
      5_000,
      catalog({ permission_source: expiredProvenance }),
    ],
    [
      "a catalog whose provenance expires in 20 s",
      20_000,
      catalog({ models_source: { source: "cache", observed_at_ms: NOW, max_age_ms: 20_000 } }),
    ],
  ])("keeps %s for exactly %i ms", async (_what, ttl, body) => {
    expect(await catalogRequestsAfter(body, ttl - 1)).toBe(1);
    expect(await catalogRequestsAfter(body, ttl)).toBe(2);
  });

  it("keeps the vendor list for exactly 300_000 ms", async () => {
    expect(await listRequestsAfter(299_999)).toBe(1);
    expect(await listRequestsAfter(300_000)).toBe(2);
  });
});

describe("cache identity", () => {
  it.each([
    ["peer-token", "owner-token"],
    ["owner-token", "peer-token"],
  ])("refetches a mounted catalog when the token goes from %s to %s", async (from, to) => {
    const { client, fetchImpl, auths } = hub((_, auth) => ({ status: 200, body: catalogFor(auth) }), {
      token: from,
    });
    const { result } = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(result.current.catalog?.models_source.source).toBe(viewOf(from)));

    act(() => client.setToken(to));
    // The old principal's catalog is never shown to the new one.
    expect(result.current.catalog?.models_source.source).not.toBe(viewOf(from));
    await waitFor(() => expect(result.current.catalog?.models_source.source).toBe(viewOf(to)));
    expect(fetchImpl).toHaveBeenCalledTimes(2);
    expect(auths()).toEqual([`Bearer ${from}`, `Bearer ${to}`]);

    // A dialog opened after the change reads the new principal's answer from the cache.
    const reopened = renderHook(() => useVendorCatalog("quillmoor", client));
    expect(reopened.result.current.catalog?.models_source.source).toBe(viewOf(to));
    expect(fetchImpl).toHaveBeenCalledTimes(2);
  });

  it.each([
    ["peer-token", "owner-token"],
    ["owner-token", "peer-token"],
  ])("refetches a mounted vendor list when the token goes from %s to %s", async (from, to) => {
    const { client, fetchImpl, auths } = hub((_, auth) => ({ status: 200, body: vendorsFor(auth) }), {
      token: from,
    });
    const label = (token: string) => (token === "owner-token" ? "Owner view" : "Peer view");
    const { result } = renderHook(() => useVendors(client));
    await waitFor(() => expect(result.current.vendors[0]?.label).toBe(label(from)));

    act(() => client.setToken(to));
    expect(result.current.vendors[0]?.label).not.toBe(label(from));
    await waitFor(() => expect(result.current.vendors[0]?.label).toBe(label(to)));
    expect(fetchImpl).toHaveBeenCalledTimes(2);
    expect(auths()).toEqual([`Bearer ${from}`, `Bearer ${to}`]);
  });

  it("drops the old principal's cached answers on a token change, and not on a same-token set", async () => {
    const { client } = hub((_, auth) => ({ status: 200, body: catalogFor(auth) }), {
      token: "peer-token",
    });
    const first = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(first.result.current.catalog).not.toBeNull());
    first.unmount();
    client.setToken("peer-token");
    expect(vendorCacheSize().catalogs).toBe(1);
    client.setToken("owner-token");
    expect(vendorCacheSize().catalogs).toBe(0);
  });

  it("refetches with its own default client after another client logs in, out and in again", async () => {
    const label = (auth: string | null) =>
      auth === "Bearer owner-token"
        ? "Owner view"
        : auth === "Bearer peer-token"
          ? "Peer view"
          : "Anonymous view";
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      const auth = new Headers(init?.headers).get("Authorization");
      const vendors = [{ id: "quillmoor", label: label(auth), colour: "teal", capabilities: [] }];
      return new Response(JSON.stringify({ vendors }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });
    const auths = () =>
      fetchSpy.mock.calls.map(([, init]) => new Headers(init?.headers).get("Authorization"));
    // The hook makes its own client while logged out; the login page uses another one. Both use
    // the default storage key.
    const { result } = renderHook(() => useVendors());
    await waitFor(() => expect(result.current.vendors[0]?.label).toBe("Anonymous view"));
    const other = new HubApiClient({ fetchImpl: vi.fn() as unknown as typeof fetch });

    act(() => other.setToken("owner-token"));
    await waitFor(() => expect(result.current.vendors[0]?.label).toBe("Owner view"));

    act(() => other.setToken(null));
    await waitFor(() => expect(result.current.vendors[0]?.label).toBe("Anonymous view"));

    act(() => other.setToken("peer-token"));
    await waitFor(() => expect(result.current.vendors[0]?.label).toBe("Peer view"));
    expect(auths()).toEqual([null, "Bearer owner-token", null, "Bearer peer-token"]);
    act(() => other.setToken(null));
    await waitFor(() => expect(result.current.vendors[0]?.label).toBe("Anonymous view"));
  });

  it("does not share answers between two clients with different tokens", async () => {
    const peer = hub((_, auth) => ({ status: 200, body: catalogFor(auth) }), { token: "peer-token" });
    const owner = hub((_, auth) => ({ status: 200, body: catalogFor(auth) }), {
      token: "owner-token",
    });
    const a = renderHook(() => useVendorCatalog("quillmoor", peer.client));
    await waitFor(() => expect(a.result.current.catalog?.models_source.source).toBe("peer-view"));
    const b = renderHook(() => useVendorCatalog("quillmoor", owner.client));
    expect(b.result.current.catalog).toBeNull();
    await waitFor(() => expect(b.result.current.catalog?.models_source.source).toBe("owner-view"));
    expect(owner.fetchImpl).toHaveBeenCalledTimes(1);
  });

  it("does not share answers between two Hubs (list and catalog)", async () => {
    const route: Route = (url, auth) => ({
      status: 200,
      body: url.endsWith("/vendors") ? vendorsFor(auth) : catalog(),
    });
    const a = hub(route, { baseUrl: "http://hub-a.test" });
    const b = hub(route, { baseUrl: "http://hub-b.test" });
    for (const h of [a, b]) {
      const list = renderHook(() => useVendors(h.client));
      const cat = renderHook(() => useVendorCatalog("quillmoor", h.client));
      await waitFor(() => expect(list.result.current.loading).toBe(false));
      await waitFor(() => expect(cat.result.current.loading).toBe(false));
    }
    expect(a.urls()).toEqual([
      "http://hub-a.test/api/v1/vendors",
      "http://hub-a.test/api/v1/vendors/quillmoor/catalog",
    ]);
    expect(b.urls()).toEqual([
      "http://hub-b.test/api/v1/vendors",
      "http://hub-b.test/api/v1/vendors/quillmoor/catalog",
    ]);
  });

  it("does not share a cookie catalog across clients at the same Hub", async () => {
    const baseUrl = "http://hub-cookies.test";
    const old = hub(() => ({ status: 200, body: source("owner-view") }), { baseUrl });
    const replacement = hub(() => ({ status: 200, body: source("peer-view") }), { baseUrl });
    const { result, rerender } = renderHook(({ client }) => useVendorCatalog("quillmoor", client), {
      initialProps: { client: old.client },
    });
    await waitFor(() => expect(result.current.catalog?.models_source.source).toBe("owner-view"));
    rerender({ client: replacement.client });
    expect(result.current.catalog).toBeNull();
    await waitFor(() => expect(result.current.catalog?.models_source.source).toBe("peer-view"));
    expect(replacement.auths()).toEqual([null]);
  });

  it("shares the canonical entry with a padded, mixed-case id", async () => {
    const { client, fetchImpl } = hub(() => ({ status: 200, body: catalog() }));
    const first = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(first.result.current.catalog).not.toBeNull());
    const second = renderHook(() => useVendorCatalog(" \tQuillMOOR\u3000", client));
    expect(second.result.current.loading).toBe(false);
    expect(second.result.current.catalog?.vendor).toBe("quillmoor");
    expect(fetchImpl).toHaveBeenCalledTimes(1);
  });

  it("does not fold non-ASCII letters into one entry", async () => {
    const { client, urls } = hub((url) => ({
      status: 200,
      body: catalog({ vendor: decodeURIComponent(url.split("/")[4]) }),
    }));
    const upper = renderHook(() => useVendorCatalog("\u00c4RGO", client));
    await waitFor(() => expect(upper.result.current.catalog?.vendor).toBe("\u00c4rgo"));
    const lower = renderHook(() => useVendorCatalog("\u00e4rgo", client));
    await waitFor(() => expect(lower.result.current.catalog?.vendor).toBe("\u00e4rgo"));
    expect(urls()).toEqual([
      "/api/v1/vendors/%C3%84rgo/catalog",
      "/api/v1/vendors/%C3%A4rgo/catalog",
    ]);
  });

  it("keeps no cache slot for an id whose requests all failed", async () => {
    const { client } = hub((url) =>
      url.includes("/quillmoor/")
        ? { status: 200, body: catalog() }
        : { status: 404, body: { error: "unknown vendor" } },
    );
    for (const probe of ["nope-1", "nope-2", "nope-3"]) {
      const { result } = renderHook(() => useVendorCatalog(probe, client));
      await waitFor(() => expect(result.current.errorStatus).toBe(404));
    }
    expect(vendorCacheSize().catalogs).toBe(0);
    const ok = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(ok.result.current.catalog).not.toBeNull());
    expect(vendorCacheSize().catalogs).toBe(1);
  });

  it("refuses a dot-segment vendor without a request", async () => {
    const { client, fetchImpl } = hub(() => ({ status: 200, body: catalog() }));
    const { result } = renderHook(() => useVendorCatalog(" .. ", client));
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.error).toBe("`..` is not a vendor id");
    expect(result.current.catalog).toBeNull();
    expect(fetchImpl).not.toHaveBeenCalled();
    expect(vendorCacheSize().catalogs).toBe(0);
  });
});

describe("useVendorCatalog", () => {
  it("goes from loading to data", async () => {
    const { client, urls } = hub(() => ({ status: 200, body: catalog() }));
    const { result } = renderHook(() => useVendorCatalog("quillmoor", client));
    expect(result.current.loading).toBe(true);
    expect(result.current.catalog).toBeNull();
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.catalog?.models.map((m) => m.id)).toEqual(["quill-medium"]);
    expect(result.current.error).toBeNull();
    expect(urls()).toEqual(["/api/v1/vendors/quillmoor/catalog"]);
  });

  it("is idle without a vendor", () => {
    const { client, fetchImpl } = hub(() => ({ status: 200, body: catalog() }));
    const { result } = renderHook(() => useVendorCatalog(null, client));
    expect(result.current).toMatchObject({ catalog: null, loading: false, error: null });
    expect(fetchImpl).not.toHaveBeenCalled();
  });

  it("shows a Hub error as an error state", async () => {
    const { client } = hub(() => ({ status: 404, body: { error: "unknown vendor `quillmoor`" } }));
    const { result } = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.catalog).toBeNull();
    expect(result.current.error).toBe("unknown vendor `quillmoor`");
    expect(result.current.errorStatus).toBe(404);
  });

  it("shows a malformed answer as an error state, not a crash", async () => {
    const { client } = hub(() => ({ status: 200, body: { models: "none" } }));
    const { result } = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.catalog).toBeNull();
    expect(result.current.error).toMatch(/^Invalid vendor catalog response/);
    expect(result.current.errorStatus).toBeNull();
  });

  it("serves a reopened dialog from the cache without a second request", async () => {
    const { client, fetchImpl } = hub(() => ({ status: 200, body: catalog() }));
    const first = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(first.result.current.catalog).not.toBeNull());
    first.unmount();

    const second = renderHook(() => useVendorCatalog("QuillMoor", client));
    expect(second.result.current.loading).toBe(false);
    expect(second.result.current.catalog?.vendor).toBe("quillmoor");
    expect(fetchImpl).toHaveBeenCalledTimes(1);
  });

  it("shares one request between two hooks that load at once", async () => {
    const { client, fetchImpl } = hub(() => ({ status: 200, body: catalog() }));
    const a = renderHook(() => useVendorCatalog("quillmoor", client));
    const b = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(a.result.current.catalog).not.toBeNull());
    await waitFor(() => expect(b.result.current.catalog).not.toBeNull());
    expect(fetchImpl).toHaveBeenCalledTimes(1);
  });

  it("fetches again once the cache time is over, showing the old answer meanwhile", async () => {
    const { client, fetchImpl } = hub(() => ({ status: 200, body: catalog() }));
    const first = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(first.result.current.catalog).not.toBeNull());
    first.unmount();

    now += 59_999;
    renderHook(() => useVendorCatalog("quillmoor", client)).unmount();
    expect(fetchImpl).toHaveBeenCalledTimes(1);

    now += 1;
    const third = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(third.result.current.loading).toBe(true));
    expect(third.result.current.catalog?.vendor).toBe("quillmoor");
    await waitFor(() => expect(third.result.current.loading).toBe(false));
    expect(fetchImpl).toHaveBeenCalledTimes(2);
  });

  it("keeps a stale answer only briefly", async () => {
    const { client, fetchImpl } = hub(() => ({ status: 200, body: catalog({ stale: true }) }));
    const first = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(first.result.current.catalog?.stale).toBe(true));
    first.unmount();

    now += 5_000;
    const second = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(second.result.current.loading).toBe(false));
    expect(fetchImpl).toHaveBeenCalledTimes(2);
  });

  it("expires with the provenance's max_age_ms when that comes first", async () => {
    const { client, fetchImpl } = hub(() => ({
      status: 200,
      body: catalog({ models_source: { source: "cache", observed_at_ms: NOW, max_age_ms: 20_000 } }),
    }));
    const first = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(first.result.current.catalog).not.toBeNull());
    first.unmount();

    now += 20_001;
    const second = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(second.result.current.loading).toBe(false));
    expect(fetchImpl).toHaveBeenCalledTimes(2);
  });

  it("refreshes with refresh=1 and shows the new answer", async () => {
    let calls = 0;
    const { client, urls } = hub(() => {
      calls += 1;
      return {
        status: 200,
        body: catalog({ models_source: { source: calls === 1 ? "cache" : "live", observed_at_ms: NOW, max_age_ms: null } }),
      };
    });
    const { result } = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(result.current.catalog?.models_source.source).toBe("cache"));

    await act(async () => {
      await result.current.refresh();
    });
    expect(result.current.catalog?.models_source.source).toBe("live");
    expect(result.current.refreshing).toBe(false);
    expect(result.current.error).toBeNull();
    expect(urls()).toEqual([
      "/api/v1/vendors/quillmoor/catalog",
      "/api/v1/vendors/quillmoor/catalog?refresh=1",
    ]);

    // The refreshed answer is what the cache serves next.
    const reopened = renderHook(() => useVendorCatalog("quillmoor", client));
    expect(reopened.result.current.catalog?.models_source.source).toBe("live");
  });

  it("shows a Peer's 403 on refresh as an error and keeps the catalog", async () => {
    const { client } = hub((url) =>
      url.includes("refresh=1")
        ? { status: 403, body: { error: "owner authority required" } }
        : { status: 200, body: catalog() },
    );
    const { result } = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(result.current.catalog).not.toBeNull());

    await act(async () => {
      await result.current.refresh();
    });
    expect(result.current.error).toBe("owner authority required");
    expect(result.current.errorStatus).toBe(403);
    expect(result.current.refreshing).toBe(false);
    expect(result.current.catalog?.vendor).toBe("quillmoor");
  });

  it("drops an answer for a vendor that is no longer chosen", async () => {
    const { client } = hub((url) => ({
      status: 200,
      body: catalog({ vendor: url.includes("brightwater") ? "brightwater" : "quillmoor" }),
    }));
    const { result, rerender } = renderHook(({ id }) => useVendorCatalog(id, client), {
      initialProps: { id: "quillmoor" as string | null },
    });
    rerender({ id: "brightwater" });
    await waitFor(() => expect(result.current.catalog?.vendor).toBe("brightwater"));
    rerender({ id: null });
    expect(result.current).toMatchObject({ catalog: null, loading: false });
  });

  it("keeps the vendor chosen last when the answers arrive out of order", async () => {
    const hub = deferredHub();
    const { result, rerender } = renderHook(({ id }) => useVendorCatalog(id, hub.client), {
      initialProps: { id: "quillmoor" },
    });
    rerender({ id: "brightwater" });
    await waitFor(() => expect(hub.pending).toHaveLength(2));

    await hub.take((u) => u.includes("brightwater")).respond(200, catalog({ vendor: "brightwater" }));
    await waitFor(() => expect(result.current.catalog?.vendor).toBe("brightwater"));

    await hub.take((u) => u.includes("quillmoor")).respond(200, catalog({ vendor: "quillmoor" }));
    await act(async () => {});
    expect(result.current.catalog?.vendor).toBe("brightwater");
    expect(result.current.loading).toBe(false);
    expect(result.current.error).toBeNull();
  });

  it("keeps the answer of the request that started last in the cache", async () => {
    const hub = deferredHub();
    const { result } = renderHook(() => useVendorCatalog("quillmoor", hub.client));
    await waitFor(() => expect(hub.pending).toHaveLength(1));
    let refreshed!: Promise<void>;
    act(() => {
      refreshed = result.current.refresh();
    });
    await waitFor(() => expect(hub.pending).toHaveLength(2));

    await hub.take(isRefresh).respond(200, source("live"));
    await act(async () => {
      await refreshed;
    });
    await hub.take(isPlain).respond(200, source("cache"));
    await waitFor(() => expect(result.current.loading).toBe(false));

    expect(result.current.catalog?.models_source.source).toBe("live");
    const reopened = renderHook(() => useVendorCatalog("quillmoor", hub.client));
    expect(reopened.result.current.catalog?.models_source.source).toBe("live");
    expect(hub.fetchImpl).toHaveBeenCalledTimes(2);
  });

  it("does not cache an error: a reopened dialog fetches again", async () => {
    const { client, fetchImpl } = hub(() => ({ status: 404, body: { error: "unknown vendor" } }));
    const first = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(first.result.current.errorStatus).toBe(404));
    first.unmount();

    const second = renderHook(() => useVendorCatalog("quillmoor", client));
    expect(second.result.current.loading).toBe(true);
    await waitFor(() => expect(second.result.current.errorStatus).toBe(404));
    expect(fetchImpl).toHaveBeenCalledTimes(2);
  });

  it("updates no state when it unmounts before the answer arrives", async () => {
    const consoleError = vi.spyOn(console, "error");
    const hub = deferredHub();
    const { result, unmount } = renderHook(() => useVendorCatalog("quillmoor", hub.client));
    await waitFor(() => expect(hub.pending).toHaveLength(1));
    const before = result.current;
    unmount();

    await hub.take(isPlain).respond(200, catalog());
    await act(async () => {});
    expect(result.current).toBe(before);
    expect(consoleError).not.toHaveBeenCalled();
    // The answer still fills the cache.
    const reopened = renderHook(() => useVendorCatalog("quillmoor", hub.client));
    expect(reopened.result.current.catalog?.vendor).toBe("quillmoor");
  });

  it("does nothing when a refresh kept from before is called after unmount", async () => {
    const consoleError = vi.spyOn(console, "error");
    const { client, fetchImpl } = hub(() => ({ status: 200, body: catalog() }));
    const { result, unmount } = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(result.current.catalog).not.toBeNull());
    const { refresh } = result.current;
    const before = result.current;
    unmount();

    await act(async () => {
      await refresh();
    });
    expect(fetchImpl).toHaveBeenCalledTimes(1);
    expect(result.current).toBe(before);
    expect(consoleError).not.toHaveBeenCalled();
  });

  it("reload fetches again without refresh=1 after a failed load, and recovers", async () => {
    let status = 500;
    const { client, urls } = hub(() =>
      status === 200 ? { status, body: catalog() } : { status, body: { error: "hub down" } },
    );
    const { result } = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(result.current.errorStatus).toBe(500));
    status = 200;
    await act(async () => {
      await result.current.reload();
    });
    expect(result.current).toMatchObject({ loading: false, error: null, errorStatus: null });
    expect(result.current.catalog?.vendor).toBe("quillmoor");
    expect(urls()).toEqual([
      "/api/v1/vendors/quillmoor/catalog",
      "/api/v1/vendors/quillmoor/catalog",
    ]);
  });

  it("does nothing when a reload kept from before is called after unmount", async () => {
    const consoleError = vi.spyOn(console, "error");
    const { client, fetchImpl } = hub(() => ({ status: 200, body: catalog() }));
    const { result, unmount } = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(result.current.catalog).not.toBeNull());
    const { reload } = result.current;
    const before = result.current;
    unmount();

    await act(async () => {
      await reload();
    });
    expect(fetchImpl).toHaveBeenCalledTimes(1);
    expect(result.current).toBe(before);
    expect(consoleError).not.toHaveBeenCalled();
  });

  it("shows a client that throws at once as an error state, not a crash", async () => {
    const client = new HubApiClient();
    vi.spyOn(client, "getVendorCatalog").mockImplementation(() => {
      throw new Error("no catalog method");
    });
    const { result } = renderHook(() => useVendorCatalog("quillmoor", client));
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current).toMatchObject({ catalog: null, error: "no catalog method" });
    expect(vendorCacheSize().catalogs).toBe(0);
  });

  it("fetches once under StrictMode", async () => {
    const { client, fetchImpl } = hub(() => ({ status: 200, body: catalog() }));
    const wrapper = ({ children }: { children: ReactNode }) => <StrictMode>{children}</StrictMode>;
    const { result } = renderHook(() => useVendorCatalog("quillmoor", client), { wrapper });
    await waitFor(() => expect(result.current.catalog?.vendor).toBe("quillmoor"));
    expect(result.current.loading).toBe(false);
    expect(fetchImpl).toHaveBeenCalledTimes(1);
  });

  it("does not make a plain load join a refresh in flight", async () => {
    const hub = deferredHub();
    const a = renderHook(() => useVendorCatalog("quillmoor", hub.client));
    await waitFor(() => expect(hub.pending).toHaveLength(1));
    await hub.take(isPlain).respond(200, source("cache"));
    await waitFor(() => expect(a.result.current.catalog).not.toBeNull());

    let refreshed!: Promise<void>;
    act(() => {
      refreshed = a.result.current.refresh();
    });
    await waitFor(() => expect(hub.pending).toHaveLength(1));
    // The cached answer expires while the Peer's refresh runs; a second dialog opens.
    now += VENDOR_CATALOG_TTL_MS + 1;
    const b = renderHook(() => useVendorCatalog("quillmoor", hub.client));
    await waitFor(() => expect(hub.pending).toHaveLength(2));

    await hub.take(isRefresh).respond(403, { error: "owner authority required" });
    await act(async () => {
      await refreshed;
    });
    expect(a.result.current.errorStatus).toBe(403);
    expect(b.result.current.error).toBeNull();
    expect(b.result.current.loading).toBe(true);

    await hub.take(isPlain).respond(200, source("live"));
    await waitFor(() => expect(b.result.current.loading).toBe(false));
    expect(b.result.current.error).toBeNull();
    expect(b.result.current.catalog?.models_source.source).toBe("live");
  });

  it("returns the running refresh when refresh is called again", async () => {
    const hub = deferredHub();
    const { result } = renderHook(() => useVendorCatalog("quillmoor", hub.client));
    await waitFor(() => expect(hub.pending).toHaveLength(1));
    await hub.take(isPlain).respond(200, source("cache"));
    await waitFor(() => expect(result.current.catalog).not.toBeNull());

    let first!: Promise<void>;
    let second!: Promise<void>;
    act(() => {
      first = result.current.refresh();
    });
    act(() => {
      second = result.current.refresh();
    });
    expect(second).toBe(first);
    expect(result.current.refreshing).toBe(true);
    await waitFor(() => expect(hub.pending).toHaveLength(1));

    await hub.take(isRefresh).respond(200, source("live"));
    await act(async () => {
      await first;
    });
    expect(result.current.refreshing).toBe(false);
    expect(result.current.catalog?.models_source.source).toBe("live");
    expect(hub.fetchImpl.mock.calls.filter(([u]) => isRefresh(String(u)))).toHaveLength(1);

    // A refresh after that one ends starts a new request.
    act(() => {
      void result.current.refresh();
    });
    await waitFor(() => expect(hub.pending).toHaveLength(1));
    await hub.take(isRefresh).respond(200, source("live"));
    await waitFor(() => expect(result.current.refreshing).toBe(false));
    expect(hub.fetchImpl).toHaveBeenCalledTimes(3);
  });
});

describe("useVendors", () => {
  it("goes from loading to data, tolerating unknown enum values", async () => {
    const { client, urls } = hub(() => ({
      status: 200,
      body: {
        vendors: [
          { id: "quillmoor", label: "Quillmoor", colour: "chartreuse", capabilities: ["catalog", "telemetry"] },
        ],
      },
    }));
    const { result } = renderHook(() => useVendors(client));
    expect(result.current.loading).toBe(true);
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.vendors).toEqual([
      { id: "quillmoor", label: "Quillmoor", colour: "slate", capabilities: ["catalog", "telemetry"] },
    ]);
    expect(urls()).toEqual(["/api/v1/vendors"]);
  });

  it("serves the list from the cache, and reload fetches again", async () => {
    const { client, fetchImpl } = hub(() => ({
      status: 200,
      body: { vendors: [{ id: "quillmoor", label: "Quillmoor", colour: "teal", capabilities: ["catalog"] }] },
    }));
    const first = renderHook(() => useVendors(client));
    await waitFor(() => expect(first.result.current.vendors).toHaveLength(1));
    first.unmount();

    const second = renderHook(() => useVendors(client));
    expect(second.result.current.loading).toBe(false);
    expect(second.result.current.vendors).toHaveLength(1);
    expect(fetchImpl).toHaveBeenCalledTimes(1);

    await act(async () => {
      await second.result.current.reload();
    });
    expect(fetchImpl).toHaveBeenCalledTimes(2);
  });

  it("updates no state when it unmounts before the answer arrives", async () => {
    const consoleError = vi.spyOn(console, "error");
    const hub = deferredHub();
    const { result, unmount } = renderHook(() => useVendors(hub.client));
    await waitFor(() => expect(hub.pending).toHaveLength(1));
    const before = result.current;
    unmount();

    await hub.take(() => true).respond(200, vendorsFor(null));
    await act(async () => {});
    expect(result.current).toBe(before);
    expect(consoleError).not.toHaveBeenCalled();
    const reopened = renderHook(() => useVendors(hub.client));
    expect(reopened.result.current.vendors).toHaveLength(1);
  });

  it("does nothing when a reload kept from before is called after unmount", async () => {
    const consoleError = vi.spyOn(console, "error");
    const { client, fetchImpl } = hub((_, auth) => ({ status: 200, body: vendorsFor(auth) }));
    const { result, unmount } = renderHook(() => useVendors(client));
    await waitFor(() => expect(result.current.vendors).toHaveLength(1));
    const { reload } = result.current;
    const before = result.current;
    unmount();

    await act(async () => {
      await reload();
    });
    expect(fetchImpl).toHaveBeenCalledTimes(1);
    expect(result.current).toBe(before);
    expect(consoleError).not.toHaveBeenCalled();
  });

  it("shows a client that throws at once as an error state, not a crash", async () => {
    const client = new HubApiClient();
    vi.spyOn(client, "getVendors").mockImplementation(() => {
      throw new Error("no vendors method");
    });
    const { result } = renderHook(() => useVendors(client));
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current).toMatchObject({ vendors: [], error: "no vendors method" });
    expect(vendorCacheSize().lists).toBe(0);
  });

  it("shows an error state", async () => {
    const { client } = hub(() => ({ status: 500, body: { error: "hub down" } }));
    const { result } = renderHook(() => useVendors(client));
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.vendors).toEqual([]);
    expect(result.current.error).toBe("hub down");
    expect(result.current.errorStatus).toBe(500);
  });
});
