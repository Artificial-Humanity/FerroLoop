/**
 * Runtime checks for `GET /api/v1/permissions/rule-sets` (#667): the rule presets as the Hub
 * derives them from `Preset::policy()`. FerroDeck keeps no copy of the preset matrices or of the
 * canonical defaults; it reads them here. The Hub's JSON is untrusted input. A malformed answer
 * throws `MalformedRuleSetsResponseError`, and FerroDeck then has no rule sets: it sends no
 * policy and does not offer bypass. The answer is malformed when:
 * - a value has the wrong type;
 * - `capabilities` is empty, misses a capability this build knows, repeats an id, or has an id
 *   that is not a `Capability` wire id (`[a-z][a-z0-9_]*`, never `constructor` or `prototype`);
 * - `rule_sets` is empty, repeats an id, or has a rule set without an effect for each listed
 *   capability;
 * - no capability or no rule set is left after the exclusions below;
 * - a list or a string is over its size limit (`MAX_*` below).
 *
 * Values that a newer Hub can add are kept or left out, never fatal:
 * - a capability with an id this build does not know is kept as a plain string: FerroDeck shows
 *   it and sends its effect back, so a preset that restricts it keeps that restriction;
 * - a capability with an unknown default is left out of `capabilities`, and so is every rule set
 *   whose effect for it differs from that default (FerroDeck could not send that difference);
 * - a rule set with an unknown id is left out of `rule_sets`;
 * - a rule set is left out when the effect of a listed capability is unknown, or when one of its
 *   pattern rules has an unlisted capability, or an unknown effect or pattern. FerroDeck must not
 *   show or send part of a rule set: a dropped deny would widen it.
 */
import type {
  CapabilityDefault,
  CapabilityEffects,
  KnownPermissionCapability,
  PermissionCapability,
  PermissionEffect,
  PermissionRule,
  PermissionRulePattern,
  ProtectedPathClass,
  RulePreset,
  RuleSet,
  RuleSetsResponse,
} from "../types/api";
import { MAX_ID_BYTES, utf8ByteLength } from "./vendors";

/** Most capabilities one answer may list (`Capability::ALL` holds 8). */
export const MAX_CAPABILITIES = 64;
/** Most rule sets one answer may list (`Preset::ALL` holds 4). */
export const MAX_RULE_SETS = 32;
/** Most pattern rules in one rule set: `MAX_RULES` in crates/core/src/permissions/policy.rs. */
export const MAX_PATTERN_RULES = 256;
/** Longest glob, domain, MCP server or tool name, in UTF-8 bytes: `MAX_PATTERN_BYTES`. */
export const MAX_PATTERN_BYTES = 512;
/** Most tokens in an argv prefix: `MAX_ARGV_TOKENS`. */
export const MAX_ARGV_TOKENS = 32;
/** Longest argv token, in UTF-8 bytes: `MAX_TOKEN_BYTES`. */
export const MAX_TOKEN_BYTES = 256;

/** A capability id as `Capability` serializes it (serde `snake_case`). */
const CAPABILITY_ID = /^[a-z][a-z0-9_]*$/;
/** Names that would read or write `Object.prototype` through a plain object. */
const RESERVED_IDS: ReadonlySet<string> = new Set(["__proto__", "constructor", "prototype"]);

/** Every capability this build knows; a Hub that does not serve one of them is implausible. */
const KNOWN_CAPABILITIES: readonly KnownPermissionCapability[] = [
  "fs_read_workspace",
  "fs_read_external",
  "fs_write_workspace",
  "fs_write_external",
  "fs_write_protected",
  "shell_exec",
  "network_web",
  "mcp_tool_call",
];

/**
 * A capability-effect matrix without a prototype, so a capability id can never read or write
 * `Object.prototype`. `patch` entries replace those of `effects`.
 */
export function effectsRecord(
  effects?: Readonly<Record<string, PermissionEffect>>,
  patch?: Readonly<Record<string, PermissionEffect>>,
): CapabilityEffects {
  return Object.assign(Object.create(null) as CapabilityEffects, effects, patch);
}

const KNOWN_EFFECTS: readonly PermissionEffect[] = ["allow", "ask", "deny"];
const KNOWN_RULE_PRESETS: readonly RulePreset[] = [
  "read-only",
  "workspace",
  "workspace-web",
  "custom",
];
const KNOWN_PATH_CLASSES: readonly ProtectedPathClass[] = ["settings", "git", "tool-config"];

/** The rule-sets endpoint answered 200 with JSON that does not match the contract. */
export class MalformedRuleSetsResponseError extends Error {
  constructor(problem: string) {
    super(`Invalid rule sets response: ${problem}`);
    this.name = "MalformedRuleSetsResponseError";
  }
}

type Raw = Record<string, unknown>;

function fail(problem: string): never {
  throw new MalformedRuleSetsResponseError(problem);
}

function object(value: unknown, path: string): Raw {
  if (!!value && typeof value === "object" && !Array.isArray(value)) return value as Raw;
  return fail(`\`${path}\` must be an object`);
}

/** An array of at most `max` items. */
function list(value: unknown, path: string, max: number): unknown[] {
  if (!Array.isArray(value)) fail(`\`${path}\` must be an array`);
  if (value.length > max) fail(`\`${path}\` must hold at most ${max} items`);
  return value;
}

/** A string of at most `maxBytes` UTF-8 bytes. */
function string(value: unknown, path: string, maxBytes: number): string {
  if (typeof value !== "string") fail(`\`${path}\` must be a string`);
  if (utf8ByteLength(value) > maxBytes) fail(`\`${path}\` must be at most ${maxBytes} bytes long`);
  return value;
}

function own(record: Raw, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(record, key);
}

function known<T extends string>(values: readonly T[], value: unknown): value is T {
  return typeof value === "string" && (values as readonly string[]).includes(value);
}

/**
 * A pattern with exactly the fields of its kind, or `null` when it is not one this build knows.
 * A string over its size limit throws.
 */
function parsePattern(raw: unknown, at: string): PermissionRulePattern | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const p = raw as Raw;
  // A string field: `false` when it is not a string; a string over the limit throws.
  const str = (v: unknown, field: string): v is string => {
    if (typeof v !== "string") return false;
    string(v, `${at}.${field}`, MAX_PATTERN_BYTES);
    return true;
  };
  switch (p.kind) {
    case "path_glob":
    case "abs_path_glob":
    case "shell_glob":
      return str(p.glob, "glob") ? { kind: p.kind, glob: p.glob } : null;
    case "path_class":
      return known(KNOWN_PATH_CLASSES, p.class) ? { kind: "path_class", class: p.class } : null;
    case "argv_prefix": {
      if (!Array.isArray(p.argv)) return null;
      const argv = list(p.argv, `${at}.argv`, MAX_ARGV_TOKENS);
      if (!argv.every((t) => typeof t === "string")) return null;
      argv.forEach((t, i) => string(t, `${at}.argv[${i}]`, MAX_TOKEN_BYTES));
      return { kind: "argv_prefix", argv: [...(argv as string[])] };
    }
    case "domain":
      return str(p.domain, "domain") ? { kind: "domain", domain: p.domain } : null;
    case "mcp":
      if (!str(p.server, "server")) return null;
      if (p.tool === undefined) return { kind: "mcp", server: p.server };
      return str(p.tool, "tool") ? { kind: "mcp", server: p.server, tool: p.tool } : null;
    default:
      return null;
  }
}

function parseRuleSet(
  raw: unknown,
  at: string,
  capabilities: readonly PermissionCapability[],
  listed: ReadonlySet<string>,
  unknownDefaults: ReadonlyMap<string, string>,
): RuleSet | null {
  const s = object(raw, at);
  const id = string(s.id, `${at}.id`, MAX_ID_BYTES);
  const rawEffects = object(s.effects, `${at}.effects`);
  const rawRules =
    s.pattern_rules === undefined
      ? []
      : list(s.pattern_rules, `${at}.pattern_rules`, MAX_PATTERN_RULES);
  // Every served capability needs an effect, also in a rule set this build leaves out.
  for (const capability of [...capabilities, ...unknownDefaults.keys()]) {
    if (!own(rawEffects, capability)) fail(`\`${at}.effects\` has no effect for \`${capability}\``);
    string(rawEffects[capability], `${at}.effects.${capability}`, MAX_ID_BYTES);
  }
  if (!known(KNOWN_RULE_PRESETS, id)) return null;
  const effects = effectsRecord();
  for (const capability of capabilities) {
    const effect = rawEffects[capability];
    if (!known(KNOWN_EFFECTS, effect)) return null;
    effects[capability] = effect;
  }
  // A capability whose default this build cannot read: the set must leave it at that default.
  for (const [capability, unknownDefault] of unknownDefaults) {
    if (rawEffects[capability] !== unknownDefault) return null;
  }
  const pattern_rules: PermissionRule[] = [];
  let dropped = false;
  rawRules.forEach((entry, i) => {
    const r = object(entry, `${at}.pattern_rules[${i}]`);
    const pattern = parsePattern(r.pattern, `${at}.pattern_rules[${i}].pattern`);
    const capability = r.capability;
    if (
      typeof capability !== "string" ||
      !listed.has(capability) ||
      !known(KNOWN_EFFECTS, r.effect) ||
      !pattern
    ) {
      dropped = true;
      return;
    }
    pattern_rules.push({ capability, effect: r.effect, pattern });
  });
  if (dropped) return null;
  // Every listed capability has an effect; a capability the Hub did not list has none.
  return { id, effects, pattern_rules };
}

/**
 * Parse a 200 answer of `GET /api/v1/permissions/rule-sets`. Throws
 * `MalformedRuleSetsResponseError` on a malformed body (see the top of this file), so a caller
 * has either usable rule sets or none.
 */
export function parseRuleSetsResponse(raw: unknown): RuleSetsResponse {
  const body = object(raw, "body");
  const capabilities: CapabilityDefault[] = [];
  const served = new Set<string>();
  const unknownDefaults = new Map<string, string>();
  const rawCapabilities = list(body.capabilities, "capabilities", MAX_CAPABILITIES);
  if (rawCapabilities.length === 0) fail("`capabilities` must not be empty");
  rawCapabilities.forEach((entry, i) => {
    const c = object(entry, `capabilities[${i}]`);
    const id = string(c.id, `capabilities[${i}].id`, MAX_ID_BYTES);
    const effect = string(c.default, `capabilities[${i}].default`, MAX_ID_BYTES);
    if (!CAPABILITY_ID.test(id) || RESERVED_IDS.has(id)) {
      fail(`\`capabilities[${i}].id\` is not a capability id`);
    }
    if (served.has(id)) fail(`\`capabilities\` lists \`${id}\` twice`);
    served.add(id);
    if (known(KNOWN_EFFECTS, effect)) {
      capabilities.push({ id, default: effect });
    } else {
      unknownDefaults.set(id, effect);
    }
  });
  for (const id of KNOWN_CAPABILITIES) {
    if (!served.has(id)) fail(`\`capabilities\` does not list \`${id}\``);
  }
  if (capabilities.length === 0) fail("no capability in `capabilities` has a known default");
  const ids = capabilities.map((c) => c.id);
  const listed = new Set<string>(ids);
  const rawSets = list(body.rule_sets, "rule_sets", MAX_RULE_SETS);
  if (rawSets.length === 0) fail("`rule_sets` must not be empty");
  const setIds = new Set<string>();
  const rule_sets: RuleSet[] = [];
  rawSets.forEach((entry, i) => {
    const at = `rule_sets[${i}]`;
    const id = string(object(entry, at).id, `${at}.id`, MAX_ID_BYTES);
    if (setIds.has(id)) fail(`\`rule_sets\` lists \`${id}\` twice`);
    setIds.add(id);
    const set = parseRuleSet(entry, at, ids, listed, unknownDefaults);
    if (set) rule_sets.push(set);
  });
  if (rule_sets.length === 0) fail("no rule set in `rule_sets` is one this build can use");
  return { capabilities, rule_sets };
}
