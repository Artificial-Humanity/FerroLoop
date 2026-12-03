// @vitest-environment node
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";
import { describe, expect, it } from "vitest";

type Family = "vendor" | "home" | "env";
type BaselineRow = [file: string, family: Family, value: string, count: number];
type Finding = { family: Family; value: string };

// Match decoded TypeScript strings, complete JSX labels, and exact vendor home
// path components. This does not evaluate interpolated templates or concatenation,
// decode JSX entities, or search prose. Keep these families aligned with Rust.
const vendors = new Set([
  "agy", "antigravity", "claude", "claude code", "claude-code", "codex",
  "gemini", "gemini api", "gemini-api", "grok", "grok build", "grok-build",
  "lemonade", "muse", "ollama", "openai codex",
]);
const nativeHomes = new Set([
  ".antigravity", ".claude", ".codex", ".gemini", ".grok", ".lemonade", ".muse", ".ollama",
]);
const nativeEnv = /^(?:AGY|ANTHROPIC|ANTIGRAVITY|CLAUDE|CODEX|GEMINI|GROK|LEMONADE|MUSE|OLLAMA|OPENAI|XAI)_[A-Z0-9_]+$/;

function familyOf(value: string): Family | undefined {
  if (/^[\x00-\x7f]+$/.test(value) && vendors.has(value.toLowerCase())) return "vendor";
  if (value.split(/[/\\]/).some((part) => nativeHomes.has(part))) return "home";
  if (value.match(nativeEnv)?.[0] === value) return "env";
}

function scanSource(file: string, source: string): Finding[] {
  const document = ts.createSourceFile(file, source, ts.ScriptTarget.Latest);
  const findings: Finding[] = [];

  function visit(node: ts.Node): void {
    let value: string | undefined;
    if (ts.isStringLiteralLike(node)) value = node.text;
    else if (ts.isJsxText(node)) value = node.text.trim();
    if (value !== undefined) {
      const family = familyOf(value);
      if (family !== undefined) findings.push({ family, value });
    }
    ts.forEachChild(node, visit);
  }

  visit(document);
  return findings;
}

function scanTree(root: string): BaselineRow[] {
  const rows: BaselineRow[] = [];

  function scanDirectory(directory: string, relative = ""): void {
    for (const entry of readdirSync(directory, { withFileTypes: true })) {
      const path = join(directory, entry.name);
      const file = relative ? `${relative}/${entry.name}` : entry.name;
      // FerroDeck's fixtures are inside __tests__. Vitest also accepts colocated suites.
      if (entry.isDirectory() && entry.name !== "__tests__") {
        scanDirectory(path, file);
      } else if (entry.isFile() && /\.(?:[cm]?ts|tsx)$/.test(entry.name)
        && !/\.(?:test|spec)\.(?:[cm]?ts|tsx)$/.test(entry.name)) {
        const counts = new Map<string, BaselineRow>();
        for (const { family, value } of scanSource(file, readFileSync(path, "utf8"))) {
          const key = JSON.stringify([family, value]);
          const row = counts.get(key);
          if (row) row[3]++;
          else counts.set(key, [file, family, value, 1]);
        }
        rows.push(...counts.values());
      }
    }
  }

  scanDirectory(root);
  return rows.sort((left, right) => {
    const leftKey = rowKey(left);
    const rightKey = rowKey(right);
    return leftKey < rightKey ? -1 : leftKey > rightKey ? 1 : 0;
  });
}

function rowKey([file, family, value]: BaselineRow): string {
  return JSON.stringify([file, family, value]);
}

function baselineProblems(expected: BaselineRow[], actual: BaselineRow[]): string[] {
  const known = new Map<string, BaselineRow>();
  const problems: string[] = [];
  for (const row of expected) {
    const [file, family, value, count] = row;
    const key = rowKey(row);
    if (!Number.isSafeInteger(count) || count < 1) {
      problems.push(`${file}: invalid count for ${family} ${JSON.stringify(value)}`);
    } else if (known.has(key)) {
      problems.push(`${file}: duplicate ${family} ${JSON.stringify(value)} baseline entry`);
    } else {
      known.set(key, row);
    }
  }
  for (const row of actual) {
    const [file, family, value, count] = row;
    const key = rowKey(row);
    const previousCount = known.get(key)?.[3];
    const label = `${family} ${JSON.stringify(value)}`;
    if (previousCount === undefined) {
      problems.push(`${file}: new ${label} (${count} occurrence${count === 1 ? "" : "s"})`);
    } else if (previousCount !== count) {
      const change = count > previousCount ? "increased" : "decreased";
      problems.push(`${file}: ${label} ${change} from ${previousCount} to ${count}`);
    }
    known.delete(key);
  }
  for (const [file, family, value, count] of known.values()) {
    problems.push(`${file}: stale ${family} ${JSON.stringify(value)} (${count} baseline occurrence${count === 1 ? "" : "s"})`);
  }
  return problems;
}

describe("FerroDeck vendor-literal classifier", () => {
  it("reads decoded string literals, static templates and JSX without counting comments", () => {
    const source = [
      '// "grok"',
      String.raw`const vendor = "co\u0064ex";`,
      String.raw`const args = ["~/.cl\u0061ude/settings", "C:\\Users\\me\\.muse\\settings"];`,
      'const key = `CLAUDE_CODE_SSE_PORT`;',
      String.raw`const unrelated = ["local", "local codex notes", "groK", "FL_CODEX_QUEUE", "claude_home", "CODEX_HOME\n", "/.codex-docs", /muse/];`,
      'const dynamic = `OPENAI_${name}`;',
      'const tag = <span data-vendor="Antigravity">Claude Code{/* "grok" */}</span>;',
    ].join("\n");

    expect(scanSource("Sample.tsx", source).map(({ family, value }) => [family, value]))
      .toEqual([
        ["vendor", "codex"],
        ["home", "~/.claude/settings"],
        ["home", "C:\\Users\\me\\.muse\\settings"],
        ["env", "CLAUDE_CODE_SSE_PORT"],
        ["vendor", "Antigravity"],
        ["vendor", "Claude Code"],
      ]);
  });

  it("reports new, increased, decreased, removed and duplicate entries", () => {
    const baseline: BaselineRow[] = [
      ["new.ts", "vendor", "claude", 1],
      ["old.ts", "env", "CODEX_HOME", 2],
      ["old.ts", "home", ".muse", 1],
      ["old.ts", "home", ".muse", 1],
    ];
    const actual: BaselineRow[] = [
      ["new.ts", "vendor", "claude", 2],
      ["old.ts", "env", "CODEX_HOME", 1],
      ["new.ts", "vendor", "grok", 1],
    ];
    expect(baselineProblems(baseline, actual)).toEqual([
      'old.ts: duplicate home ".muse" baseline entry',
      'new.ts: vendor "claude" increased from 1 to 2',
      'old.ts: env "CODEX_HOME" decreased from 2 to 1',
      'new.ts: new vendor "grok" (1 occurrence)',
      'old.ts: stale home ".muse" (1 baseline occurrence)',
    ]);
  });
});

it("keeps native vendor literals within the FerroDeck baseline", () => {
  const sourceRoot = fileURLToPath(new URL("../src/", import.meta.url));
  const baselinePath = new URL("./vendorLiterals.baseline.json", import.meta.url);
  const expected: BaselineRow[] = JSON.parse(readFileSync(baselinePath, "utf8"));
  const problems = baselineProblems(expected, scanTree(sourceRoot));
  expect(problems, "Move new native vendor literals out of FerroDeck. Trim the baseline when an extraction removes debt.")
    .toEqual([]);
});
