import { describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import {
  MalformedRuleSetsResponseError,
  MAX_ARGV_TOKENS,
  MAX_CAPABILITIES,
  MAX_PATTERN_BYTES,
  MAX_PATTERN_RULES,
  MAX_RULE_SETS,
  MAX_TOKEN_BYTES,
  parseRuleSetsResponse,
} from "../api/ruleSets";
import { MAX_ID_BYTES } from "../api/vendors";
import {
  buildCanonicalPermissionPolicy,
  bypassEffects,
  permissionModeRules,
  ruleSetFor,
} from "../components/SpinUpAgentModal";
import type { PermissionCapability, PermissionEffect, RulePreset } from "../types/api";
import { GOLDEN_RULE_SETS, goldenRuleSets } from "./fixtures/ruleSets";

function golden(): Record<string, unknown> {
  return JSON.parse(GOLDEN_RULE_SETS);
}

/** The golden body with the first rule set changed by `patch`. */
function withFirstSet(patch: Record<string, unknown>): Record<string, unknown> {
  const body = golden() as { rule_sets: Record<string, unknown>[] };
  body.rule_sets[0] = { ...body.rule_sets[0], ...patch };
  return body;
}

describe("rule sets endpoint: the Hub's golden JSON", () => {
  it("parses the rule sets exactly as the Hub writes them", async () => {
    const fetchImpl = vi.fn(
      async (_input: RequestInfo | URL, _init?: RequestInit) =>
        new Response(GOLDEN_RULE_SETS, {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
    );
    const client = new HubApiClient({
      baseUrl: "http://hub.test",
      fetchImpl: fetchImpl as unknown as typeof fetch,
      storageKey: "rule-sets-client-test-token",
    });
    client.setToken("tok-1");
    expect(await client.getRuleSets()).toEqual(golden());
    const [url, init] = fetchImpl.mock.calls[0];
    expect(String(url)).toBe("http://hub.test/api/v1/permissions/rule-sets");
    expect(new Headers(init?.headers).get("Authorization")).toBe("Bearer tok-1");
    client.setToken(null);
  });
});

describe("parseRuleSetsResponse", () => {
  it("keeps a capability with an unknown id and sends its served effect (#667)", () => {
    // A newer Hub adds a capability whose default is `ask` and that `read-only` denies.
    const body = golden() as {
      capabilities: unknown[];
      rule_sets: { id: string; effects: Record<string, string> }[];
    };
    body.capabilities.push({ id: "gpu_access", default: "ask" });
    for (const set of body.rule_sets) {
      set.effects.gpu_access = set.id === "read-only" ? "deny" : "ask";
    }
    const parsed = parseRuleSetsResponse(body);
    expect(parsed.capabilities.at(-1)).toEqual({ id: "gpu_access", default: "ask" });
    expect(parsed.rule_sets.map((s) => s.id)).toEqual(goldenRuleSets().rule_sets.map((s) => s.id));
    const readOnly = ruleSetFor(parsed, "read-only")!;
    expect(readOnly.effects.gpu_access).toBe("deny");
    const policy = buildCanonicalPermissionPolicy({
      posture: "ask",
      sandbox: "vendor-default",
      capabilities: parsed.capabilities,
      matrix: readOnly.effects,
      patternRules: readOnly.pattern_rules,
    });
    // The deny is sent, so the launch is not wider than the preset.
    expect(policy.rules).toContainEqual({ capability: "gpu_access", effect: "deny" });
    // A pattern rule on the served capability is read too.
    const rule = { capability: "gpu_access", effect: "allow", pattern: { kind: "mcp", server: "s" } };
    body.rule_sets[0] = { ...body.rule_sets[0], pattern_rules: [rule] } as never;
    expect(parseRuleSetsResponse(body).rule_sets[0].pattern_rules).toEqual([rule]);
  });

  it("leaves out a capability with an unknown default, and every rule set that moves it", () => {
    const body = golden() as {
      capabilities: unknown[];
      rule_sets: { id: string; effects: Record<string, string> }[];
    };
    body.capabilities.push({ id: "gpu_access", default: "audit" });
    for (const set of body.rule_sets) {
      set.effects.gpu_access = set.id === "workspace" ? "deny" : "audit";
    }
    const parsed = parseRuleSetsResponse(body);
    expect(parsed.capabilities.map((c) => c.id)).toEqual(
      goldenRuleSets().capabilities.map((c) => c.id),
    );
    // `workspace` changes the capability FerroDeck cannot send, so it is left out whole.
    expect(parsed.rule_sets.map((s) => s.id)).toEqual(["read-only", "workspace-web", "custom"]);
    expect(parsed.rule_sets[0].effects).not.toHaveProperty("gpu_access");
    // A known capability with an unknown default: a rule set that moves it is left out too,
    // here every one, and an answer without a usable rule set is malformed.
    const known = golden() as { capabilities: unknown[] };
    known.capabilities[0] = { id: "fs_read_workspace", default: "maybe" };
    expect(() => parseRuleSetsResponse(known)).toThrow(/no rule set in `rule_sets`/);
  });

  it("leaves out a rule set with an unknown id, or a listed capability with an unknown effect", () => {
    const ids = (body: unknown) => parseRuleSetsResponse(body).rule_sets.map((s) => s.id);
    const rest = ["workspace", "workspace-web", "custom"];
    expect(ids(withFirstSet({ id: "everything" }))).toEqual(rest);
    const effects = (golden() as { rule_sets: { effects: Record<string, string> }[] }).rule_sets[0]
      .effects;
    expect(ids(withFirstSet({ effects: { ...effects, shell_exec: "sometimes" } }))).toEqual(rest);
    // An effect for a capability the Hub did not list is ignored.
    expect(ids(withFirstSet({ effects: { ...effects, gpu_access: "allow" } }))).toEqual([
      "read-only",
      ...rest,
    ]);
  });

  it("reads pattern rules strictly and leaves out a rule set with one it cannot read", () => {
    const rule = {
      capability: "shell_exec",
      effect: "allow",
      pattern: { kind: "argv_prefix", argv: ["git", "status"] },
    };
    expect(parseRuleSetsResponse(withFirstSet({ pattern_rules: [rule] })).rule_sets[0]).toEqual({
      ...goldenRuleSets().rule_sets[0],
      pattern_rules: [rule],
    });
    for (const bad of [
      { ...rule, capability: "gpu_access" }, // not listed in `capabilities`
      { ...rule, effect: "sometimes" },
      { ...rule, pattern: { kind: "regex", re: ".*" } },
      { ...rule, pattern: { kind: "argv_prefix", argv: [1] } },
      { capability: "shell_exec", effect: "allow" },
    ]) {
      const parsed = parseRuleSetsResponse(withFirstSet({ pattern_rules: [bad] }));
      expect(parsed.rule_sets.map((s) => s.id)).not.toContain("read-only");
    }
  });

  it("throws on a value of the wrong type", () => {
    for (const body of [
      null,
      [],
      { ...golden(), capabilities: {} },
      { ...golden(), rule_sets: "all" },
      { ...golden(), capabilities: [{ id: 7, default: "ask" }] },
      withFirstSet({ effects: [] }),
      withFirstSet({ id: null }),
      withFirstSet({ pattern_rules: {} }),
    ]) {
      expect(() => parseRuleSetsResponse(body)).toThrow(MalformedRuleSetsResponseError);
    }
  });
});

type Body = {
  capabilities: { id: string; default: string }[];
  rule_sets: { id: string; effects: Record<string, string>; pattern_rules: unknown[] }[];
};

/** The golden body, typed for edits. */
function body(): Body {
  return golden() as Body;
}

/** The golden body with `count` more capabilities `cap_<n>`, each at its default everywhere. */
function withExtraCapabilities(count: number): Body {
  const b = body();
  for (let i = 0; i < count; i++) {
    b.capabilities.push({ id: `cap_${i}`, default: "ask" });
    for (const set of b.rule_sets) set.effects[`cap_${i}`] = "ask";
  }
  return b;
}

const malformed = (raw: unknown) => () => parseRuleSetsResponse(raw);

describe("parseRuleSetsResponse fails closed: malformed means no rule sets (#687 review)", () => {
  it("rejects an empty capability list, even with rule sets whose effects are empty", () => {
    const b = { capabilities: [], rule_sets: body().rule_sets.map((s) => ({ ...s, effects: {} })) };
    expect(malformed(b)).toThrow(MalformedRuleSetsResponseError);
    expect(malformed(b)).toThrow(/`capabilities` must not be empty/);
  });

  it("rejects a capability list without a capability this build knows", () => {
    const b = body();
    b.capabilities = b.capabilities.filter((c) => c.id !== "fs_write_protected");
    expect(malformed(b)).toThrow(/does not list `fs_write_protected`/);
    // Only unknown capabilities: implausible too.
    expect(
      malformed({
        capabilities: [{ id: "gpu_access", default: "ask" }],
        rule_sets: [{ id: "workspace", effects: { gpu_access: "allow" }, pattern_rules: [] }],
      }),
    ).toThrow(/does not list `fs_read_workspace`/);
  });

  it("rejects a capability list where no default is one this build knows", () => {
    const b = body();
    for (const c of b.capabilities) c.default = "audit";
    for (const set of b.rule_sets) for (const id of Object.keys(set.effects)) set.effects[id] = "audit";
    expect(malformed(b)).toThrow(/no capability in `capabilities` has a known default/);
  });

  it("rejects an empty rule set list, and one where no rule set is usable", () => {
    expect(malformed({ ...body(), rule_sets: [] })).toThrow(/`rule_sets` must not be empty/);
    const b = body();
    b.rule_sets.forEach((set, i) => (set.id = `future-${i}`));
    expect(malformed(b)).toThrow(/no rule set in `rule_sets`/);
  });

  it("rejects a rule set without an effect for every served capability", () => {
    for (const missing of ["network_web", "fs_read_workspace"]) {
      const b = body();
      delete b.rule_sets[1].effects[missing];
      expect(malformed(b)).toThrow(`\`rule_sets[1].effects\` has no effect for \`${missing}\``);
    }
    // Also in a rule set this build would leave out, and for a capability it does not know.
    const unknownSet = body();
    unknownSet.rule_sets[0].id = "everything";
    delete unknownSet.rule_sets[0].effects.shell_exec;
    expect(malformed(unknownSet)).toThrow(/has no effect for `shell_exec`/);
    const newCap = withExtraCapabilities(1);
    delete newCap.rule_sets[2].effects.cap_0;
    expect(malformed(newCap)).toThrow(/has no effect for `cap_0`/);
  });

  it("rejects a repeated capability id or rule set id instead of picking one", () => {
    const cap = body();
    cap.capabilities.push({ id: "shell_exec", default: "allow" });
    expect(malformed(cap)).toThrow(/`capabilities` lists `shell_exec` twice/);
    const set = body();
    set.rule_sets.push({ ...set.rule_sets[0], effects: { ...set.rule_sets[3].effects } });
    expect(malformed(set)).toThrow(/`rule_sets` lists `read-only` twice/);
    // A repeated id this build does not know is malformed too.
    const future = body();
    future.rule_sets.push({ ...future.rule_sets[0], id: "later" }, { ...future.rule_sets[0], id: "later" });
    expect(malformed(future)).toThrow(/`rule_sets` lists `later` twice/);
  });

  it.each(["__proto__", "constructor", "prototype", "Shell_exec", "shell-exec", "1cap", "_cap", ""])(
    "rejects the capability id %j",
    (id) => {
      const b = body();
      b.capabilities.push({ id, default: "ask" });
      for (const set of b.rule_sets) set.effects[id] = "deny";
      expect(malformed(b)).toThrow(/is not a capability id/);
    },
  );

  it("builds effect matrices without a prototype", () => {
    const parsed = goldenRuleSets();
    for (const set of parsed.rule_sets) expect(Object.getPrototypeOf(set.effects)).toBeNull();
    expect(Object.getPrototypeOf(bypassEffects(parsed.capabilities))).toBeNull();
    const auto = permissionModeRules("auto-accept", parsed)!;
    expect(Object.getPrototypeOf(auto.effects)).toBeNull();
    expect(auto.effects.constructor).toBeUndefined();
  });
});

describe("parseRuleSetsResponse size limits: over a limit rejects the whole answer", () => {
  const rule = (argv: string[]) => ({
    capability: "shell_exec",
    effect: "allow",
    pattern: { kind: "argv_prefix", argv },
  });

  // Sizes are literals, not derived from the constants, so a raised limit fails fast.
  it("pins the limits", () => {
    expect({
      MAX_CAPABILITIES,
      MAX_RULE_SETS,
      MAX_PATTERN_RULES,
      MAX_ID_BYTES,
      MAX_PATTERN_BYTES,
      MAX_ARGV_TOKENS,
      MAX_TOKEN_BYTES,
    }).toEqual({
      MAX_CAPABILITIES: 64,
      MAX_RULE_SETS: 32,
      MAX_PATTERN_RULES: 256,
      MAX_ID_BYTES: 128,
      MAX_PATTERN_BYTES: 512,
      MAX_ARGV_TOKENS: 32,
      MAX_TOKEN_BYTES: 256,
    });
  });

  it("takes at most 64 capabilities", () => {
    expect(parseRuleSetsResponse(withExtraCapabilities(56)).capabilities).toHaveLength(64);
    expect(malformed(withExtraCapabilities(57))).toThrow(
      "`capabilities` must hold at most 64 items",
    );
    // A huge list is refused before any of it is read (it took ~40 s with the old scan).
    const huge = body();
    huge.capabilities = Array.from({ length: 200_000 }, (_, i) => ({ id: `c${i}`, default: "ask" }));
    const started = performance.now();
    expect(malformed(huge)).toThrow(/at most/);
    expect(performance.now() - started).toBeLessThan(1000);
  });

  it("takes at most 32 rule sets", () => {
    const withSets = (count: number) => {
      const b = body();
      while (b.rule_sets.length < count) {
        b.rule_sets.push({ ...b.rule_sets[0], id: `future-${b.rule_sets.length}` });
      }
      return b;
    };
    expect(parseRuleSetsResponse(withSets(32)).rule_sets).toHaveLength(4);
    expect(malformed(withSets(33))).toThrow("`rule_sets` must hold at most 32 items");
  });

  it("takes at most 256 pattern rules per rule set", () => {
    const many = (count: number) =>
      withFirstSet({ pattern_rules: Array.from({ length: count }, (_, i) => rule([`cmd${i}`])) });
    expect(parseRuleSetsResponse(many(256)).rule_sets[0].pattern_rules).toHaveLength(256);
    expect(malformed(many(257))).toThrow(
      "`rule_sets[0].pattern_rules` must hold at most 256 items",
    );
  });

  it("takes ids, defaults and effects of at most 128 bytes", () => {
    const longCap = withExtraCapabilities(0);
    const id = "c".repeat(128);
    longCap.capabilities.push({ id, default: "ask" });
    for (const set of longCap.rule_sets) set.effects[id] = "ask";
    expect(parseRuleSetsResponse(longCap).capabilities.at(-1)!.id).toBe(id);
    longCap.capabilities.at(-1)!.id = `${id}c`;
    expect(malformed(longCap)).toThrow("`capabilities[8].id` must be at most 128 bytes");
    const longDefault = body();
    longDefault.capabilities.push({ id: "cap_x", default: "d".repeat(129) });
    expect(malformed(longDefault)).toThrow(/`capabilities\[8\]\.default` must be at most/);
    expect(malformed(withFirstSet({ id: "r".repeat(129) }))).toThrow(
      "`rule_sets[0].id` must be at most 128 bytes",
    );
    const longEffect = body();
    longEffect.rule_sets[0].effects.shell_exec = "e".repeat(129);
    expect(malformed(longEffect)).toThrow(/`rule_sets\[0\]\.effects\.shell_exec` must be at most/);
  });

  it("bounds every pattern string and argv", () => {
    const at = "rule_sets[0].pattern_rules[0].pattern";
    const glob = (g: string) => ({
      capability: "fs_read_workspace",
      effect: "allow",
      pattern: { kind: "path_glob", glob: g },
    });
    expect(
      parseRuleSetsResponse(withFirstSet({ pattern_rules: [glob("g".repeat(512))] }))
        .rule_sets[0].pattern_rules,
    ).toHaveLength(1);
    // Multi-byte characters count as UTF-8 bytes, as on the Hub.
    expect(
      malformed(withFirstSet({ pattern_rules: [glob("é".repeat(257))] })),
    ).toThrow(`\`${at}.glob\` must be at most 512 bytes`);
    const long = "x".repeat(513);
    for (const [pattern, field] of [
      [{ kind: "domain", domain: long }, "domain"],
      [{ kind: "mcp", server: long }, "server"],
      [{ kind: "mcp", server: "s", tool: long }, "tool"],
    ] as const) {
      const r = { capability: "network_web", effect: "allow", pattern };
      expect(malformed(withFirstSet({ pattern_rules: [r] }))).toThrow(`\`${at}.${field}\``);
    }
    expect(
      parseRuleSetsResponse(withFirstSet({ pattern_rules: [rule(Array(32).fill("a"))] }))
        .rule_sets[0].pattern_rules,
    ).toHaveLength(1);
    expect(malformed(withFirstSet({ pattern_rules: [rule(Array(33).fill("a"))] }))).toThrow(
      `\`${at}.argv\` must hold at most 32 items`,
    );
    expect(malformed(withFirstSet({ pattern_rules: [rule(["t".repeat(257)])] }))).toThrow(
      `\`${at}.argv[0]\` must be at most 256 bytes`,
    );
  });
});

describe("the policy FerroDeck builds from the served rule sets (#667)", () => {
  // The nine rows where FerroDeck's old matrices disagreed with `Preset::policy()`. Rust wins:
  // each row is the Rust effect.
  const ROWS: [RulePreset, PermissionCapability, PermissionEffect][] = [
    ["read-only", "fs_write_external", "ask"],
    ["read-only", "shell_exec", "ask"],
    ["workspace", "network_web", "deny"],
    ["workspace", "mcp_tool_call", "ask"],
    ["workspace-web", "fs_read_external", "ask"],
    ["workspace-web", "mcp_tool_call", "ask"],
    ["custom", "fs_read_workspace", "ask"],
    ["custom", "fs_write_workspace", "ask"],
    ["custom", "mcp_tool_call", "ask"],
  ];

  it.each(ROWS)("%s gives %s the Rust effect %s", (preset, capability, effect) => {
    const ruleSets = goldenRuleSets();
    const set = ruleSetFor(ruleSets, preset)!;
    const policy = buildCanonicalPermissionPolicy({
      posture: "ask",
      sandbox: "vendor-default",
      capabilities: ruleSets.capabilities,
      matrix: set.effects,
      patternRules: set.pattern_rules,
    });
    const rules = policy.rules.filter((r) => r.capability === capability && !r.pattern);
    const canonicalDefault = ruleSets.capabilities.find((c) => c.id === capability)!.default;
    expect(rules.length).toBeLessThanOrEqual(1);
    expect(rules[0]?.effect ?? canonicalDefault).toBe(effect);
  });

  it("builds exactly the rules of Preset::policy() for every preset", () => {
    const ruleSets = goldenRuleSets();
    const rulesOf = (preset: RulePreset) =>
      buildCanonicalPermissionPolicy({
        posture: "ask",
        sandbox: "vendor-default",
        capabilities: ruleSets.capabilities,
        matrix: ruleSetFor(ruleSets, preset)!.effects,
      }).rules;
    expect(rulesOf("read-only")).toEqual([
      { capability: "fs_read_workspace", effect: "allow" },
      { capability: "fs_write_workspace", effect: "deny" },
      { capability: "network_web", effect: "deny" },
    ]);
    expect(rulesOf("workspace")).toEqual([
      { capability: "fs_read_workspace", effect: "allow" },
      { capability: "fs_write_workspace", effect: "allow" },
      { capability: "network_web", effect: "deny" },
    ]);
    expect(rulesOf("workspace-web")).toEqual([
      { capability: "fs_read_workspace", effect: "allow" },
      { capability: "fs_write_workspace", effect: "allow" },
      { capability: "network_web", effect: "allow" },
    ]);
    expect(rulesOf("custom")).toEqual([]);
  });
});
