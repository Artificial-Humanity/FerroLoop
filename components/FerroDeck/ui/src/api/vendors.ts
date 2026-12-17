import type {
  EffortOption,
  ModelOption,
  VendorCatalogResponse,
  VendorSummary,
  VendorsResponse,
} from "../types/api";

// The standalone build reads the model and effort fields of the same contract as the
// integrated build. Permission and context-window choices have separate consumers.

const MAX_MODELS = 256;
const MAX_EFFORTS_PER_MODEL = 32;
const MAX_ID_BYTES = 128;
const MAX_LABEL_BYTES = 256;

// Rust's `char::is_whitespace` (Unicode White_Space), which `str::trim` removes. JavaScript's
// `trim` differs: it removes U+FEFF and keeps U+0085.
const RUST_WHITESPACE =
  "\t\n\u000b\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000";
const RUST_TRIM = new RegExp(`^[${RUST_WHITESPACE}]+|[${RUST_WHITESPACE}]+$`, "g");

/**
 * The id the Hub keys a vendor by: `vendor_id.trim().to_ascii_lowercase()` in Rust. Only A-Z
 * fold; other letters keep their case, as on the Hub. Can be empty.
 */
export function canonicalVendorId(vendorId: string): string {
  return vendorId.replace(RUST_TRIM, "").replace(/[A-Z]/g, (c) => c.toLowerCase());
}

/** The length of `value` in UTF-8 bytes, as Rust's `str::len` counts it. */
export function utf8ByteLength(value: string): number {
  let bytes = 0;
  for (const ch of value) {
    const cp = ch.codePointAt(0) ?? 0;
    bytes += cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
  }
  return bytes;
}

/** A vendor endpoint answered 200 with JSON that does not match the contract. */
export class MalformedVendorResponseError extends Error {
  constructor(endpoint: string, problem: string) {
    super(`Invalid ${endpoint} response: ${problem}`);
    this.name = "MalformedVendorResponseError";
  }
}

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

  list(value: unknown, path: string, max = Infinity): unknown[] {
    if (value === undefined) return [];
    if (!Array.isArray(value)) this.fail(path, "an array");
    return value.length <= max ? value : this.fail(path, `an array of at most ${max} items`);
  }

  /** A string of at most `maxBytes` UTF-8 bytes. */
  bounded(value: string, path: string, maxBytes: number): string {
    return utf8ByteLength(value) <= maxBytes
      ? value
      : this.fail(path, `at most ${maxBytes} bytes long`);
  }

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
      capabilities: c
        .list(v.capabilities, `${at}.capabilities`)
        .map((cap, j) => c.string(cap, `${at}.capabilities[${j}]`)),
    };
  });
  return { vendors };
}

function parseEffort(c: Checker, raw: unknown, path: string): EffortOption {
  const e = c.object(raw, path);
  return {
    id: c.bounded(c.id(e.id, `${path}.id`), `${path}.id`, MAX_ID_BYTES),
    label: optionalLabel(c, e.label, `${path}.label`),
  };
}

function optionalLabel(
  c: Checker,
  raw: unknown,
  path: string,
  maxBytes: number = MAX_LABEL_BYTES,
): string | null {
  const label = c.optionalString(raw, path);
  return label === null ? null : c.bounded(label, path, maxBytes);
}

function parseModel(c: Checker, raw: unknown, path: string): ModelOption {
  const m = c.object(raw, path);
  return {
    id: c.bounded(c.id(m.id, `${path}.id`), `${path}.id`, MAX_ID_BYTES),
    label: optionalLabel(c, m.label, `${path}.label`),
    is_default: c.flag(m.is_default, `${path}.is_default`),
    efforts: c
      .list(m.efforts, `${path}.efforts`, MAX_EFFORTS_PER_MODEL)
      .map((effort, i) => parseEffort(c, effort, `${path}.efforts[${i}]`)),
    default_effort: c.optionalString(m.default_effort, `${path}.default_effort`),
    effort_required: c.flag(m.effort_required, `${path}.effort_required`),
  };
}

function parseCatalogError(c: Checker, raw: unknown): VendorCatalogResponse["error"] {
  if (raw === undefined || raw === null) return null;
  const e = c.object(raw, "error");
  return { kind: c.id(e.kind, "error.kind"), message: c.string(e.message, "error.message") };
}

export function parseVendorCatalogResponse(
  raw: unknown,
  requested?: string,
): VendorCatalogResponse {
  const c = new Checker("vendor catalog");
  const body = c.object(raw, "body");
  if (typeof body.stale !== "boolean") c.fail("stale", "a boolean");
  const vendor = c.id(body.vendor, "vendor");
  if (requested !== undefined && vendor !== requested) {
    c.fail("vendor", `the requested vendor \`${requested}\``);
  }
  return {
    vendor,
    stale: body.stale as boolean,
    error: parseCatalogError(c, body.error),
    models: c
      .list(body.models, "models", MAX_MODELS)
      .map((m, i) => parseModel(c, m, `models[${i}]`)),
  };
}
