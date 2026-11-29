import { StrictMode, type ReactNode } from "react";
import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import {
  STALE_VENDOR_CATALOG_TTL_MS,
  VENDOR_CATALOG_TTL_MS,
  clearVendorCaches,
  useVendorCatalog,
  useVendors,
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

type Route = (url: string) => { status: number; body: unknown };

function hub(route: Route) {
  const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
    const { status, body } = route(String(input));
    return new Response(JSON.stringify(body), {
      status,
      headers: { "Content-Type": "application/json" },
    });
  });
  const client = new HubApiClient({ fetchImpl: fetchImpl as unknown as typeof fetch });
  const urls = () => fetchImpl.mock.calls.map(([input]) => String(input));
  return { client, fetchImpl, urls };
}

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

    now += VENDOR_CATALOG_TTL_MS - 1;
    renderHook(() => useVendorCatalog("quillmoor", client)).unmount();
    expect(fetchImpl).toHaveBeenCalledTimes(1);

    now += 2;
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

    now += STALE_VENDOR_CATALOG_TTL_MS + 1;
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

  it("shows an error state", async () => {
    const { client } = hub(() => ({ status: 500, body: { error: "hub down" } }));
    const { result } = renderHook(() => useVendors(client));
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.vendors).toEqual([]);
    expect(result.current.error).toBe("hub down");
    expect(result.current.errorStatus).toBe(500);
  });
});
