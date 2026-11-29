/**
 * Runtime checks for the Hub's vendor endpoints (#635): `GET /api/v1/vendors` and
 * `GET /api/v1/vendors/{id}/catalog`. The Hub's JSON is untrusted input here: a value with the
 * wrong shape throws `MalformedVendorResponseError` instead of reaching a menu.
 *
 * Optional contract fields follow the `Catalog` contract's defaults when they are missing (a
 * list reads as empty, a flag as `false`, an option as `null`); a field with the wrong type is
 * malformed.
 *
 * Enum values that a newer Hub can add are tolerated, never fatal:
 * - an unknown `colour` becomes `FALLBACK_COLOUR_TOKEN` (a neutral colour);
 * - an unknown capability, provenance `source` or error `kind` is kept as its string;
 * - an unknown permission posture is left out of `permission_modes`, because FerroDeck cannot
 *   offer a posture it cannot launch with.
 */
import {
  COLOUR_TOKENS,
  FALLBACK_COLOUR_TOKEN,
  type ColourToken,
  type EffortOption,
  type ModelOption,
  type PermissionModeOption,
  type PermissionPosture,
  type Provenance,
  type VendorCatalogError,
  type VendorCatalogResponse,
  type VendorSummary,
  type VendorsResponse,
} from "../types/api";

/** A vendor endpoint answered 200 with JSON that does not match the contract. */
export class MalformedVendorResponseError extends Error {
  constructor(endpoint: string, problem: string) {
    super(`Invalid ${endpoint} response: ${problem}`);
    this.name = "MalformedVendorResponseError";
  }
}

const KNOWN_POSTURES: readonly PermissionPosture[] = [
  "ask",
  "accept-edits",
  "auto",
  "plan",
  "bypass",
];

type Raw = Record<string, unknown>;

function isObject(value: unknown): value is Raw {
  return !!value && typeof value === "object" && !Array.isArray(value);
}

/** Field checks for one response. The first problem throws, naming the field that broke. */
class Checker {
  constructor(private readonly endpoint: string) {}

  fail(path: string, expected: string): never {
    throw new MalformedVendorResponseError(this.endpoint, `\`${path}\` must be ${expected}`);
  }

  object(value: unknown, path: string): Raw {
    return isObject(value) ? value : this.fail(path, "an object");
  }

  id(value: unknown, path: string): string {
    return typeof value === "string" && value.trim().length > 0
      ? value
      : this.fail(path, "a nonempty string");
  }

  string(value: unknown, path: string): string {
    return typeof value === "string" ? value : this.fail(path, "a string");
  }

  optionalString(value: unknown, path: string): string | null {
    return value === undefined || value === null ? null : this.string(value, path);
  }

  flag(value: unknown, path: string): boolean {
    if (value === undefined) return false;
    return typeof value === "boolean" ? value : this.fail(path, "a boolean");
  }

  list(value: unknown, path: string): unknown[] {
    if (value === undefined) return [];
    return Array.isArray(value) ? value : this.fail(path, "an array");
  }

  /** A JSON-safe integer at or above `min`. */
  integer(value: unknown, path: string, min: number): number {
    return typeof value === "number" && Number.isSafeInteger(value) && value >= min
      ? value
      : this.fail(path, `an integer of at least ${min}`);
  }

  optionalInteger(value: unknown, path: string, min: number): number | null {
    return value === undefined || value === null ? null : this.integer(value, path, min);
  }
}

/** A colour token this build knows, or the neutral fallback. */
export function normalizeColourToken(value: unknown): ColourToken {
  return typeof value === "string" && (COLOUR_TOKENS as readonly string[]).includes(value)
    ? (value as ColourToken)
    : FALLBACK_COLOUR_TOKEN;
}

/** Parse `GET /api/v1/vendors`. Throws `MalformedVendorResponseError` on a malformed body. */
export function parseVendorsResponse(raw: unknown): VendorsResponse {
  const c = new Checker("vendor list");
  const body = c.object(raw, "body");
  if (!Array.isArray(body.vendors)) c.fail("vendors", "an array");
  const vendors = (body.vendors as unknown[]).map((entry, i): VendorSummary => {
    const at = `vendors[${i}]`;
    const v = c.object(entry, at);
    return {
      id: c.id(v.id, `${at}.id`),
      label: c.string(v.label, `${at}.label`),
      colour: normalizeColourToken(v.colour),
      capabilities: c
        .list(v.capabilities, `${at}.capabilities`)
        .map((cap, j) => c.string(cap, `${at}.capabilities[${j}]`)),
    };
  });
  return { vendors };
}

function parseProvenance(c: Checker, raw: unknown, path: string): Provenance {
  const p = c.object(raw, path);
  return {
    source: c.id(p.source, `${path}.source`),
    observed_at_ms: c.optionalInteger(p.observed_at_ms, `${path}.observed_at_ms`, 0),
    max_age_ms: c.optionalInteger(p.max_age_ms, `${path}.max_age_ms`, 0),
  };
}

function parseEffort(c: Checker, raw: unknown, path: string): EffortOption {
  const e = c.object(raw, path);
  return { id: c.id(e.id, `${path}.id`), label: c.optionalString(e.label, `${path}.label`) };
}

function parseModel(c: Checker, raw: unknown, path: string): ModelOption {
  const m = c.object(raw, path);
  return {
    id: c.id(m.id, `${path}.id`),
    label: c.optionalString(m.label, `${path}.label`),
    is_default: c.flag(m.is_default, `${path}.is_default`),
    efforts: c
      .list(m.efforts, `${path}.efforts`)
      .map((effort, i) => parseEffort(c, effort, `${path}.efforts[${i}]`)),
    default_effort: c.optionalString(m.default_effort, `${path}.default_effort`),
    effort_required: c.flag(m.effort_required, `${path}.effort_required`),
    context_window: c.optionalInteger(m.context_window, `${path}.context_window`, 1),
    selectable_windows: c
      .list(m.selectable_windows, `${path}.selectable_windows`)
      .map((w, i) => c.integer(w, `${path}.selectable_windows[${i}]`, 1)),
  };
}

/**
 * Keep the modes whose posture this client knows; drop the others. A dropped mode can be the
 * one with `is_default`, so the result can have no default mode. Consumers must handle that:
 * fall back to the first mode, or to the vendor's own default when no mode is left.
 */
function parsePermissionModes(c: Checker, raw: unknown): PermissionModeOption[] {
  const modes: PermissionModeOption[] = [];
  c.list(raw, "permission_modes").forEach((entry, i) => {
    const at = `permission_modes[${i}]`;
    const mode = c.object(entry, at);
    const posture = c.id(mode.posture, `${at}.posture`);
    const is_default = c.flag(mode.is_default, `${at}.is_default`);
    if ((KNOWN_POSTURES as readonly string[]).includes(posture)) {
      modes.push({ posture: posture as PermissionPosture, is_default });
    }
  });
  return modes;
}

function parseCatalogError(c: Checker, raw: unknown): VendorCatalogError | null {
  if (raw === undefined || raw === null) return null;
  const e = c.object(raw, "error");
  return { kind: c.id(e.kind, "error.kind"), message: c.string(e.message, "error.message") };
}

/**
 * Parse a 200 answer of `GET /api/v1/vendors/{id}/catalog`. Throws
 * `MalformedVendorResponseError` on a malformed body.
 *
 * A permission mode with an unknown posture is dropped, so `permission_modes` can have no mode
 * with `is_default` even when the Hub marked one. Consumers must then fall back to the first
 * mode, or to the vendor's own default when the list is empty.
 */
export function parseVendorCatalogResponse(raw: unknown): VendorCatalogResponse {
  const c = new Checker("vendor catalog");
  const body = c.object(raw, "body");
  if (typeof body.stale !== "boolean") c.fail("stale", "a boolean");
  return {
    vendor: c.id(body.vendor, "vendor"),
    stale: body.stale as boolean,
    error: parseCatalogError(c, body.error),
    models: c.list(body.models, "models").map((m, i) => parseModel(c, m, `models[${i}]`)),
    models_source: parseProvenance(c, body.models_source, "models_source"),
    permission_modes: parsePermissionModes(c, body.permission_modes),
    permission_source: parseProvenance(c, body.permission_source, "permission_source"),
  };
}
