/**
 * Runtime checks for `GET /api/v1/permissions/rule-sets` (#667): the rule presets as the Hub
 * derives them from `Preset::policy()`. FerroDeck keeps no copy of the preset matrices or of the
 * canonical defaults; it reads them here. The Hub's JSON is untrusted input: a value with the
 * wrong type throws `MalformedRuleSetsResponseError`.
 *
 * Values that a newer Hub can add are kept or left out, never fatal:
 * - a capability with an id this build does not know is kept as a plain string: FerroDeck shows
 *   it and sends its effect back, so a preset that restricts it keeps that restriction;
 * - a capability with an unknown default is left out of `capabilities`, and so is every rule set
 *   whose effect for it differs from that default (FerroDeck could not send that difference);
 * - a rule set with an unknown id is left out of `rule_sets`;
 * - a rule set is left out when the effect of a listed capability is missing or unknown, or when
 *   one of its pattern rules has an unlisted capability, or an unknown effect or pattern.
 *   FerroDeck must not show or send part of a rule set: a dropped deny would widen it.
 */
import type {
  CapabilityDefault,
  CapabilityEffects,
  PermissionCapability,
  PermissionEffect,
  PermissionRule,
  PermissionRulePattern,
  ProtectedPathClass,
  RulePreset,
  RuleSet,
  RuleSetsResponse,
} from "../types/api";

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

function object(value: unknown, path: string): Raw {
  if (!!value && typeof value === "object" && !Array.isArray(value)) return value as Raw;
  throw new MalformedRuleSetsResponseError(`\`${path}\` must be an object`);
}

function list(value: unknown, path: string): unknown[] {
  if (Array.isArray(value)) return value;
  throw new MalformedRuleSetsResponseError(`\`${path}\` must be an array`);
}

function string(value: unknown, path: string): string {
  if (typeof value === "string") return value;
  throw new MalformedRuleSetsResponseError(`\`${path}\` must be a string`);
}

function known<T extends string>(values: readonly T[], value: unknown): value is T {
  return typeof value === "string" && (values as readonly string[]).includes(value);
}

/** A pattern with exactly the fields of its kind, or `null` when it is not one this build knows. */
function parsePattern(raw: unknown): PermissionRulePattern | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const p = raw as Raw;
  const str = (v: unknown): v is string => typeof v === "string";
  switch (p.kind) {
    case "path_glob":
    case "abs_path_glob":
    case "shell_glob":
      return str(p.glob) ? { kind: p.kind, glob: p.glob } : null;
    case "path_class":
      return known(KNOWN_PATH_CLASSES, p.class) ? { kind: "path_class", class: p.class } : null;
    case "argv_prefix":
      return Array.isArray(p.argv) && p.argv.every(str)
        ? { kind: "argv_prefix", argv: [...p.argv] }
        : null;
    case "domain":
      return str(p.domain) ? { kind: "domain", domain: p.domain } : null;
    case "mcp":
      if (!str(p.server)) return null;
      if (p.tool === undefined) return { kind: "mcp", server: p.server };
      return str(p.tool) ? { kind: "mcp", server: p.server, tool: p.tool } : null;
    default:
      return null;
  }
}

function parseRuleSet(
  raw: unknown,
  at: string,
  capabilities: readonly PermissionCapability[],
  unknownDefaults: ReadonlyMap<string, string>,
): RuleSet | null {
  const s = object(raw, at);
  const id = string(s.id, `${at}.id`);
  const rawEffects = object(s.effects, `${at}.effects`);
  const rawRules = s.pattern_rules === undefined ? [] : list(s.pattern_rules, `${at}.pattern_rules`);
  if (!known(KNOWN_RULE_PRESETS, id)) return null;
  const effects: Partial<CapabilityEffects> = {};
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
  for (const entry of rawRules) {
    const r = object(entry, `${at}.pattern_rules[]`);
    const pattern = parsePattern(r.pattern);
    if (!known(capabilities, r.capability) || !known(KNOWN_EFFECTS, r.effect) || !pattern) {
      return null;
    }
    pattern_rules.push({ capability: r.capability, effect: r.effect, pattern });
  }
  // Every listed capability has an effect; a capability the Hub did not list has none.
  return { id, effects: effects as CapabilityEffects, pattern_rules };
}

/**
 * Parse a 200 answer of `GET /api/v1/permissions/rule-sets`. Throws
 * `MalformedRuleSetsResponseError` on a malformed body. A repeated capability or rule set id
 * keeps its first entry.
 */
export function parseRuleSetsResponse(raw: unknown): RuleSetsResponse {
  const body = object(raw, "body");
  const capabilities: CapabilityDefault[] = [];
  const unknownDefaults = new Map<string, string>();
  list(body.capabilities, "capabilities").forEach((entry, i) => {
    const c = object(entry, `capabilities[${i}]`);
    const id = string(c.id, `capabilities[${i}].id`);
    const effect = string(c.default, `capabilities[${i}].default`);
    if (!id || capabilities.some((seen) => seen.id === id) || unknownDefaults.has(id)) return;
    if (known(KNOWN_EFFECTS, effect)) {
      capabilities.push({ id, default: effect });
    } else {
      unknownDefaults.set(id, effect);
    }
  });
  const ids = capabilities.map((c) => c.id);
  const rule_sets: RuleSet[] = [];
  list(body.rule_sets, "rule_sets").forEach((entry, i) => {
    const set = parseRuleSet(entry, `rule_sets[${i}]`, ids, unknownDefaults);
    if (set && !rule_sets.some((seen) => seen.id === set.id)) rule_sets.push(set);
  });
  return { capabilities, rule_sets };
}
