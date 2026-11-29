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
