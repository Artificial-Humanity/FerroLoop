import { describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import { MalformedRuleSetsResponseError, parseRuleSetsResponse } from "../api/ruleSets";
import { buildCanonicalPermissionPolicy, ruleSetFor } from "../components/SpinUpAgentModal";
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
  it("leaves out a capability with an unknown id or default", () => {
    const body = golden() as { capabilities: unknown[] };
    body.capabilities.push({ id: "gpu_access", default: "ask" });
    body.capabilities[0] = { id: "fs_read_workspace", default: "maybe" };
    const parsed = parseRuleSetsResponse(body);
    expect(parsed.capabilities.map((c) => c.id)).toEqual(
      goldenRuleSets().capabilities.slice(1).map((c) => c.id),
    );
    // The effects of a capability left out are not read.
    expect(parsed.rule_sets[0].effects).not.toHaveProperty("fs_read_workspace");
  });

  it("leaves out a rule set with an unknown id, or a listed capability without a known effect", () => {
    const ids = (body: unknown) => parseRuleSetsResponse(body).rule_sets.map((s) => s.id);
    const rest = ["workspace", "workspace-web", "custom"];
    expect(ids(withFirstSet({ id: "everything" }))).toEqual(rest);
    const effects = (golden() as { rule_sets: { effects: Record<string, string> }[] }).rule_sets[0]
      .effects;
    expect(ids(withFirstSet({ effects: { ...effects, shell_exec: "sometimes" } }))).toEqual(rest);
    const { network_web: _dropped, ...missing } = effects;
    expect(ids(withFirstSet({ effects: missing }))).toEqual(rest);
    // An effect for a capability this build does not know is ignored.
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
      { ...rule, capability: "gpu_access" },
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
